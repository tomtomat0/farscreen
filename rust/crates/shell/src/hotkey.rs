//! Global hotkeys, written like Electron's accelerators, which is what the settings store.

use std::{cell::RefCell, str::FromStr};

use windows::Win32::{
    Foundation::HWND,
    UI::Input::KeyboardAndMouse::{
        HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, RegisterHotKey,
        UnregisterHotKey, VIRTUAL_KEY, VK_ADD, VK_BACK, VK_DECIMAL, VK_DELETE, VK_DIVIDE, VK_DOWN,
        VK_END, VK_ESCAPE, VK_F1, VK_HOME, VK_INSERT, VK_LEFT, VK_MEDIA_NEXT_TRACK,
        VK_MEDIA_PLAY_PAUSE, VK_MEDIA_PREV_TRACK, VK_MEDIA_STOP, VK_MULTIPLY, VK_NEXT, VK_NUMPAD0,
        VK_OEM_PLUS, VK_PRIOR, VK_RETURN, VK_RIGHT, VK_SNAPSHOT, VK_SPACE, VK_SUBTRACT, VK_TAB,
        VK_UP, VK_VOLUME_DOWN, VK_VOLUME_MUTE, VK_VOLUME_UP,
    },
};

use crate::{
    error::{Result, ShellError},
    win::loword,
};

/// Parsed from text such as `CommandOrControl+Shift+F`: modifiers, then one key.
///
/// The keys are letters, digits, F1 to F24 and the named keys of isValidShortcut in
/// src/main/shell/settings.ts. Other punctuation is refused: where it sits depends on the keyboard
/// layout, and the settings page never records it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Hotkey {
    modifiers: u32,
    key: u32,
}

impl FromStr for Hotkey {
    type Err = ShellError;

    fn from_str(text: &str) -> Result<Self> {
        parse(text).ok_or_else(|| ShellError::Hotkey(text.to_owned()))
    }
}

fn parse(text: &str) -> Option<Hotkey> {
    let lower = text.to_ascii_lowercase();
    let mut parts: Vec<_> = lower.split('+').map(str::trim).collect();
    let name = parts.pop()?;
    let mut modifiers = HOT_KEY_MODIFIERS(0);
    for part in parts {
        modifiers |= match part {
            "commandorcontrol" | "cmdorctrl" | "control" | "ctrl" => MOD_CONTROL,
            "alt" | "option" => MOD_ALT,
            "altgr" => MOD_CONTROL | MOD_ALT,
            "shift" => MOD_SHIFT,
            "super" | "meta" | "command" | "cmd" => MOD_WIN,
            _ => return None,
        };
    }
    let function = name
        .strip_prefix('f')
        .and_then(|n| n.parse::<u16>().ok())
        .filter(|n| (1..=24).contains(n));
    let key = match function {
        Some(n) => VIRTUAL_KEY(VK_F1.0 + n - 1),
        None => named_key(name)?,
    };
    // Without Ctrl, Alt or the Windows key ordinary typing would be swallowed everywhere.
    let safe = function.is_some()
        || name.starts_with("media")
        || modifiers.0 & (MOD_CONTROL | MOD_ALT | MOD_WIN).0 != 0;
    safe.then_some(Hotkey {
        modifiers: modifiers.0,
        key: key.0.into(),
    })
}

fn named_key(name: &str) -> Option<VIRTUAL_KEY> {
    if let &[c] = name.as_bytes()
        && c.is_ascii_alphanumeric()
    {
        return Some(VIRTUAL_KEY(c.to_ascii_uppercase().into()));
    }
    Some(match name {
        "plus" => VK_OEM_PLUS,
        "space" => VK_SPACE,
        "tab" => VK_TAB,
        "backspace" => VK_BACK,
        "delete" => VK_DELETE,
        "insert" => VK_INSERT,
        "return" | "enter" => VK_RETURN,
        "up" => VK_UP,
        "down" => VK_DOWN,
        "left" => VK_LEFT,
        "right" => VK_RIGHT,
        "home" => VK_HOME,
        "end" => VK_END,
        "pageup" => VK_PRIOR,
        "pagedown" => VK_NEXT,
        "escape" | "esc" => VK_ESCAPE,
        "volumeup" => VK_VOLUME_UP,
        "volumedown" => VK_VOLUME_DOWN,
        "volumemute" => VK_VOLUME_MUTE,
        "medianexttrack" => VK_MEDIA_NEXT_TRACK,
        "mediaprevioustrack" => VK_MEDIA_PREV_TRACK,
        "mediastop" => VK_MEDIA_STOP,
        "mediaplaypause" => VK_MEDIA_PLAY_PAUSE,
        "printscreen" => VK_SNAPSHOT,
        "numdec" => VK_DECIMAL,
        "numadd" => VK_ADD,
        "numsub" => VK_SUBTRACT,
        "nummult" => VK_MULTIPLY,
        "numdiv" => VK_DIVIDE,
        _ => {
            let digit = name.strip_prefix("num")?;
            let &[c @ b'0'..=b'9'] = digit.as_bytes() else {
                return None;
            };
            VIRTUAL_KEY(VK_NUMPAD0.0 + u16::from(c - b'0'))
        }
    })
}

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_the_settings_hold() {
        let (ctrl, alt, shift, win) = (MOD_CONTROL.0, MOD_ALT.0, MOD_SHIFT.0, MOD_WIN.0);
        for (text, modifiers, key) in [
            ("CommandOrControl+Shift+F", ctrl | shift, u32::from(b'F')),
            ("CommandOrControl+5", ctrl, u32::from(b'5')),
            ("Super+Alt+PageUp", win | alt, 0x21),
            ("CommandOrControl+Plus", ctrl, 0xbb),
            ("F11", 0, 0x7a),
            ("Shift+F24", shift, 0x87),
            ("MediaPlayPause", 0, 0xb3),
            (" ctrl + alt + num7 ", ctrl | alt, 0x67),
            ("AltGr+Space", ctrl | alt, 0x20),
        ] {
            assert_eq!(parse(text), Some(Hotkey { modifiers, key }), "{text}");
        }
    }

    #[test]
    fn refuses_what_would_swallow_typing_or_is_no_key() {
        for text in [
            "",
            "+",
            "A",
            "Shift+A",
            "Space",
            "Ctrl",
            "Ctrl+",
            "Ctrl+Shift",
            "Hyper+A",
            "Ctrl+F0",
            "Ctrl+F25",
            "Ctrl+num",
            "Ctrl+num10",
            "Ctrl+é",
            "VolumeUp",
            "Ctrl+A+B",
            "Ctrl+#",
        ] {
            assert_eq!(parse(text), None, "{text}");
        }
    }
}
