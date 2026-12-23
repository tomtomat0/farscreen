//! Windows services outside media and network.

use crate::{Event, Events, Lease, Result, Task};
use farscreen_model::{Command, VirtualDisplayInfo};
use std::path::PathBuf;
use std::rc::Rc;

/// Keeps the panel open while a prompt or dialog of Windows has the focus. app makes it from
/// `ShellHandle::system_prompt`.
pub type HoldPanel = Rc<dyn Fn() -> Lease>;

impl Event for VirtualDisplayInfo {
    fn replaces(&self, _older: &Self) -> bool {
        true
    }
}

pub trait PlatformService {
    fn virtual_display(&self) -> VirtualDisplayInfo;
    fn refresh_virtual_display(&self) -> Task<VirtualDisplayInfo>;
    /// Asks for administrator permission, and holds the panel meanwhile ([`HoldPanel`]).
    fn set_virtual_display(&self, enabled: bool) -> Task<Result<VirtualDisplayInfo>>;
    fn is_virtual_monitor_name(&self, name: &str) -> bool;
    /// The Cast panel of Windows.
    fn open_system_cast(&self) -> Task<Result<()>>;
    /// Only `input.*`. Carried out in order on the input thread.
    fn input(&self, command: &Command);
    fn check_inbound_reachable(&self, port: u16) -> Task<bool>;
    /// The name of a firewall that is switched on and did not tell the last check what it lets in.
    fn unread_firewall(&self) -> Option<&'static str> {
        None
    }
    /// Keeps the computer awake, and with `display` also the screen.
    fn keep_awake(&self, display: bool) -> Lease;
    /// Whether we start at sign-in. `None`: switched off in the Task Manager.
    fn login_item(&self) -> Option<bool>;
    fn set_login_item(&self, on: bool) -> Result<()>;
    /// https, or our own page on loopback.
    fn open_url(&self, url: &str) -> Task<Result<()>>;
    /// Empty when the user cancelled. Holds the panel ([`HoldPanel`]). `owner` is a window handle.
    fn pick_media(&self, owner: Option<isize>) -> Task<Result<Vec<PathBuf>>>;
    fn events(&self) -> &Events<VirtualDisplayInfo>;
}
