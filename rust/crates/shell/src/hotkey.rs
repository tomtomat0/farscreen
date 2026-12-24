//! Global hotkeys, written like Electron's accelerators, which is what the settings store.

use std::str::FromStr;

use crate::error::{Result, ShellError};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
pub(crate) use self::linux::{
    GrabNews, Grabs, SAME_KEYS, accelerator, is_layout_news, is_shifted_character, needs_shift,
    portal_trigger, read_qt, read_trigger,
};
#[cfg(windows)]
pub(crate) use self::windows::Registered;

// The numbers of Windows (MOD_* and VK_*). Linux translates them to keysyms.
const ALT: u32 = 1;
const CONTROL: u32 = 2;
const SHIFT: u32 = 4;
const SUPER: u32 = 8;
const F1: u32 = 0x70;
const NUMPAD0: u32 = 0x60;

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
    let mut modifiers = 0;
    for part in parts {
        modifiers |= match part {
            "commandorcontrol" | "cmdorctrl" | "control" | "ctrl" => CONTROL,
            "alt" | "option" => ALT,
            "altgr" => CONTROL | ALT,
            "shift" => SHIFT,
            "super" | "meta" | "command" | "cmd" => SUPER,
            _ => return None,
        };
    }
    let function = name
        .strip_prefix('f')
        .and_then(|n| n.parse::<u32>().ok())
        .filter(|n| (1..=24).contains(n));
    let key = match function {
        Some(n) => F1 + n - 1,
        None => named_key(name)?,
    };
    // Without Ctrl, Alt or the Windows key ordinary typing would be swallowed everywhere.
    let safe =
        function.is_some() || name.starts_with("media") || modifiers & (CONTROL | ALT | SUPER) != 0;
    safe.then_some(Hotkey { modifiers, key })
}

fn named_key(name: &str) -> Option<u32> {
    if let &[c] = name.as_bytes()
        && c.is_ascii_alphanumeric()
    {
        return Some(c.to_ascii_uppercase().into());
    }
    Some(match name {
        "plus" => 0xbb,
        "space" => 0x20,
        "tab" => 0x09,
        "backspace" => 0x08,
        "delete" => 0x2e,
        "insert" => 0x2d,
        "return" | "enter" => 0x0d,
        "up" => 0x26,
        "down" => 0x28,
        "left" => 0x25,
        "right" => 0x27,
        "home" => 0x24,
        "end" => 0x23,
        "pageup" => 0x21,
        "pagedown" => 0x22,
        "escape" | "esc" => 0x1b,
        "volumeup" => 0xaf,
        "volumedown" => 0xae,
        "volumemute" => 0xad,
        "medianexttrack" => 0xb0,
        "mediaprevioustrack" => 0xb1,
        "mediastop" => 0xb2,
        "mediaplaypause" => 0xb3,
        "printscreen" => 0x2c,
        "numdec" => 0x6e,
        "numadd" => 0x6b,
        "numsub" => 0x6d,
        "nummult" => 0x6a,
        "numdiv" => 0x6f,
        _ => {
            let digit = name.strip_prefix("num")?;
            let &[c @ b'0'..=b'9'] = digit.as_bytes() else {
                return None;
            };
            NUMPAD0 + u32::from(c - b'0')
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_the_settings_hold() {
        let (ctrl, alt, shift, win) = (CONTROL, ALT, SHIFT, SUPER);
        for (text, modifiers, key) in [
            ("CommandOrControl+Shift+F", ctrl | shift, u32::from(b'F')),
            ("CommandOrControl+5", ctrl, u32::from(b'5')),
            ("Super+Alt+PageUp", win | alt, 0x21),
            ("CommandOrControl+Plus", ctrl, 0xbb),
            ("Shift+Super+F9", shift | win, 0x78),
            ("CommandOrControl+Alt+Backspace", ctrl | alt, 0x08),
            ("Super+PrintScreen", win, 0x2c),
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

    #[cfg(windows)]
    #[test]
    fn the_numbers_are_those_of_windows() {
        use ::windows::Win32::UI::Input::KeyboardAndMouse::*;
        assert_eq!(
            [ALT, CONTROL, SHIFT, SUPER],
            [MOD_ALT.0, MOD_CONTROL.0, MOD_SHIFT.0, MOD_WIN.0]
        );
        for (name, key) in [
            ("f1", VK_F1),
            ("num0", VK_NUMPAD0),
            ("plus", VK_OEM_PLUS),
            ("space", VK_SPACE),
            ("tab", VK_TAB),
            ("backspace", VK_BACK),
            ("delete", VK_DELETE),
            ("insert", VK_INSERT),
            ("enter", VK_RETURN),
            ("up", VK_UP),
            ("down", VK_DOWN),
            ("left", VK_LEFT),
            ("right", VK_RIGHT),
            ("home", VK_HOME),
            ("end", VK_END),
            ("pageup", VK_PRIOR),
            ("pagedown", VK_NEXT),
            ("esc", VK_ESCAPE),
            ("volumeup", VK_VOLUME_UP),
            ("volumedown", VK_VOLUME_DOWN),
            ("volumemute", VK_VOLUME_MUTE),
            ("medianexttrack", VK_MEDIA_NEXT_TRACK),
            ("mediaprevioustrack", VK_MEDIA_PREV_TRACK),
            ("mediastop", VK_MEDIA_STOP),
            ("mediaplaypause", VK_MEDIA_PLAY_PAUSE),
            ("printscreen", VK_SNAPSHOT),
            ("numdec", VK_DECIMAL),
            ("numadd", VK_ADD),
            ("numsub", VK_SUBTRACT),
            ("nummult", VK_MULTIPLY),
            ("numdiv", VK_DIVIDE),
        ] {
            let found = parse(&format!("Ctrl+{name}")).map(|h| h.key);
            assert_eq!(found, Some(key.0.into()), "{name}");
        }
    }
}
