//! What the service does on Linux only: says where extra screens come from, reads the firewalls and
//! keeps the autostart file.

use super::Platform;
use crate::linux::firewall::Rules;
use crate::linux::login::{Entry, desktop_entry, read_entry};
use crate::seams::ExtraScreen;
use farscreen_core::{PlatformService, Result};
use farscreen_model::{ErrorCode, FarscreenError, VirtualDisplayInfo};
use std::io;
use std::rc::Rc;

pub(super) const NAME: &str = "the desktop";
pub(super) const LINK_NOT_OPENED: &str = "The desktop did not open the link.";
pub(super) const LOGIN_REFUSED: &str = "Farscreen could not change whether it starts at sign-in.";

const HINT_X11: &str = "Farscreen cannot add a screen in an X11 session. Some desktops can in a Wayland session, which you choose when you sign in.";
const HINT_PORTAL: &str = "Choose “Extra screen” from the list of screens. Your desktop then adds a screen that exists only on the device you send to.";
const HINT_NOT_OFFERED: &str = "This desktop does not let programs add a screen.";
const HINT_UNKNOWN: &str = "The desktop did not say whether it can add a screen. Farscreen asks xdg-desktop-portal for that.";
const NO_SWITCH: &str = "There is no extra screen that Farscreen could switch on or off here.";
const NO_CAST: &str =
    "Linux has no system panel for wireless displays. Choose a device in Farscreen instead.";

pub(super) type Firewall = Rules;

impl Platform {
    /// Farscreen keeps no helper programs on Linux.
    pub(super) fn end_helpers(&self) {}

    /// Names of outputs that display servers make up, and of the portal's extra screen.
    /// "Virtual-1" is not one of them: that is the ordinary screen of a virtual machine.
    pub(super) fn is_virtual_name(&self, name: &str) -> bool {
        let numbered = |prefix: &str| {
            let number = name.trim().strip_prefix(prefix);
            number.is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        };
        // wlroots, Intel's X11 driver, and the X11 driver without a card.
        numbered("HEADLESS-")
            || numbered("VIRTUAL")
            || numbered("DUMMY")
            || name.trim() == "Extra screen"
    }

    /// Nothing can be switched: the desktop adds the screen when it is chosen as the source.
    pub(super) async fn switch(me: Rc<Self>, _enabled: bool) -> Result<VirtualDisplayInfo> {
        let info = Self::refresh(&me).await;
        let text = info.hint.unwrap_or_else(|| NO_SWITCH.into());
        Err(FarscreenError::new(ErrorCode::Unsupported, text))
    }

    pub(super) async fn read_firewall(me: Rc<Self>) -> Firewall {
        me.seams.firewall.read().await
    }

    pub(super) async fn open_cast(_me: Rc<Self>) -> Result<()> {
        Err(FarscreenError::new(ErrorCode::Unsupported, NO_CAST))
    }

    pub(super) fn login_entry(&self) -> Option<bool> {
        let text = match self.seams.login.read() {
            Ok(Some(text)) => text,
            Ok(None) => return Some(false),
            Err(e) => {
                tracing::warn!("could not read the sign-in entry: {e}");
                return Some(false);
            }
        };
        match read_entry(&text, &self.seams.exe) {
            Entry::On => Some(true),
            // People can switch start-up programs off in the settings of the desktop.
            Entry::SwitchedOff => None,
            Entry::NotOurs => Some(false),
        }
    }

    pub(super) fn write_login_entry(&self, on: bool) -> io::Result<()> {
        if on {
            let entry = desktop_entry(&self.seams.exe)?;
            self.seams.login.write(Some(&entry))
        } else {
            self.seams.login.write(None)
        }
    }
}

pub(super) async fn do_refresh(me: Rc<Platform>) -> VirtualDisplayInfo {
    if me.closed.get() {
        return me.virtual_display();
    }
    let extra = me.seams.screens.extra_screen().await;
    if me.closed.get() {
        return me.virtual_display();
    }
    me.set_info(info(extra));
    me.virtual_display()
}

fn info(extra: ExtraScreen) -> VirtualDisplayInfo {
    let hint = match extra {
        ExtraScreen::X11 => HINT_X11,
        ExtraScreen::Portal => HINT_PORTAL,
        ExtraScreen::NotOffered => HINT_NOT_OFFERED,
        ExtraScreen::Unknown => HINT_UNKNOWN,
    };
    VirtualDisplayInfo {
        // Nothing has to be installed where the desktop does it.
        driver_installed: extra == ExtraScreen::Portal,
        driver_name: None,
        controllable: false,
        active: false,
        hint: Some(hint.into()),
    }
}
