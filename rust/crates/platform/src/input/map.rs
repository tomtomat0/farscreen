//! Turns remote input commands into actions for the input thread, and actions into the steps
//! `SendInput` takes. Pure. Linux starts from the same steps (`linux/events.rs`).
//!
//! `input.pointerMove` dx/dy are CSS pixels the finger moved (right and down positive).
//! `input.scroll` dx/dy are like `WheelEvent.deltaX/deltaY`: dy > 0 scrolls the content down.

use farscreen_model::{Command, KeyModifier, PointerAction, PointerButton, RemoteKey};

/// Longest text in one action (UTF-16 code units).
pub(crate) const MAX_TEXT_UNITS: usize = 2000;
/// Largest pointer step in one action (pixels).
pub(crate) const MAX_MOVE: i32 = 4000;
/// Largest wheel amount in one action (20 notches).
pub(crate) const MAX_WHEEL: i32 = 2400;
/// CSS pixels of scrolling per wheel notch.
pub(crate) const PX_PER_NOTCH: f64 = 40.0;

/// One thing the input thread does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Action {
    Move {
        dx: i32,
        dy: i32,
    },
    /// Windows wheel units (120 is one notch). `v > 0` scrolls up, `h > 0` scrolls right.
    Wheel {
        v: i32,
        h: i32,
    },
    Button(PointerButton, PointerAction),
    Text(String),
    /// Virtual-key code and "extended" flag, pressed in order and released in reverse.
    Keys(Vec<(u16, bool)>),
}

/// Virtual-key code and whether it is an extended key (needs `KEYEVENTF_EXTENDEDKEY`).
pub(crate) fn key_code(key: RemoteKey) -> (u16, bool) {
    match key {
        RemoteKey::Enter => (0x0d, false),
        RemoteKey::Escape => (0x1b, false),
        RemoteKey::Backspace => (0x08, false),
        RemoteKey::Tab => (0x09, false),
        RemoteKey::Space => (0x20, false),
        RemoteKey::Delete => (0x2e, true),
        RemoteKey::ArrowUp => (0x26, true),
        RemoteKey::ArrowDown => (0x28, true),
        RemoteKey::ArrowLeft => (0x25, true),
        RemoteKey::ArrowRight => (0x27, true),
        RemoteKey::Home => (0x24, true),
        RemoteKey::End => (0x23, true),
        RemoteKey::PageUp => (0x21, true),
        RemoteKey::PageDown => (0x22, true),
        RemoteKey::MediaPlayPause => (0xb3, true),
        RemoteKey::MediaNextTrack => (0xb0, true),
        RemoteKey::MediaPreviousTrack => (0xb1, true),
        RemoteKey::VolumeUp => (0xaf, true),
        RemoteKey::VolumeDown => (0xae, true),
        RemoteKey::VolumeMute => (0xad, true),
        RemoteKey::F5 => (0x74, false),
        RemoteKey::F11 => (0x7a, false),
    }
}

/// Left-hand modifier keys, in the order they are pressed. The Windows key is extended.
const MODIFIERS: [(KeyModifier, (u16, bool)); 4] = [
    (KeyModifier::Ctrl, (0xa2, false)),
    (KeyModifier::Alt, (0xa4, false)),
    (KeyModifier::Shift, (0xa0, false)),
    (KeyModifier::Meta, (0x5b, true)),
];

fn clamp(n: i64, limit: i32) -> i32 {
    n.clamp(-i64::from(limit), i64::from(limit)) as i32
}

/// Pointer acceleration: slow strokes stay precise, quick flicks cross the screen.
#[derive(Debug, Default)]
pub(crate) struct PointerAccel {
    rx: f64,
    ry: f64,
}

impl PointerAccel {
    pub const BASE: f64 = 1.2;
    pub const SLOPE: f64 = 0.06;
    pub const MAX_SPEED: f64 = 50.0;

    pub fn gain(dx: f64, dy: f64) -> f64 {
        Self::BASE + Self::SLOPE * dx.hypot(dy).min(Self::MAX_SPEED)
    }

    /// Whole pixels; fractions are carried to the next call so slow motion is not lost.
    pub fn apply(&mut self, dx: f64, dy: f64) -> (i32, i32) {
        if !dx.is_finite() || !dy.is_finite() {
            return (0, 0);
        }
        let g = Self::gain(dx, dy);
        let (fx, fy) = (dx * g + self.rx, dy * g + self.ry);
        let (ix, iy) = (fx.trunc(), fy.trunc());
        self.rx = fx - ix;
        self.ry = fy - iy;
        (clamp(ix as i64, MAX_MOVE), clamp(iy as i64, MAX_MOVE))
    }
}

/// Turns remote scroll deltas into wheel units, carrying fractions.
#[derive(Debug, Default)]
pub(crate) struct WheelAccumulator {
    rv: f64,
    rh: f64,
}

impl WheelAccumulator {
    /// `(vertical, horizontal)` wheel units.
    pub fn apply(&mut self, dx: f64, dy: f64) -> (i32, i32) {
        if !dx.is_finite() || !dy.is_finite() {
            return (0, 0);
        }
        // Content down (dy > 0) is a wheel turned towards the user: a negative delta.
        let fv = -dy * 120.0 / PX_PER_NOTCH + self.rv;
        let fh = dx * 120.0 / PX_PER_NOTCH + self.rh;
        let (v, h) = (fv.trunc(), fh.trunc());
        self.rv = fv - v;
        self.rh = fh - h;
        (clamp(v as i64, MAX_WHEEL), clamp(h as i64, MAX_WHEEL))
    }
}

/// The action of a button, text or key command; `None` for motion and anything else.
pub(crate) fn discrete_action(command: &Command) -> Option<Action> {
    match command {
        Command::InputPointerButton { button, action } => Some(Action::Button(*button, *action)),
        Command::InputText { text } => {
            let text = cut_text(text, MAX_TEXT_UNITS);
            (!text.is_empty()).then_some(Action::Text(text))
        }
        Command::InputKey { key, modifiers } => {
            let wanted = modifiers.as_deref().unwrap_or_default();
            let mut chord: Vec<(u16, bool)> = MODIFIERS
                .iter()
                .filter(|(m, _)| wanted.contains(m))
                .map(|(_, code)| *code)
                .collect();
            chord.push(key_code(*key));
            Some(Action::Keys(chord))
        }
        _ => None,
    }
}

/// At most `max` UTF-16 code units, never half a surrogate pair.
fn cut_text(text: &str, max: usize) -> String {
    let mut units = 0;
    text.chars()
        .take_while(|c| {
            units += c.len_utf16();
            units <= max
        })
        .collect()
}

// ---- the steps of SendInput -----------------------------------------------------------------

/// `MOUSEEVENTF_*` and `KEYEVENTF_*` values.
pub(crate) mod flags {
    pub const MOVE: u32 = 0x0001;
    pub const LEFT_DOWN: u32 = 0x0002;
    pub const LEFT_UP: u32 = 0x0004;
    pub const RIGHT_DOWN: u32 = 0x0008;
    pub const RIGHT_UP: u32 = 0x0010;
    pub const MIDDLE_DOWN: u32 = 0x0020;
    pub const MIDDLE_UP: u32 = 0x0040;
    pub const WHEEL: u32 = 0x0800;
    pub const HWHEEL: u32 = 0x1000;
    pub const EXTENDED: u32 = 0x0001;
    pub const KEY_UP: u32 = 0x0002;
}

/// One `INPUT` of `SendInput`, without the Windows types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    Mouse {
        dx: i32,
        dy: i32,
        data: i32,
        flags: u32,
    },
    /// A virtual key; the scan code is looked up when it is sent.
    Key { vk: u16, flags: u32 },
    /// One UTF-16 code unit typed as a character.
    Unit { unit: u16, up: bool },
}

fn mouse(flags: u32) -> Step {
    Step::Mouse {
        dx: 0,
        dy: 0,
        data: 0,
        flags,
    }
}

fn key(vk: u16, extended: bool, up: bool) -> Step {
    let flags = if extended { flags::EXTENDED } else { 0 } | if up { flags::KEY_UP } else { 0 };
    Step::Key { vk, flags }
}

/// What `SendInput` gets for an action.
pub(crate) fn steps(action: &Action) -> Vec<Step> {
    let mut out = Vec::new();
    match action {
        Action::Move { dx, dy } => out.push(Step::Mouse {
            dx: *dx,
            dy: *dy,
            data: 0,
            flags: flags::MOVE,
        }),
        Action::Wheel { v, h } => {
            let wheel = |data, flags| Step::Mouse {
                dx: 0,
                dy: 0,
                data,
                flags,
            };
            if *v != 0 {
                out.push(wheel(*v, flags::WHEEL));
            }
            if *h != 0 {
                out.push(wheel(*h, flags::HWHEEL));
            }
        }
        Action::Button(button, action) => {
            let (down, up) = match button {
                PointerButton::Left => (flags::LEFT_DOWN, flags::LEFT_UP),
                PointerButton::Right => (flags::RIGHT_DOWN, flags::RIGHT_UP),
                PointerButton::Middle => (flags::MIDDLE_DOWN, flags::MIDDLE_UP),
            };
            let presses: &[u32] = match action {
                PointerAction::Down => &[down],
                PointerAction::Up => &[up],
                PointerAction::Click => &[down, up],
                PointerAction::Double => &[down, up, down, up],
            };
            out.extend(presses.iter().map(|&f| mouse(f)));
        }
        Action::Text(text) => text_steps(text, &mut out),
        Action::Keys(chord) => {
            if chord.is_empty()
                || chord.len() > 6
                || chord.iter().any(|(vk, _)| !(1..=254).contains(vk))
            {
                return out;
            }
            out.extend(chord.iter().map(|&(vk, ext)| key(vk, ext, false)));
            out.extend(chord.iter().rev().map(|&(vk, ext)| key(vk, ext, true)));
        }
    }
    out
}

fn text_steps(text: &str, out: &mut Vec<Step>) {
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' | '\n' => {
                if c == '\r' && chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.extend([key(0x0d, false, false), key(0x0d, false, true)]);
            }
            '\t' => out.extend([key(0x09, false, false), key(0x09, false, true)]),
            c if c < ' ' || c == '\u{7f}' => {}
            c => {
                // Surrogate halves go out one after the other; each becomes a WM_CHAR and
                // programs join them.
                let mut units = [0u16; 2];
                for &unit in c.encode_utf16(&mut units).iter() {
                    out.extend([
                        Step::Unit { unit, up: false },
                        Step::Unit { unit, up: true },
                    ]);
                }
            }
        }
    }
}
