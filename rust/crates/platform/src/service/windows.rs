//! What the service does on Windows only: the virtual display driver, the Cast panel, the inbound
//! rules of Windows Firewall and the Run key.

use super::Platform;
use crate::classify::{
    DriverKind, INVENTORY_SCRIPT, Inventory, VDD_NAME, derive_info, is_virtual_label,
    parse_inventory, virtual_adapters, virtual_monitor_names,
};
use crate::firewall::{Verdict, firewall_script, parse_facts, verdict};
use crate::scripts::last_json_line;
use crate::seams::{Elevated, login_command, program_of};
use crate::windows_calls::system_root;
use farscreen_core::{PlatformService, Result};
use farscreen_model::{Command, CommandOrigin, ErrorCode, FarscreenError, VirtualDisplayInfo};
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::io;
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;
use tokio::time::Instant;

/// Undocumented but long-standing URI of the "Connect to a wireless display" flyout (Win+K).
pub(crate) const CAST_URI: &str = "ms-settings-connectabledevices:devicediscovery";
pub(crate) const CAST_FALLBACK_URI: &str = "ms-settings:display";
const CAST_SCHEME: &str = "ms-settings-connectabledevices";

const INVENTORY_LIMIT: Duration = Duration::from_secs(30);
const FIREWALL_LIMIT: Duration = Duration::from_secs(20);

pub(super) const NAME: &str = "Windows";
pub(super) const LINK_NOT_OPENED: &str = "Windows did not open the link.";
pub(super) const LOGIN_REFUSED: &str =
    "Windows did not let Farscreen change whether it starts at sign-in.";

/// What the last look at the displays found.
#[derive(Default)]
pub(super) struct Machine {
    inventory: RefCell<Option<Inventory>>,
    names: RefCell<BTreeSet<String>>,
}

/// Whether nothing blocks our program. The rules are for the program, not for a port.
#[derive(Clone)]
pub(super) struct Firewall(bool);

impl Firewall {
    pub fn reachable(&self, _port: u16) -> bool {
        self.0
    }
}

impl Platform {
    pub(super) fn end_helpers(&self) {
        self.seams.scripts.end_all();
    }

    pub(super) fn is_virtual_name(&self, name: &str) -> bool {
        is_virtual_label(name)
            || self
                .machine
                .names
                .borrow()
                .contains(&name.trim().to_lowercase())
    }

    pub(super) async fn switch(me: Rc<Self>, enabled: bool) -> Result<VirtualDisplayInfo> {
        let info = Self::refresh(&me).await;
        if info.active == enabled {
            return Ok(info);
        }
        let adapter = me.machine.inventory.borrow().as_ref().and_then(|inv| {
            let mut adapters = virtual_adapters(inv).into_iter();
            adapters.find(|a| a.kind == DriverKind::Vdd)
        });
        if !info.driver_installed
            || !info.controllable
            || info.driver_name.as_deref() != Some(VDD_NAME)
        {
            let text = info.hint.unwrap_or_else(|| {
                "No virtual display driver that Farscreen can switch is installed.".into()
            });
            return Err(FarscreenError::new(ErrorCode::Unsupported, text));
        }
        if enabled {
            match adapter {
                Some(a) if !a.enabled => me.set_adapter(&a.instance_id, true).await?,
                // The adapter runs but shows no monitor: re-initialise it (at least one screen).
                _ => me.seams.vdd.reload().await.map_err(|e| {
                    let text = "The Virtual Display Driver did not respond. Restart it in Device Manager and try again.";
                    FarscreenError::new(ErrorCode::Unreachable, text).with_source(e)
                })?,
            }
        } else {
            // The driver always keeps one screen, so off means switching the adapter off.
            let Some(a) = adapter else {
                let text = "Windows did not report the Virtual Display Driver adapter, so it cannot be switched off from here.";
                return Err(FarscreenError::new(ErrorCode::Unsupported, text));
            };
            me.set_adapter(&a.instance_id, false).await?;
        }
        Self::wait_for_active(me, enabled).await
    }

    /// `pnputil /enable-device` or `/disable-device`, through the administrator prompt.
    async fn set_adapter(&self, instance_id: &str, on: bool) -> Result<()> {
        if !safe_instance_id(instance_id) {
            let text = "The display adapter has an unexpected name.";
            return Err(FarscreenError::new(ErrorCode::Internal, text));
        }
        let program = format!("{}\\System32\\pnputil.exe", system_root());
        let verb = if on {
            "/enable-device"
        } else {
            "/disable-device"
        };
        let state = if on { "on" } else { "off" };
        match self
            .seams
            .elevator
            .run(program, format!("{verb} \"{instance_id}\""))
            .await
        {
            Elevated::Ok => Ok(()),
            Elevated::Cancelled => Err(FarscreenError::new(
                ErrorCode::Cancelled,
                format!(
                    "The virtual display was not switched {state} because Windows did not get administrator permission."
                ),
            )),
            Elevated::Failed => Err(FarscreenError::new(
                ErrorCode::Rejected,
                format!(
                    "Windows could not switch the virtual display {state}. Try it in Device Manager under Display adapters."
                ),
            )),
        }
    }

    async fn wait_for_active(me: Rc<Self>, enabled: bool) -> Result<VirtualDisplayInfo> {
        let deadline = Instant::now() + me.seams.switch_wait;
        loop {
            tokio::time::sleep(me.seams.switch_poll).await;
            if me.closed.get() {
                return Ok(me.virtual_display());
            }
            let info = Self::refresh(&me).await;
            if info.active == enabled {
                return Ok(info);
            }
            if Instant::now() >= deadline {
                let text = if enabled {
                    "The virtual display did not appear. Check the Virtual Display Driver in Device Manager."
                } else {
                    "The virtual display is still attached. Check the Virtual Display Driver in Device Manager."
                };
                return Err(FarscreenError::new(ErrorCode::Unreachable, text));
            }
        }
    }

    pub(super) async fn read_firewall(me: Rc<Self>) -> Firewall {
        let exe = me.seams.exe.display().to_string();
        let result = me
            .seams
            .scripts
            .run(firewall_script(&exe), FIREWALL_LIMIT)
            .await;
        let facts = last_json_line(&result.stdout)
            .as_ref()
            .and_then(parse_facts);
        // Unknown means "do not alarm the user".
        let verdict = facts.as_ref().map_or(Verdict::Undecided, verdict);
        if verdict == Verdict::Blocked {
            tracing::info!(
                "Windows Firewall has a rule that blocks incoming connections to Farscreen"
            );
        }
        Firewall(verdict != Verdict::Blocked)
    }

    pub(super) async fn open_cast(me: Rc<Self>) -> Result<()> {
        // Explorer opens even an unknown scheme, with a "find an app" dialog: check first.
        if me.seams.launcher.scheme_registered(CAST_SCHEME) && me.open(CAST_URI).await {
            return Ok(());
        }
        if me.open(CAST_FALLBACK_URI).await {
            return Ok(());
        }
        let text = "Windows did not open the Cast panel. Press Windows+K to open it.";
        Err(FarscreenError::new(ErrorCode::Internal, text))
    }

    pub(super) fn login_entry(&self) -> Option<bool> {
        let command = match self.seams.login.command_line() {
            Ok(Some(command)) => command,
            Ok(None) => return Some(false),
            Err(e) => {
                tracing::warn!("could not read the sign-in entry: {e}");
                return Some(false);
            }
        };
        if !same_program(program_of(&command), &self.seams.exe) {
            return Some(false);
        }
        match self.seams.login.approval() {
            // People can switch start-up apps off in the Task Manager.
            Ok(Some(bytes)) if bytes.first().is_some_and(|b| b & 1 == 1) => None,
            _ => Some(true),
        }
    }

    pub(super) fn write_login_entry(&self, on: bool) -> io::Result<()> {
        let login = &self.seams.login;
        if on {
            let command = login_command(&self.seams.exe);
            login
                .set_command_line(Some(&command))
                .and_then(|()| login.clear_approval())
        } else {
            login.clear_approval().and(login.set_command_line(None))
        }
    }
}

pub(super) async fn do_refresh(me: Rc<Platform>) -> VirtualDisplayInfo {
    if me.closed.get() {
        return me.virtual_display();
    }
    let ping = me.seams.vdd.ping();
    let script = me
        .seams
        .scripts
        .run(INVENTORY_SCRIPT.into(), INVENTORY_LIMIT);
    let (pipe, result) = tokio::join!(ping, script);
    if me.closed.get() {
        return me.virtual_display();
    }
    match last_json_line(&result.stdout)
        .as_ref()
        .and_then(parse_inventory)
    {
        Some(inventory) => *me.machine.inventory.borrow_mut() = Some(inventory),
        None => {
            let late = if result.timed_out { " (timed out)" } else { "" };
            tracing::warn!("display inventory unavailable{late}");
        }
    }
    let names = me
        .machine
        .inventory
        .borrow()
        .as_ref()
        .map(virtual_monitor_names);
    let names = names.unwrap_or_default();
    let changed = *me.machine.names.borrow() != names;
    *me.machine.names.borrow_mut() = names;
    let info = derive_info(me.machine.inventory.borrow().as_ref(), pipe);
    me.set_info(info);
    if changed {
        // Sources classify screens with these names. The command starts now; nobody waits.
        drop(
            me.base
                .bus
                .execute(Command::SourcesRefresh, CommandOrigin::Internal),
        );
    }
    me.virtual_display()
}

/// Characters of a PnP instance id; anything else never reaches the command line.
fn safe_instance_id(id: &str) -> bool {
    (1..=200).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"\\&_.#{}-".contains(&b))
}

fn same_program(a: &str, b: &Path) -> bool {
    let norm = |s: &str| s.trim().replace('/', "\\").to_lowercase();
    !a.trim().is_empty() && norm(a) == norm(&b.display().to_string())
}
