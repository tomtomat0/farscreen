//! Hotkeys as passive grabs of the X server, and as text for the GlobalShortcuts portal.

use std::cell::{Cell, RefCell};

use x11rb::{
    connection::Connection,
    errors::ReplyError,
    protocol::{
        ErrorKind, Event,
        xproto::{ConnectionExt, GrabMode, KeyPressEvent, Keycode, Keysym, ModMask, Window},
    },
    rust_connection::RustConnection,
};

use super::{ALT, CONTROL, F1, Hotkey, NUMPAD0, SHIFT, SUPER};
use crate::error::ShellError;

const NUM_LOCK: Keysym = 0xff7f;
const ALT_L: Keysym = 0xffe9;
const SUPER_L: Keysym = 0xffeb;
/// Modifiers that a hotkey names. Mouse buttons, locks and the keyboard group are none.
const NAMED: u16 = 0xff;

/// The hotkeys that the X server has given to us.
#[derive(Default)]
pub(crate) struct Grabs {
    wanted: RefCell<Vec<(u16, Hotkey)>>,
    /// The keys that they were when they were asked for.
    asked: RefCell<Vec<Held>>,
    held: RefCell<Vec<Held>>,
    /// Key and time of the last release, see `pressed`.
    released: Cell<(Keycode, u32)>,
}

type Plan = Vec<(u16, Result<Held, ShellError>)>;

#[derive(Clone, Copy, PartialEq)]
struct Held {
    id: u16,
    code: Keycode,
    modifiers: u16,
    /// Bits to leave out when an event is compared: Caps Lock and Num Lock.
    locks: u16,
}

impl Held {
    /// A grab is for one exact state, so each state of the locks needs one of its own.
    fn states(&self) -> impl Iterator<Item = ModMask> {
        let (caps, num) = (
            u16::from(ModMask::LOCK),
            self.locks & !u16::from(ModMask::LOCK),
        );
        let modifiers = self.modifiers;
        let mut states = vec![0, caps, num, caps | num];
        states.sort_unstable();
        states.dedup();
        states
            .into_iter()
            .map(move |s| ModMask::from(modifiers | s))
    }
}

impl Grabs {
    /// Returns the ones that were refused.
    pub fn replace(
        &self,
        x: &RustConnection,
        root: Window,
        hotkeys: Vec<(u16, Hotkey)>,
    ) -> Vec<(u16, ShellError)> {
        let plan = Self::plan(x, &hotkeys);
        self.wanted.replace(hotkeys);
        self.carry_out(x, root, plan)
    }

    /// The keyboard layout changed, and with it perhaps the place of the keys. The X server also says
    /// so when somebody types on another keyboard than before; the hotkeys then stay as they are, as
    /// a press would be lost while they are given back and asked for again.
    pub fn layout_changed(&self, x: &RustConnection, root: Window) -> Vec<(u16, ShellError)> {
        let plan = Self::plan(x, &self.wanted.borrow());
        let keys: Vec<_> = plan.iter().filter_map(|(_, p)| p.as_ref().ok()).collect();
        if keys.iter().copied().eq(self.asked.borrow().iter()) {
            return Vec::new();
        }
        self.carry_out(x, root, plan)
    }

    /// Which keys the hotkeys are at the moment.
    fn plan(x: &RustConnection, hotkeys: &[(u16, Hotkey)]) -> Plan {
        if hotkeys.is_empty() {
            return Vec::new();
        }
        let keyboard = Keyboard::read(x);
        let place = |id: u16, hotkey: &Hotkey| {
            let keyboard = keyboard
                .as_ref()
                .map_err(|e| ShellError::system("the keyboard could not be read", e))?;
            let missing = "this keyboard does not have the key";
            let without = || format!("pick a shortcut without {}", named(hotkey.key).1);
            let code = keyboard
                .code(hotkey.key)
                .ok_or_else(|| ShellError::system(missing, without()))?;
            Ok(Held {
                id,
                code,
                modifiers: keyboard.modifiers(hotkey.modifiers),
                locks: u16::from(ModMask::LOCK) | keyboard.num_lock,
            })
        };
        hotkeys.iter().map(|(id, k)| (*id, place(*id, k))).collect()
    }

    fn carry_out(&self, x: &RustConnection, root: Window, plan: Plan) -> Vec<(u16, ShellError)> {
        for held in self.held.take() {
            for state in held.states() {
                let _ = x.ungrab_key(held.code, root, state);
            }
        }
        self.asked.borrow_mut().clear();
        let mut refused = Vec::new();
        for (id, place) in plan {
            let taken = place.and_then(|held| {
                self.asked.borrow_mut().push(held);
                grab(x, root, &held).map(|()| held)
            });
            match taken {
                Ok(held) => self.held.borrow_mut().push(held),
                Err(error) => refused.push((id, error)),
            }
        }
        let _ = x.flush();
        refused
    }

    /// The app's id when the event is the press of a hotkey. A held key repeats itself as release
    /// and press at the same moment, and must not open and close the panel over and over.
    pub fn pressed(&self, event: &Event) -> Option<u16> {
        match event {
            Event::KeyRelease(e) => {
                self.released.set((e.detail, e.time));
                None
            }
            Event::KeyPress(e) if self.released.get() != (e.detail, e.time) => self.find(e),
            _ => None,
        }
    }

    fn find(&self, e: &KeyPressEvent) -> Option<u16> {
        let state = u16::from(e.state) & NAMED;
        let held = self.held.borrow();
        held.iter()
            .find(|h| h.code == e.detail && h.modifiers == state & !h.locks)
            .map(|h| h.id)
    }
}

fn grab(x: &RustConnection, root: Window, held: &Held) -> Result<(), ShellError> {
    let mode = GrabMode::ASYNC;
    // All sent before the first answer is waited for.
    let asked: Vec<_> = held
        .states()
        .map(|state| x.grab_key(false, root, state, held.code, mode, mode))
        .collect();
    let failed = asked.into_iter().filter_map(|asked| {
        asked
            .map_err(ReplyError::from)
            .and_then(|c| c.check())
            .err()
    });
    // `last` waits for all of them.
    let Some(error) = failed.last() else {
        return Ok(());
    };
    for state in held.states() {
        let _ = x.ungrab_key(held.code, root, state);
    }
    Err(match error {
        ReplyError::X11Error(e) if e.error_kind == ErrorKind::Access => ShellError::system(
            "another program or the desktop already uses it",
            "pick a different shortcut in Settings",
        ),
        other => ShellError::system("the X server refused it", other),
    })
}

/// Which keys the layout has where, and which bits the modifiers are.
struct Keyboard {
    first: Keycode,
    per_code: usize,
    symbols: Vec<Keysym>,
    alt: u16,
    meta: u16,
    num_lock: u16,
}

impl Keyboard {
    fn read(x: &RustConnection) -> Result<Self, ReplyError> {
        let setup = x.setup();
        let (first, last) = (setup.min_keycode, setup.max_keycode);
        let symbols = x.get_keyboard_mapping(first, last - first + 1)?;
        let modifiers = x.get_modifier_mapping()?.reply()?;
        let symbols = symbols.reply()?;
        let mut this = Self {
            first,
            per_code: symbols.keysyms_per_keycode.into(),
            symbols: symbols.keysyms,
            alt: 0,
            meta: 0,
            num_lock: 0,
        };
        // Eight rows (Shift, Lock, Control, Mod1 to Mod5) of keys that have this modifier.
        let row = usize::from(modifiers.keycodes_per_modifier());
        let bit = |wanted: Keysym| {
            let codes: Vec<_> = this.codes(wanted).collect();
            let rows = modifiers.keycodes.chunks(row.max(1)).enumerate();
            let mut rows = rows.filter(|(_, r)| r.iter().any(|c| *c != 0 && codes.contains(c)));
            rows.next().map(|(i, _)| 1 << i)
        };
        let (alt, meta, num) = (bit(ALT_L), bit(SUPER_L), bit(NUM_LOCK));
        this.alt = alt.unwrap_or(ModMask::M1.into());
        this.meta = meta.unwrap_or(ModMask::M4.into());
        this.num_lock = num.unwrap_or(0);
        Ok(this)
    }

    fn codes(&self, symbol: Keysym) -> impl Iterator<Item = Keycode> {
        let keys = self.symbols.chunks(self.per_code.max(1)).enumerate();
        keys.filter(move |(_, s)| s.contains(&symbol))
            .map(|(i, _)| self.first + i as Keycode)
    }

    /// The key with this symbol; a key that has it without Shift comes first.
    fn code(&self, key: u32) -> Option<Keycode> {
        let wanted = symbols(key);
        let keys = || self.symbols.chunks(self.per_code.max(1)).enumerate();
        let plain = keys().find(|(_, s)| s.first().is_some_and(|s| wanted.contains(s)));
        let found = plain.or_else(|| keys().find(|(_, s)| s.iter().any(|s| wanted.contains(s))));
        found
            .map(|(i, _)| self.first + i as Keycode)
            .or_else(|| latin_place(key))
    }

    fn modifiers(&self, modifiers: u32) -> u16 {
        let has = |bit, mask| if modifiers & bit != 0 { mask } else { 0 };
        has(SHIFT, ModMask::SHIFT.into())
            | has(CONTROL, ModMask::CONTROL.into())
            | has(ALT, self.alt)
            | has(SUPER, self.meta)
    }
}

/// Where a letter is on an American keyboard, for layouts without Latin letters.
fn latin_place(key: u32) -> Option<Keycode> {
    const ROWS: [(&[u8], Keycode); 3] = [(b"QWERTYUIOP", 24), (b"ASDFGHJKL", 38), (b"ZXCVBNM", 52)];
    ROWS.iter().find_map(|(row, first)| {
        let at = row.iter().position(|c| u32::from(*c) == key)?;
        Some(first + at as Keycode)
    })
}

/// The X symbols of a key; one that depends on Num Lock has two.
fn symbols(key: u32) -> Vec<Keysym> {
    named(key).0
}

/// The key by its number (see hotkey.rs): X symbols, and the xkb name that portals use.
fn named(key: u32) -> (Vec<Keysym>, String) {
    let one = |symbol, name: &str| (vec![symbol], name.to_owned());
    match key {
        0x30..=0x39 => {
            let digit = char::from(key as u8);
            (vec![key], digit.to_string())
        }
        0x41..=0x5a => {
            let small = key + 0x20;
            (vec![small, key], char::from(small as u8).to_string())
        }
        F1..=0x87 => (vec![0xffbe + key - F1], format!("F{}", key - F1 + 1)),
        NUMPAD0..=0x69 => {
            // Without Num Lock: insert, end, down, next, left, begin, right, home, up, prior.
            const OTHER: [Keysym; 10] = [
                0xff9e, 0xff9c, 0xff99, 0xff9b, 0xff96, 0xff9d, 0xff98, 0xff95, 0xff97, 0xff9a,
            ];
            let digit = key - NUMPAD0;
            (
                vec![0xffb0 + digit, OTHER[digit as usize]],
                format!("KP_{digit}"),
            )
        }
        0xbb => one(0x2b, "plus"),
        0x20 => one(0x20, "space"),
        0x09 => one(0xff09, "Tab"),
        0x08 => one(0xff08, "BackSpace"),
        0x2e => one(0xffff, "Delete"),
        0x2d => one(0xff63, "Insert"),
        0x0d => one(0xff0d, "Return"),
        0x26 => one(0xff52, "Up"),
        0x28 => one(0xff54, "Down"),
        0x25 => one(0xff51, "Left"),
        0x27 => one(0xff53, "Right"),
        0x24 => one(0xff50, "Home"),
        0x23 => one(0xff57, "End"),
        0x21 => one(0xff55, "Prior"),
        0x22 => one(0xff56, "Next"),
        0x1b => one(0xff1b, "Escape"),
        0xaf => one(0x1008_ff13, "XF86AudioRaiseVolume"),
        0xae => one(0x1008_ff11, "XF86AudioLowerVolume"),
        0xad => one(0x1008_ff12, "XF86AudioMute"),
        0xb0 => one(0x1008_ff17, "XF86AudioNext"),
        0xb1 => one(0x1008_ff16, "XF86AudioPrev"),
        0xb2 => one(0x1008_ff15, "XF86AudioStop"),
        0xb3 => one(0x1008_ff14, "XF86AudioPlay"),
        0x2c => one(0xff61, "Print"),
        0x6e => (vec![0xffae, 0xffac, 0xff9f], "KP_Decimal".into()),
        0x6b => one(0xffab, "KP_Add"),
        0x6d => one(0xffad, "KP_Subtract"),
        0x6a => one(0xffaa, "KP_Multiply"),
        0x6f => one(0xffaf, "KP_Divide"),
        _ => (Vec::new(), String::new()),
    }
}

/// As the XDG shortcuts specification writes it, for example `CTRL+SHIFT+f`.
pub(crate) fn portal_trigger(hotkey: &Hotkey) -> String {
    let names = [
        (CONTROL, "CTRL+"),
        (ALT, "ALT+"),
        (SHIFT, "SHIFT+"),
        (SUPER, "LOGO+"),
    ];
    let mut text: String = names
        .iter()
        .filter(|(bit, _)| hotkey.modifiers & bit != 0)
        .map(|(_, name)| *name)
        .collect();
    text.push_str(&named(hotkey.key).1);
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_key_of_the_settings_has_a_symbol_and_a_name() {
        let named_keys = "Plus Space Tab Backspace Delete Insert Return Up Down Left Right Home End \
            PageUp PageDown Escape VolumeUp VolumeDown VolumeMute MediaNextTrack \
            MediaPreviousTrack MediaStop MediaPlayPause PrintScreen numdec numadd numsub nummult \
            numdiv num0 num9 F1 F24 0 9 A Z";
        let mut seen = std::collections::HashSet::new();
        for name in named_keys.split_whitespace() {
            let key: Hotkey = format!("Ctrl+{name}").parse().unwrap();
            let (symbols, text) = named(key.key);
            assert!(!symbols.is_empty() && !text.is_empty(), "{name}");
            assert!(symbols.iter().all(|s| seen.insert(*s)), "{name}");
        }
    }

    #[test]
    fn triggers_read_like_the_specification() {
        for (text, trigger) in [
            ("CommandOrControl+Shift+F", "CTRL+SHIFT+f"),
            ("Super+Alt+PageUp", "ALT+LOGO+Prior"),
            ("F11", "F11"),
            ("Ctrl+num7", "CTRL+KP_7"),
        ] {
            let key: Hotkey = text.parse().unwrap();
            assert_eq!(portal_trigger(&key), trigger);
        }
    }

    #[test]
    fn a_layout_decides_where_a_key_is() {
        // Two symbols per key from code 10: French digits need Shift; then a Cyrillic letter.
        let keyboard = Keyboard {
            first: 10,
            per_code: 2,
            symbols: vec![0x26, 0x31, 0x61, 0x41, 0x6c1, 0x6e1],
            alt: 8,
            meta: 64,
            num_lock: 16,
        };
        assert_eq!(keyboard.code(u32::from(b'1')), Some(10));
        assert_eq!(keyboard.code(u32::from(b'A')), Some(11));
        assert_eq!(keyboard.code(u32::from(b'F')), Some(41)); // its place on every keyboard
        assert_eq!(keyboard.code(0x2e), None);
        assert_eq!(
            keyboard.modifiers(CONTROL | ALT | SHIFT | SUPER),
            4 | 8 | 1 | 64
        );
    }

    #[test]
    fn a_held_key_counts_once() {
        let grabs = Grabs::default();
        grabs.held.borrow_mut().push(Held {
            id: 7,
            code: 41,
            modifiers: 5,
            locks: 2 | 16,
        });
        let key = |time, state: u16| KeyPressEvent {
            response_type: 2,
            detail: 41,
            sequence: 0,
            time,
            root: 0,
            event: 0,
            child: 0,
            root_x: 0,
            root_y: 0,
            event_x: 0,
            event_y: 0,
            state: state.into(),
            same_screen: true,
        };
        let (press, release) = (
            |time, state| grabs.pressed(&Event::KeyPress(key(time, state))),
            |time| grabs.pressed(&Event::KeyRelease(key(time, 5))),
        );
        assert_eq!(press(100, 5 | 2 | 16), Some(7));
        assert_eq!(release(130), None);
        assert_eq!(press(130, 5), None); // repeated
        assert_eq!(release(160), None);
        assert_eq!(press(300, 5), Some(7));
        assert_eq!(press(400, 5 | 8), None); // Alt held as well
    }
}
