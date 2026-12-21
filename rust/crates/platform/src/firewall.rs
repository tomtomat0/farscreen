//! Best-effort firewall check: reads (never changes) the inbound rules Windows Firewall has for
//! our program and the category of the networks in use. No elevation.

use crate::classify::{as_array, text};
use crate::scripts::ps_quote;
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    Blocked,
    Allowed,
    Undecided,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Network {
    /// Public, Private or DomainAuthenticated.
    pub category: String,
    /// Connectivity of IPv4, for example Internet or NoTraffic.
    pub ipv4: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Profile {
    /// Domain, Private or Public.
    pub name: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Rule {
    /// Allow or Block.
    pub action: String,
    /// Profile list: Any, Domain, Private, Public.
    pub profile: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Facts {
    pub networks: Vec<Network>,
    pub profiles: Vec<Profile>,
    /// Enabled inbound rules for the program.
    pub rules: Vec<Rule>,
}

pub(crate) fn firewall_script(exe: &str) -> String {
    let exe = ps_quote(exe);
    format!(
        r#"
$ErrorActionPreference = 'SilentlyContinue'
$ProgressPreference = 'SilentlyContinue'
$exe = {exe}
$nets = @(Get-NetConnectionProfile | ForEach-Object {{ [pscustomobject]@{{ category = "$($_.NetworkCategory)"; ipv4 = "$($_.IPv4Connectivity)" }} }})
$profiles = @(Get-NetFirewallProfile | ForEach-Object {{ [pscustomobject]@{{ name = "$($_.Name)"; enabled = ("$($_.Enabled)" -eq 'True') }} }})
$filters = @(Get-NetFirewallApplicationFilter -Program $exe)
if ($filters.Count -eq 0) {{ $filters = @(Get-NetFirewallApplicationFilter | Where-Object {{ $_.Program -ieq $exe }}) }}
$rules = @($filters | Get-NetFirewallRule | Where-Object {{ "$($_.Direction)" -eq 'Inbound' -and "$($_.Enabled)" -eq 'True' }} |
  ForEach-Object {{ [pscustomobject]@{{ action = "$($_.Action)"; profile = "$($_.Profile)" }} }})
[pscustomobject]@{{ networks = $nets; profiles = $profiles; rules = $rules }} | ConvertTo-Json -Depth 3 -Compress
"#
    )
}

pub(crate) fn parse_facts(raw: &Value) -> Option<Facts> {
    let o = raw.as_object()?;
    let field = |v: &Value, k: &str| text(v.get(k), 128);
    Some(Facts {
        networks: as_array(o.get("networks"))
            .into_iter()
            .take(32)
            .map(|n| Network {
                category: field(n, "category"),
                ipv4: field(n, "ipv4"),
            })
            .collect(),
        profiles: as_array(o.get("profiles"))
            .into_iter()
            .take(8)
            .map(|p| Profile {
                name: field(p, "name"),
                enabled: p.get("enabled") == Some(&Value::Bool(true)),
            })
            .collect(),
        rules: as_array(o.get("rules"))
            .into_iter()
            .take(256)
            .map(|r| Rule {
                action: field(r, "action"),
                profile: field(r, "profile"),
            })
            .collect(),
    })
}

fn profile_of(category: &str) -> &'static str {
    let category = category.to_lowercase();
    if category.starts_with("domain") {
        "domain"
    } else if category.starts_with("private") {
        "private"
    } else {
        "public"
    }
}

fn covers(rule_profile: &str, profile: &str) -> bool {
    rule_profile
        .split([',', ' ', '\t'])
        .map(str::to_lowercase)
        .any(|p| p == "any" || p == profile)
}

/// Block beats allow, as in Windows Firewall. Only networks with connectivity count; adapters
/// without a network are ignored when a real one exists.
pub(crate) fn verdict(facts: &Facts) -> Verdict {
    let connected: Vec<&Network> = facts
        .networks
        .iter()
        .filter(|n| {
            let ipv4 = n.ipv4.to_lowercase();
            ipv4.contains("internet") || ipv4.contains("localnetwork")
        })
        .collect();
    let nets: Vec<&Network> = if connected.is_empty() {
        facts.networks.iter().collect()
    } else {
        connected
    };
    if nets.is_empty() {
        return Verdict::Undecided;
    }
    let mut used: Vec<&str> = nets.iter().map(|n| profile_of(&n.category)).collect();
    used.sort_unstable();
    used.dedup();
    let enabled: Vec<&str> = used
        .into_iter()
        .filter(|p| {
            let profile = facts
                .profiles
                .iter()
                .find(|f| f.name.eq_ignore_ascii_case(p));
            profile.is_none_or(|f| f.enabled)
        })
        .collect();
    if enabled.is_empty() {
        return Verdict::Allowed;
    }
    let with = |action: &str| -> Vec<&Rule> {
        let rules = facts.rules.iter();
        rules
            .filter(|r| r.action.eq_ignore_ascii_case(action))
            .collect()
    };
    let (blocks, allows) = (with("block"), with("allow"));
    if enabled
        .iter()
        .any(|p| blocks.iter().any(|r| covers(&r.profile, p)))
    {
        return Verdict::Blocked;
    }
    if enabled
        .iter()
        .all(|p| allows.iter().any(|r| covers(&r.profile, p)))
    {
        return Verdict::Allowed;
    }
    Verdict::Undecided
}
