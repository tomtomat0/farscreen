//! Light and dark: what Windows uses, what the user chose for Farscreen, and the matching colours.

use std::ffi::c_void;

use windows::{
    Win32::{
        Foundation::{COLORREF, ERROR_SUCCESS, HWND},
        Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute},
        System::{
            LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW},
            Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW},
        },
    },
    core::{BOOL, PCSTR, PCWSTR, w},
};

use crate::state::ThemeChoice;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Theme {
    /// Pages and windows.
    pub dark: bool,
    /// The taskbar has its own switch, separate from the one for apps.
    pub dark_taskbar: bool,
    pub choice: ThemeChoice,
}

impl Theme {
    pub fn read(choice: ThemeChoice) -> Self {
        let dark = match choice {
            ThemeChoice::Dark => true,
            ThemeChoice::Light => false,
            ThemeChoice::System => !uses_light(w!("AppsUseLightTheme")),
        };
        Self {
            dark,
            dark_taskbar: !uses_light(w!("SystemUsesLightTheme")),
            choice,
        }
    }

    /// Page background of src/ui/app.css, shown until the page has painted.
    pub fn background(&self) -> (u8, u8, u8) {
        if self.dark {
            (0x14, 0x1a, 0x3a)
        } else {
            (0xec, 0xee, 0xf8)
        }
    }

    pub fn background_colorref(&self) -> COLORREF {
        let (r, g, b) = self.background();
        COLORREF(u32::from(r) | u32::from(g) << 8 | u32::from(b) << 16)
    }

    pub fn apply_to_frame(&self, hwnd: HWND) {
        let dark = BOOL::from(self.dark);
        // Only the colour of the title bar; nothing depends on it.
        // SAFETY: the attribute takes a BOOL, and size and pointer match it.
        let _ = unsafe {
            DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                (&raw const dark).cast(),
                size_of::<BOOL>() as u32,
            )
        };
    }

    /// Native menus have no documented dark mode. These uxtheme ordinals are the ones File Explorer
    /// uses, unchanged since Windows 10 1903; without them the menu is simply light.
    pub fn apply_to_menus(&self) {
        type Found = unsafe extern "system" fn() -> isize;
        type SetPreferredAppMode = unsafe extern "system" fn(i32) -> i32;
        type FlushMenuThemes = unsafe extern "system" fn();
        const ALLOW_DARK: i32 = 1;
        const FORCE_DARK: i32 = 2;
        const FORCE_LIGHT: i32 = 3;
        let mode = match self.choice {
            ThemeChoice::System => ALLOW_DARK,
            ThemeChoice::Dark => FORCE_DARK,
            ThemeChoice::Light => FORCE_LIGHT,
        };
        // SAFETY: an ordinal is passed as a pointer below 0x10000, and the signatures match the
        // functions at these ordinals on every Windows version that runs the WebView2 runtime.
        unsafe {
            let Ok(uxtheme) = LoadLibraryExW(w!("uxtheme.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)
            else {
                return;
            };
            let ordinal = |n: usize| GetProcAddress(uxtheme, PCSTR(n as *const u8));
            if let (Some(set), Some(flush)) = (ordinal(135), ordinal(136)) {
                std::mem::transmute::<Found, SetPreferredAppMode>(set)(mode);
                std::mem::transmute::<Found, FlushMenuThemes>(flush)();
            }
        }
    }
}

fn uses_light(value: PCWSTR) -> bool {
    let mut data = 0u32;
    let mut size = size_of::<u32>() as u32;
    // SAFETY: `data` has the size passed in `size`.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
            value,
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut data).cast::<c_void>()),
            Some(&mut size),
        )
    };
    status != ERROR_SUCCESS || data != 0
}
