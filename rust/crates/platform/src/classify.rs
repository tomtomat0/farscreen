//! Telling virtual monitors from physical ones, and the virtual display drivers we know about.
//! Pure functions plus the PowerShell inventory script whose JSON they read.

use farscreen_model::VirtualDisplayInfo;
use serde_json::{Map, Value};
use std::collections::BTreeSet;

/// EDID monitor names of known virtual display drivers, lower case.
const VIRTUAL_LABELS: [&str; 5] = [
    "vdd by mtt",
    "parsecvda",
    "sudomakervdd",
    "iddsampledriver",
    "virtual display",
];
/// Instance id prefixes of virtual monitors: VDD (MTT1337), SudoVDA (SMKD1CE), Parsec (PSCCDD0).
const VIRTUAL_PNP: [&str; 3] = [
    "display\\mtt1337\\",
    "display\\smkd1ce\\",
    "display\\psccdd0\\",
];

/// `DISPLAYCONFIG_VIDEO_OUTPUT_TECHNOLOGY` values that matter here.
const OUT_MIRACAST: f64 = 15.0;
const OUT_INDIRECT_WIRED: f64 = 16.0;
const OUT_INDIRECT_VIRTUAL: f64 = 17.0;
const OUT_INTERNAL: f64 = 2_147_483_648.0;
const OUT_DP_EMBEDDED: f64 = 11.0;
const OUT_UDI_EMBEDDED: f64 = 13.0;

/// The name of the one driver Farscreen can switch.
pub(crate) const VDD_NAME: &str = "Virtual Display Driver";
/// How to install it, shown in the hint.
pub(crate) const VDD_WINGET: &str = "winget install --id VirtualDrivers.Virtual-Display-Driver -e";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DisplayKind {
    Internal,
    Physical,
    Virtual,
    Wireless,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DriverKind {
    Vdd,
    SudoVda,
    Parsec,
    Usbmmidd,
    Other,
}

impl DriverKind {
    fn name(self) -> &'static str {
        match self {
            Self::Vdd => VDD_NAME,
            Self::SudoVda => "SudoVDA (Apollo)",
            Self::Parsec => "Parsec Virtual Display",
            Self::Usbmmidd => "USB Mobile Monitor Virtual Display",
            Self::Other => "Virtual display driver",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Monitor {
    /// WMI instance name, for example `DISPLAY\MTT1337\5&1a2b&0&UID256_0`.
    pub instance: String,
    /// EDID monitor name, empty when the EDID has none.
    pub name: String,
    pub output_technology: Option<f64>,
    pub active: bool,
    /// Instance id of the parent adapter, when it was looked up.
    pub parent: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Adapter {
    pub name: String,
    pub instance_id: String,
    /// PnP status: OK, Error (for example disabled), Degraded, Unknown.
    pub status: String,
    /// `ConfigManagerErrorCode`: 0 is working, 22 disabled by the user.
    pub problem: f64,
    pub hardware_ids: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Inventory {
    pub monitors: Vec<Monitor>,
    pub adapters: Vec<Adapter>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct VirtualAdapter {
    pub kind: DriverKind,
    pub instance_id: String,
    pub enabled: bool,
}

/// True for monitor names that belong to a known virtual display driver.
pub(crate) fn is_virtual_label(label: &str) -> bool {
    let label = label.trim().to_lowercase();
    VIRTUAL_LABELS.iter().any(|prefix| {
        label.strip_prefix(prefix).is_some_and(|rest| {
            // A word boundary, as `\b` in the TypeScript.
            !rest
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
        })
    })
}

pub(crate) fn classify_monitor(m: &Monitor, adapters: &[Adapter]) -> DisplayKind {
    let tech = m.output_technology;
    if tech.is_some_and(|t| [OUT_INTERNAL, OUT_DP_EMBEDDED, OUT_UDI_EMBEDDED].contains(&t)) {
        return DisplayKind::Internal;
    }
    let instance = m.instance.to_lowercase();
    if VIRTUAL_PNP.iter().any(|p| instance.starts_with(p)) {
        return DisplayKind::Virtual;
    }
    if !m.name.is_empty() && is_virtual_label(&m.name) {
        return DisplayKind::Virtual;
    }
    if tech.is_some_and(|t| t == OUT_INDIRECT_VIRTUAL || t == OUT_INDIRECT_WIRED) {
        return DisplayKind::Virtual;
    }
    if tech == Some(OUT_MIRACAST) {
        return DisplayKind::Wireless;
    }
    if let Some(parent) = &m.parent {
        let parent = parent.to_lowercase();
        // Root- or software-enumerated parents are software devices; GPUs are PCI\, docks USB\.
        if parent.starts_with("root\\") || parent.starts_with("swd\\") {
            let adapter = adapters
                .iter()
                .find(|a| a.instance_id.to_lowercase() == parent);
            // The basic display driver and the RDP adapter drive real screens.
            let real = adapter.is_some_and(|a| {
                let name = a.name.to_lowercase();
                name.contains("microsoft basic display")
                    || name.contains("microsoft remote display")
            });
            return if real {
                DisplayKind::Physical
            } else {
                DisplayKind::Virtual
            };
        }
    }
    DisplayKind::Physical
}

pub(crate) fn adapter_kind(name: &str, hardware_ids: &[String]) -> Option<DriverKind> {
    let ids: Vec<String> = hardware_ids.iter().map(|h| h.to_lowercase()).collect();
    let has = |id: &str| ids.iter().any(|h| h == id);
    let name = name.to_lowercase();
    if has("root\\mttvdd")
        || has("mttvdd")
        || name == "virtual display driver"
        || name.starts_with("iddsampledriver device hdr")
    {
        return Some(DriverKind::Vdd);
    }
    if has("root\\sudomaker\\sudovda") || has("sudovda") || name.contains("sudomaker") {
        return Some(DriverKind::SudoVda);
    }
    if has("root\\parsec\\vda") || name.contains("parsec virtual") {
        return Some(DriverKind::Parsec);
    }
    if has("usbmmidd") || name.contains("usb mobile monitor") {
        return Some(DriverKind::Usbmmidd);
    }
    if name.contains("iddsampledriver") || name.contains("virtual display") {
        return Some(DriverKind::Other);
    }
    None
}

pub(crate) fn virtual_adapters(inv: &Inventory) -> Vec<VirtualAdapter> {
    inv.adapters
        .iter()
        .filter_map(|a| {
            let kind = adapter_kind(&a.name, &a.hardware_ids)?;
            Some(VirtualAdapter {
                kind,
                instance_id: a.instance_id.clone(),
                enabled: a.problem == 0.0 && a.status.eq_ignore_ascii_case("ok"),
            })
        })
        .collect()
}

fn active_virtual_monitors(inv: &Inventory) -> impl Iterator<Item = &Monitor> {
    inv.monitors
        .iter()
        .filter(|m| m.active && classify_monitor(m, &inv.adapters) == DisplayKind::Virtual)
}

/// Lower-cased EDID names of active virtual monitors (SudoVDA names monitors after the client).
pub(crate) fn virtual_monitor_names(inv: &Inventory) -> BTreeSet<String> {
    active_virtual_monitors(inv)
        .filter(|m| !m.name.is_empty())
        .map(|m| m.name.to_lowercase())
        .collect()
}

// ---- parsing the inventory JSON (PowerShell turns one-element arrays into objects) ----------------

/// An array as it is, a single value as an array of one, nothing as empty.
pub(crate) fn as_array(value: Option<&Value>) -> Vec<&Value> {
    match value {
        Some(Value::Array(items)) => items.iter().collect(),
        None | Some(Value::Null) => Vec::new(),
        Some(other) => vec![other],
    }
}

/// A string cut to `max` characters, or empty for anything else.
pub(crate) fn text(value: Option<&Value>, max: usize) -> String {
    match value {
        Some(Value::String(s)) => s.chars().take(max).collect(),
        _ => String::new(),
    }
}

fn number(value: Option<&Value>) -> Option<f64> {
    value.and_then(Value::as_f64).filter(|n| n.is_finite())
}

pub(crate) fn parse_inventory(raw: &Value) -> Option<Inventory> {
    let o = raw.as_object()?;
    let monitors = as_array(o.get("monitors"))
        .into_iter()
        .take(64)
        .filter_map(Value::as_object)
        .filter_map(parse_monitor)
        .collect();
    let adapters = as_array(o.get("adapters"))
        .into_iter()
        .take(64)
        .filter_map(Value::as_object)
        .filter_map(parse_adapter)
        .collect();
    Some(Inventory { monitors, adapters })
}

fn parse_monitor(r: &Map<String, Value>) -> Option<Monitor> {
    let instance = text(r.get("instance"), 512);
    if instance.is_empty() {
        return None;
    }
    let parent = text(r.get("parent"), 512);
    Some(Monitor {
        instance,
        name: text(r.get("name"), 64).trim().to_owned(),
        output_technology: number(r.get("outputTechnology")),
        active: r.get("active") != Some(&Value::Bool(false)),
        parent: (!parent.is_empty()).then_some(parent),
    })
}

fn parse_adapter(r: &Map<String, Value>) -> Option<Adapter> {
    let instance_id = text(r.get("instanceId"), 512);
    if instance_id.is_empty() {
        return None;
    }
    let status = text(r.get("status"), 32);
    let hardware_ids = as_array(r.get("hardwareIds"))
        .into_iter()
        .map(|h| text(Some(h), 512))
        .filter(|h| !h.is_empty())
        .take(32)
        .collect();
    Some(Adapter {
        name: text(r.get("name"), 256),
        instance_id,
        status: if status.is_empty() {
            "Unknown".into()
        } else {
            status
        },
        problem: number(r.get("problem")).unwrap_or(0.0),
        hardware_ids,
    })
}

/// One PowerShell run that lists monitors (WMI) and display adapters (PnP). The slow parent lookup
/// only runs for monitors that are not already recognised.
pub(crate) const INVENTORY_SCRIPT: &str = r#"
$ErrorActionPreference = 'SilentlyContinue'
$ProgressPreference = 'SilentlyContinue'
$dec = { param($a) -join ($a | Where-Object { $_ -ne 0 } | ForEach-Object { [char]$_ }) }
$conn = @{}
Get-CimInstance -Namespace root\wmi -ClassName WmiMonitorConnectionParams | ForEach-Object { $conn[$_.InstanceName] = [int64]$_.VideoOutputTechnology }
$mons = @(Get-CimInstance -Namespace root\wmi -ClassName WmiMonitorID | ForEach-Object {
  $inst = $_.InstanceName; $pnp = $inst -replace '_\d+$',''
  $tech = $conn[$inst]
  $parent = $null
  if ($inst -notmatch '^DISPLAY\\(MTT1337|SMKD1CE|PSCCDD0)\\' -and $tech -ne 2147483648) {
    $parent = (Get-PnpDeviceProperty -InstanceId $pnp -KeyName DEVPKEY_Device_Parent).Data
  }
  [pscustomobject]@{
    instance = $inst; manufacturer = (& $dec $_.ManufacturerName); product = (& $dec $_.ProductCodeID)
    name = (& $dec $_.UserFriendlyName); outputTechnology = $tech; active = [bool]$_.Active; parent = $parent
  }
})
$adapters = @(Get-PnpDevice -Class Display -PresentOnly | ForEach-Object {
  [pscustomobject]@{
    name = $_.FriendlyName; instanceId = $_.InstanceId; status = "$($_.Status)"
    problem = [int]$_.ConfigManagerErrorCode; hardwareIds = @($_.HardwareID)
  }
})
[pscustomobject]@{ monitors = $mons; adapters = $adapters } | ConvertTo-Json -Depth 4 -Compress
"#;

// ---- the state the user sees --------------------------------------------------------------------

/// What the panel shows about virtual displays. `inventory` is `None` when it could not be read;
/// `vdd_pipe` tells whether the control pipe of the Virtual Display Driver answered.
pub(crate) fn derive_info(inventory: Option<&Inventory>, vdd_pipe: bool) -> VirtualDisplayInfo {
    let adapters = inventory.map(virtual_adapters).unwrap_or_default();
    let active = inventory.is_some_and(|inv| active_virtual_monitors(inv).next().is_some());
    let vdd = adapters.iter().find(|a| a.kind == DriverKind::Vdd);
    let info =
        |installed, name: Option<&str>, controllable, active, hint: String| VirtualDisplayInfo {
            driver_installed: installed,
            driver_name: name.map(str::to_owned),
            controllable,
            active,
            hint: Some(hint),
        };
    if vdd.is_some() || vdd_pipe {
        let enabled = vdd_pipe || vdd.is_some_and(|a| a.enabled);
        let hint = if !enabled {
            "The Virtual Display Driver is switched off. Turn the virtual display on here (Windows asks for administrator permission) or enable it in Device Manager."
        } else if active {
            "Windows treats the virtual display as an extra screen. If it shows the same picture as your main screen, press Windows+P and choose Extend."
        } else {
            "The Virtual Display Driver is installed but shows no screen right now. Turn the virtual display on to add one."
        };
        // Switching needs the adapter's instance id (pnputil) or the control pipe.
        return info(true, Some(VDD_NAME), true, active, hint.into());
    }
    if let Some(other) = adapters.first() {
        let hint = match other.kind {
            DriverKind::SudoVda => {
                "Apollo creates its virtual displays itself while it streams. Start it in Apollo and the display shows up here."
            }
            DriverKind::Parsec => {
                "Parsec adds its virtual display while a Parsec session uses it. Add it in Parsec and it shows up here."
            }
            _ => {
                "Add or remove screens of this driver with its own tools. Farscreen lists them when they are attached."
            }
        };
        return info(true, Some(other.kind.name()), false, active, hint.into());
    }
    if active {
        let hint = "A virtual display is attached. Farscreen lists it with your screens.";
        return info(
            true,
            Some(DriverKind::Other.name()),
            false,
            true,
            hint.into(),
        );
    }
    let hint = format!(
        "Windows needs a display driver to add an extra screen, and Farscreen does not install drivers. To add one, install the free Virtual Display Driver, for example with: {VDD_WINGET}"
    );
    info(false, None, false, false, hint)
}
