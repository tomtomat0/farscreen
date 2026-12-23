//! Hotkeys registered with Windows for the control window.

use std::cell::RefCell;

use windows::Win32::{
    Foundation::HWND,
    UI::Input::KeyboardAndMouse::{
        HOT_KEY_MODIFIERS, MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey,
    },
};

use super::Hotkey;
use crate::{error::ShellError, win::loword};

/// The hotkeys Windows has accepted for the control window.
#[derive(Default)]
pub(crate) struct Registered(RefCell<Vec<(u16, Hotkey)>>);

impl Registered {
    /// Returns the ones Windows refused.
    pub fn replace(&self, owner: HWND, hotkeys: Vec<(u16, Hotkey)>) -> Vec<(u16, ShellError)> {
        for at in 0..self.0.take().len() {
            // SAFETY: registered below, on the same thread.
            let _ = unsafe { UnregisterHotKey(Some(owner), at as i32) };
        }
        let mut refused = Vec::new();
        for (id, hotkey) in hotkeys {
            let mut accepted = self.0.borrow_mut();
            // A held key must not open and close the panel over and over.
            let modifiers = HOT_KEY_MODIFIERS(hotkey.modifiers) | MOD_NOREPEAT;
            // SAFETY: no pointers; `owner` belongs to this thread.
            match unsafe {
                RegisterHotKey(Some(owner), accepted.len() as i32, modifiers, hotkey.key)
            } {
                Ok(()) => accepted.push((id, hotkey)),
                Err(e) => refused.push((id, e.into())),
            }
        }
        refused
    }

    /// The app's id for a WM_HOTKEY. Found by the keys in `lparam`, as the message may be from
    /// before the last `replace`.
    pub fn pressed(&self, lparam: isize) -> Option<u16> {
        let keys = Hotkey {
            modifiers: loword(lparam as usize),
            key: loword(lparam as usize >> 16),
        };
        let accepted = self.0.borrow();
        accepted.iter().find(|(_, h)| *h == keys).map(|(id, _)| *id)
    }
}
