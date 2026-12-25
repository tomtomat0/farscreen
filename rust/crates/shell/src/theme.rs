//! Light and dark: what the system uses, what the user chose for Farscreen, and the matching colours.

use crate::state::ThemeChoice;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
pub(crate) use self::linux::{FRAMED, gtk_is_dark, is_panel_unknown};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Theme {
    /// Pages and windows.
    pub dark: bool,
    /// The taskbar, or on Linux the panel with the tray, can differ from the apps.
    pub dark_taskbar: bool,
    pub choice: ThemeChoice,
}

impl Theme {
    /// Page background of src/ui/app.css, shown until the page has painted.
    pub fn background(&self) -> (u8, u8, u8) {
        if self.dark {
            (0x14, 0x1a, 0x3a)
        } else {
            (0xec, 0xee, 0xf8)
        }
    }
}
