//! What ufw and firewalld let in, as far as it can be read without root. Never changes anything
//! and never makes a password prompt appear. What cannot be known counts as open, but a firewall that
//! is switched on and cannot be read is named.

use super::bus::{Bus, has_owner};
use crate::seams::FirewallReader;
use farscreen_core::{Task, blocking};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use zbus::zvariant::{OwnedValue, Value};
use zbus::{Connection, Proxy};

/// The rules that apply to the networks in use.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Rules {
    pub ufw: Option<Ufw>,
    pub firewalld: Option<Vec<Zone>>,
    /// A firewall that is switched on, and does not say what it lets in.
    pub unread: Option<&'static str>,
}

impl Rules {
    /// False only when a firewall surely turns away TCP connections to `port`.
    pub fn reachable(&self, port: u16) -> bool {
        let ufw = self.ufw.as_ref().is_none_or(|u| u.lets_in(port));
        // One open zone is enough: which of them a device comes through is not known.
        let zones = self.firewalld.as_deref().unwrap_or_default();
        let firewalld = zones.is_empty() || zones.iter().any(|z| z.lets_in(port));
        if !ufw || !firewalld {
            let name = if ufw { "firewalld" } else { "ufw" };
            tracing::info!("{name} does not let other devices connect to port {port}");
        }
        ufw && firewalld
    }
}

/// First and last port.
type Range = (u16, u16);

fn covers(ranges: &[Range], port: u16) -> bool {
    ranges.iter().any(|r| (r.0..=r.1).contains(&port))
}

/// `80` or `1024-65535`, with the separator the program uses.
fn range(text: &str, separator: char) -> Option<Range> {
    let (first, last) = text.split_once(separator).unwrap_or((text, text));
    Some((first.trim().parse().ok()?, last.trim().parse().ok()?))
}

/// Reads the firewalls of this computer.
pub(crate) struct Reader {
    /// firewalld is on the system bus.
    pub bus: Bus,
    /// `/`; tests have a folder of their own.
    pub root: PathBuf,
}

impl FirewallReader for Reader {
    fn read(&self) -> Task<Rules> {
        let (bus, root) = (self.bus.clone(), self.root.clone());
        Box::pin(async move {
            let files = blocking(move || {
                let routes = std::fs::read_to_string(root.join("proc/net/route"));
                Ok((read_ufw(&root), interfaces(&routes.unwrap_or_default())))
            });
            let (ufw, interfaces) = files.await.unwrap_or_default();
            let (ufw, unread) = match ufw {
                UfwState::Known(ufw) => (Some(ufw), None),
                UfwState::Unread => (None, Some("ufw")),
                UfwState::Off => (None, None),
            };
            let firewalld = read_firewalld(&bus, &interfaces)
                .await
                .inspect_err(|e| tracing::debug!("firewalld did not tell its rules: {e}"))
                .unwrap_or(Firewalld::Off);
            let (firewalld, unread) = match firewalld {
                Firewalld::Known(zones) => (Some(zones), unread),
                Firewalld::Unread => (None, unread.or(Some("firewalld"))),
                Firewalld::Off => (None, unread),
            };
            Rules {
                ufw,
                firewalld,
                unread,
            }
        })
    }
}

/// The network interfaces with a default route, from `/proc/net/route`.
fn interfaces(routes: &str) -> BTreeSet<String> {
    let default = |line: &str| {
        let mut fields = line.split_whitespace();
        let (name, destination) = (fields.next()?, fields.next()?);
        let flags = u32::from_str_radix(fields.nth(1)?, 16).ok()?;
        // Bit 0: the route is up.
        (destination == "00000000" && flags & 1 == 1).then(|| name.to_owned())
    };
    routes.lines().skip(1).filter_map(default).collect()
}

// ---- ufw ----------------------------------------------------------------------------------------

#[derive(Debug, Default, PartialEq, Eq)]
enum UfwState {
    #[default]
    Off,
    Known(Ufw),
    /// It turns away what no rule lets in, and only root can read the rules. This is the usual case.
    Unread,
}

/// ufw while it is switched on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Ufw {
    /// In the order they apply: the first that fits decides.
    rules: Vec<UfwRule>,
    /// What happens to a connection no rule is about.
    open: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct UfwRule {
    allow: bool,
    /// Empty means every port.
    ports: Vec<Range>,
    /// Only for some senders or one interface.
    partial: bool,
}

impl Ufw {
    fn lets_in(&self, port: u16) -> bool {
        for rule in &self.rules {
            if !rule.ports.is_empty() && !covers(&rule.ports, port) {
                continue;
            }
            if rule.allow {
                return true;
            }
            if !rule.partial {
                return false;
            }
        }
        self.open
    }
}

fn read_ufw(root: &Path) -> UfwState {
    let read = |name: &str| std::fs::read_to_string(root.join(name)).ok();
    let set = |file: &str, key: &str| setting(&read(file)?, key);
    if !set("etc/ufw/ufw.conf", "ENABLED").is_some_and(|on| on.eq_ignore_ascii_case("yes")) {
        return UfwState::Off;
    }
    let policy = set("etc/default/ufw", "DEFAULT_INPUT_POLICY").unwrap_or_default();
    let open = match policy.to_ascii_uppercase().as_str() {
        "ACCEPT" => true,
        "DROP" | "REJECT" => false,
        _ => return UfwState::Unread,
    };
    let Some(rules) = read("etc/ufw/user.rules") else {
        // A rule against one port is rare where everything else is let in.
        return if open {
            UfwState::Off
        } else {
            UfwState::Unread
        };
    };
    let tuples = rules
        .lines()
        .filter_map(|l| l.trim().strip_prefix("### tuple ###"));
    let rules = tuples.filter_map(ufw_rule).collect();
    UfwState::Known(Ufw { rules, open })
}

/// The last `KEY=value` of a shell-like file, without quotes.
fn setting(text: &str, key: &str) -> Option<String> {
    let value = |line: &str| {
        line.trim()
            .strip_prefix(key)?
            .strip_prefix('=')
            .map(str::to_owned)
    };
    let value = text.lines().rev().find_map(value)?;
    Some(value.trim().trim_matches(['"', '\'']).to_owned())
}

/// `allow tcp 4747 0.0.0.0/0 any 0.0.0.0/0 in_eth0 comment=...`: action, protocol, port, to, source
/// port, from, two names of applications in some, and the direction in all but old files.
fn ufw_rule(tuple: &str) -> Option<UfwRule> {
    let tuple = tuple.split(" comment=").next()?;
    let fields: Vec<&str> = tuple.split_whitespace().collect();
    let &[action, protocol, port, to, source_port, from, ..] = fields.as_slice() else {
        return None;
    };
    let direction = if matches!(fields.len(), 7 | 9) {
        *fields.last()?
    } else {
        "in"
    };
    if !matches!(protocol, "any" | "tcp") || !(direction == "in" || direction.starts_with("in_")) {
        return None;
    }
    // `allow_log` and the like: the same with a line in the log. `route:` rules are for forwarding.
    let allow = match action.split('_').next()? {
        "allow" | "limit" => true,
        "deny" | "reject" => false,
        _ => return None,
    };
    let ports = match port {
        "any" => Vec::new(),
        list => {
            let ports: Vec<Range> = list.split(',').filter_map(|p| range(p, ':')).collect();
            // Not understood: no rule at all, or it would mean every port.
            (!ports.is_empty()).then_some(ports)?
        }
    };
    let any = |address: &str| address == "any" || address.ends_with("/0");
    let partial = !any(to) || !any(from) || source_port != "any" || direction != "in";
    Some(UfwRule {
        allow,
        ports,
        partial,
    })
}

// ---- firewalld ----------------------------------------------------------------------------------

const FIREWALLD: &str = "org.fedoraproject.FirewallD1";
const FIREWALLD_PATH: &str = "/org/fedoraproject/FirewallD1";
/// The two permissions that reading takes. Without the second one on desktops that keep it for
/// administrators, firewalld would make the system ask for a password.
const PERMISSIONS: [&str; 2] = [
    "org.fedoraproject.FirewallD1.info",
    "org.fedoraproject.FirewallD1.config.info",
];

enum Firewalld {
    /// Not there, or no network in use.
    Off,
    Known(Vec<Zone>),
    /// Only an administrator may read its rules.
    Unread,
}

/// One zone of firewalld that is in use.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Zone {
    /// It accepts everything, or has rules that cannot be judged here.
    open: bool,
    ports: Vec<Range>,
}

impl Zone {
    fn lets_in(&self, port: u16) -> bool {
        self.open || covers(&self.ports, port)
    }

    /// Adds what `settings` of a zone or service open; returns the services they name.
    fn add(&mut self, settings: &Settings) -> Vec<String> {
        let strings = |key| -> Vec<String> { field(settings, key) };
        let accepts = |rule: &String| rule.contains("accept");
        self.open |= field::<String>(settings, "target") == "ACCEPT"
            || strings("rules_str").iter().any(accepts)
            || strings("protocols").iter().any(|p| p == "tcp")
            // A rule for the port the other side sends from.
            || !field::<Vec<(String, String)>>(settings, "source_ports").is_empty();
        let ports: Vec<(String, String)> = field(settings, "ports");
        let tcp = ports.iter().filter(|(_, protocol)| protocol == "tcp");
        self.ports.extend(tcp.filter_map(|(p, _)| range(p, '-')));
        [strings("services"), strings("includes")].concat()
    }
}

type Settings = HashMap<String, OwnedValue>;

/// A setting, or nothing when it is missing: firewalld leaves out empty ones.
fn field<T: TryFrom<OwnedValue> + Default>(settings: &Settings, key: &str) -> T {
    let value = settings.get(key).and_then(|v| v.try_clone().ok());
    value.and_then(|v| T::try_from(v).ok()).unwrap_or_default()
}

/// The zones of `interfaces`, and those for certain senders.
async fn read_firewalld(bus: &Bus, interfaces: &BTreeSet<String>) -> zbus::Result<Firewalld> {
    if interfaces.is_empty() {
        return Ok(Firewalld::Off);
    }
    let bus = bus.connect().await?;
    if !has_owner(&bus, FIREWALLD).await? {
        return Ok(Firewalld::Off);
    }
    for permission in PERMISSIONS {
        if !allowed(&bus, permission).await? {
            tracing::debug!("only an administrator may read the rules of firewalld");
            return Ok(Firewalld::Unread);
        }
    }
    let main = Proxy::new(&bus, FIREWALLD, FIREWALLD_PATH, FIREWALLD).await?;
    let zone = format!("{FIREWALLD}.zone");
    let zone = Proxy::new(&bus, FIREWALLD, FIREWALLD_PATH, zone).await?;
    let default: String = main.call("getDefaultZone", &()).await?;
    let active: HashMap<String, HashMap<String, Vec<String>>> =
        zone.call("getActiveZones", &()).await?;
    let has = |zone: &HashMap<String, Vec<String>>, interface: &String| {
        zone.get("interfaces")
            .is_some_and(|i| i.contains(interface))
    };
    let mut names = BTreeSet::new();
    for interface in interfaces {
        let of = active.iter().find(|(_, zone)| has(zone, interface));
        names.insert(of.map_or(&default, |(name, _)| name).clone());
    }
    let by_sender = active
        .iter()
        .filter(|(_, zone)| zone.get("sources").is_some_and(|s| !s.is_empty()));
    names.extend(by_sender.map(|(name, _)| name.clone()));

    let mut zones = Vec::new();
    for name in names {
        let settings: Settings = zone.call("getZoneSettings2", &(name)).await?;
        let mut found = Zone::default();
        let mut open = found.add(&settings);
        let mut seen = BTreeSet::new();
        while let Some(service) = open.pop() {
            if seen.insert(service.clone()) {
                let settings: Settings = main.call("getServiceSettings2", &(service)).await?;
                open.extend(found.add(&settings));
            }
        }
        zones.push(found);
    }
    Ok(Firewalld::Known(zones))
}

/// Asks polkit whether we have the permission already. Without the flag for it nobody is asked for
/// a password, now or by the call that follows.
async fn allowed(bus: &Connection, action: &str) -> zbus::Result<bool> {
    let polkit = Proxy::new(
        bus,
        "org.freedesktop.PolicyKit1",
        "/org/freedesktop/PolicyKit1/Authority",
        "org.freedesktop.PolicyKit1.Authority",
    )
    .await?;
    let us = bus
        .unique_name()
        .map(ToString::to_string)
        .unwrap_or_default();
    let subject = (
        "system-bus-name",
        HashMap::from([("name", Value::from(us))]),
    );
    let details = HashMap::<&str, &str>::new();
    let request = (subject, action, details, 0u32, "");
    let answer: (bool, bool, HashMap<String, String>) =
        polkit.call("CheckAuthorization", &request).await?;
    Ok(answer.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use farscreen_core::testing::TempFolder;

    fn ufw(enabled: &str, policy: &str, tuples: &[&str]) -> Rules {
        let root = TempFolder::new();
        for folder in ["etc/ufw", "etc/default"] {
            std::fs::create_dir_all(root.path().join(folder)).unwrap();
        }
        let write = |name: &str, text: String| {
            std::fs::write(root.path().join(name), text).unwrap();
        };
        write(
            "etc/ufw/ufw.conf",
            format!("# ENABLED=maybe\nENABLED={enabled}\nLOGLEVEL=low\n"),
        );
        write(
            "etc/default/ufw",
            format!("IPV6=yes\nDEFAULT_INPUT_POLICY=\"{policy}\"\n"),
        );
        let tuples: String = tuples
            .iter()
            .map(|t| format!("### tuple ### {t}\n-A ufw-user-input -j X\n\n"))
            .collect();
        write(
            "etc/ufw/user.rules",
            format!("*filter\n### RULES ###\n\n{tuples}"),
        );
        let (ufw, unread) = match read_ufw(root.path()) {
            UfwState::Known(ufw) => (Some(ufw), None),
            UfwState::Unread => (None, Some("ufw")),
            UfwState::Off => (None, None),
        };
        Rules {
            ufw,
            unread,
            firewalld: None,
        }
    }

    const ANY: &str = "0.0.0.0/0 any 0.0.0.0/0";

    #[test]
    fn ufw_is_judged_by_its_first_fitting_rule_and_then_by_its_policy() {
        let open = |rules: &[String], port| {
            let rules: Vec<&str> = rules.iter().map(String::as_str).collect();
            ufw("yes", "DROP", &rules).reachable(port)
        };
        assert!(!open(&[], 4747));
        assert!(!open(&[format!("allow tcp 22 {ANY} in")], 4747));
        assert!(open(&[format!("allow tcp 4747 {ANY} in")], 4747));
        assert!(open(
            &[format!("allow any 4747 {ANY} in comment=6120")],
            4747
        ));
        assert!(!open(&[format!("allow udp 4747 {ANY} in")], 4747));
        assert!(!open(&[format!("allow tcp 4747 {ANY} out")], 4747));
        assert!(!open(&[format!("route:allow tcp 4747 {ANY} in")], 4747));
        assert!(open(
            &[format!("limit_log tcp 80,4000:5000 {ANY} in")],
            4747
        ));
        assert!(!open(&[format!("allow tcp 80,4000:4700 {ANY} in")], 4747));
        assert!(open(
            &[format!("allow tcp 4747 {ANY} Farscreen - in")],
            4747
        ));
        // Open for some is not worth a warning; closed for some is no wall.
        assert!(open(
            &["allow any any 0.0.0.0/0 any 192.168.1.0/24 in".into()],
            4747
        ));
        let some = "deny tcp 4747 0.0.0.0/0 any 10.0.0.9 in".to_owned();
        assert!(open(&[some, format!("allow tcp 4747 {ANY} in")], 4747));
        let both = [
            format!("deny tcp 4747 {ANY} in"),
            format!("allow tcp 4747 {ANY} in"),
        ];
        assert!(!open(&both, 4747));
        assert!(ufw("yes", "ACCEPT", &[]).reachable(4747));
        let denied = format!("reject tcp 4747 {ANY} in");
        assert!(!ufw("yes", "ACCEPT", &[&denied]).reachable(4747));
    }

    #[test]
    fn a_firewall_that_is_off_gives_no_warning_and_one_that_cannot_be_read_is_named() {
        assert_eq!(ufw("no", "DROP", &[]), Rules::default());
        let odd = ufw("yes", "SOMETHING", &[]);
        assert_eq!((odd.ufw.as_ref(), odd.unread), (None, Some("ufw")));
        assert!(odd.reachable(4747));
        let root = TempFolder::new();
        std::fs::create_dir_all(root.path().join("etc/ufw")).unwrap();
        std::fs::write(root.path().join("etc/ufw/ufw.conf"), "ENABLED=yes\n").unwrap();
        std::fs::create_dir_all(root.path().join("etc/default")).unwrap();
        // The rules belong to root on most computers, and what is said beside them does not.
        let state = |policy: &str| {
            let text = format!("DEFAULT_INPUT_POLICY=\"{policy}\"\n");
            std::fs::write(root.path().join("etc/default/ufw"), text).unwrap();
            read_ufw(root.path())
        };
        assert_eq!(state("DROP"), UfwState::Unread);
        assert_eq!(state("REJECT"), UfwState::Unread);
        assert_eq!(state("ACCEPT"), UfwState::Off);
        assert!(Rules::default().reachable(4747));
    }

    #[test]
    fn the_networks_in_use_are_those_with_a_default_route() {
        let routes = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\n\
            wlan0\t00000000\t0101A8C0\t0003\t0\t0\t600\t00000000\n\
            docker0\t000011AC\t00000000\t0001\t0\t0\t0\t0000FFFF\n\
            eth9\t00000000\t0101A8C0\t0002\t0\t0\t600\t00000000\n";
        assert_eq!(interfaces(routes), BTreeSet::from(["wlan0".into()]));
        assert!(interfaces("").is_empty());
    }
}
