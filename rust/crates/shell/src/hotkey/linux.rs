//! Hotkeys as passive grabs of the X server, and as text for the GlobalShortcuts portal.

use std::cell::{Cell, RefCell};

use gtk::gdk;
use x11rb::{
    connection::Connection,
    errors::ReplyError,
    protocol::{
        ErrorKind, Event,
        xkb::{self, ConnectionExt as _},
        xproto::{
            ConnectionExt, GrabMode, KeyPressEvent, Keycode, Keysym, Mapping, ModMask, Window,
        },
    },
    rust_connection::RustConnection,
};

use super::{ALT, CONTROL, F1, Hotkey, NUMPAD0, SHIFT, SUPER, named_key, parse};
use crate::error::ShellError;

/// Why the second one does not work where both shortcuts have the same keys.
pub(crate) const SAME_KEYS: &str = "the other shortcut has the same keys";
const PICK_OTHERS: &str = "pick a different shortcut in Settings";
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
    /// The ids of those that were refused the last time.
    refused: RefCell<Vec<u16>>,
    /// The X server was asked to tell when the user switches between keyboard layouts.
    follows: Cell<bool>,
    /// Key and time of the last release, see `pressed`.
    released: Cell<(Keycode, u32)>,
}

type Plan = Vec<(u16, Result<Held, ShellError>)>;

/// What the user does not know yet about the hotkeys.
#[derive(Default)]
pub(crate) struct GrabNews {
    pub refused: Vec<(u16, ShellError)>,
    /// They were refused the last time and work now.
    pub works: Vec<(u16, Hotkey)>,
}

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
    pub fn replace(
        &self,
        x: &RustConnection,
        root: Window,
        hotkeys: Vec<(u16, Hotkey)>,
    ) -> GrabNews {
        if !hotkeys.is_empty() && !self.follows.replace(true) && follow_layout(x).is_err() {
            tracing::info!("the X server does not tell about keyboard layouts");
        }
        let plan = Self::plan(x, &hotkeys);
        self.wanted.replace(hotkeys);
        self.carry_out(x, root, plan)
    }

    /// The keyboard layout changed, and with it perhaps the place of the keys. The X server also says
    /// so when somebody types on another keyboard than before; the hotkeys then stay as they are, as
    /// a press would be lost while they are given back and asked for again.
    pub fn layout_changed(&self, x: &RustConnection, root: Window) -> GrabNews {
        let plan = Self::plan(x, &self.wanted.borrow());
        let keys: Vec<_> = plan.iter().filter_map(|(_, p)| p.as_ref().ok()).collect();
        if keys.iter().copied().eq(self.asked.borrow().iter()) {
            return GrabNews::default();
        }
        // Whoever switches between two layouts would hear of the same refusal each time.
        let known = self.refused.borrow().clone();
        let mut news = self.carry_out(x, root, plan);
        news.refused.retain(|(id, _)| !known.contains(id));
        news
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

    fn carry_out(&self, x: &RustConnection, root: Window, plan: Plan) -> GrabNews {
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
                // The X server gives the same keys twice to one program, and only one would work.
                let is_same = |h: &Held| (h.code, h.modifiers) == (held.code, held.modifiers);
                if self.held.borrow().iter().any(is_same) {
                    return Err(ShellError::system(SAME_KEYS, PICK_OTHERS));
                }
                grab(x, root, &held).map(|()| held)
            });
            match taken {
                Ok(held) => self.held.borrow_mut().push(held),
                Err(error) => refused.push((id, error)),
            }
        }
        let _ = x.flush();
        let before = (self.refused).replace(refused.iter().map(|(id, _)| *id).collect());
        let mut works = self.wanted.borrow().clone();
        works.retain(|(id, _)| before.contains(id) && !self.refused.borrow().contains(id));
        GrabNews { refused, works }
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
            PICK_OTHERS,
        ),
        other => ShellError::system("the X server refused it", other),
    })
}

/// Asks for the news of `is_layout_news`. After that the X server may leave out those of its core.
fn follow_layout(x: &RustConnection) -> Result<(), ReplyError> {
    x.xkb_use_extension(1, 0)?.reply()?;
    let group = xkb::StatePart::GROUP_STATE;
    let details = xkb::SelectEventsAux::new().state_notify(xkb::SelectEventsAuxStateNotify {
        affect_state: group,
        state_details: group,
    });
    let whole = xkb::EventType::NEW_KEYBOARD_NOTIFY | xkb::EventType::MAP_NOTIFY;
    let symbols = xkb::MapPart::KEY_SYMS | xkb::MapPart::MODIFIER_MAP;
    let none = xkb::EventType::default();
    let keyboard = xkb::ID::USE_CORE_KBD.into();
    x.xkb_select_events(keyboard, none, whole, symbols, symbols, &details)?
        .check()
}

/// The user has another keyboard layout, or switches between those that there are.
pub(crate) fn is_layout_news(event: &Event) -> bool {
    match event {
        Event::MappingNotify(e) => e.request != Mapping::POINTER,
        Event::XkbNewKeyboardNotify(_) | Event::XkbMapNotify(_) | Event::XkbStateNotify(_) => true,
        _ => false,
    }
}

/// Which keys the layout has where, and which bits the modifiers are.
struct Keyboard {
    first: Keycode,
    per_code: usize,
    symbols: Vec<Keysym>,
    /// Those of each key in the layout that the user has switched to.
    active: Vec<Vec<Keysym>>,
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
            active: active_symbols(x).unwrap_or_default(),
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

    /// The key with this symbol; one of the layout that the user has now comes first, then a key that has
    /// it without Shift.
    fn code(&self, key: u32) -> Option<Keycode> {
        let wanted = symbols(key);
        let find = |keys: Vec<&[Keysym]>| {
            let is_plain = |s: &&[Keysym]| s.first().is_some_and(|s| wanted.contains(s));
            let has_it = |s: &&[Keysym]| s.iter().any(|s| wanted.contains(s));
            let plain = keys.iter().position(is_plain);
            plain.or_else(|| keys.iter().position(has_it))
        };
        let active = self.active.iter().map(Vec::as_slice).collect();
        let found =
            find(active).or_else(|| find(self.symbols.chunks(self.per_code.max(1)).collect()));
        found
            .map(|i| self.first + i as Keycode)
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

/// The symbols of each key in the layout that the user has switched to. Of the core, only those of the
/// first two are at a known place.
fn active_symbols(x: &RustConnection) -> Result<Vec<Vec<Keysym>>, ReplyError> {
    let keyboard = xkb::ID::USE_CORE_KBD.into();
    let (none, symbols) = (xkb::MapPart::default(), xkb::MapPart::KEY_SYMS);
    let (first, last) = (x.setup().min_keycode, x.setup().max_keycode);
    let count = last - first + 1;
    let state = x.xkb_get_state(keyboard)?;
    let map = x.xkb_get_map(
        keyboard,
        none,
        symbols,
        0,
        0,
        first,
        count,
        0,
        0,
        0,
        0,
        xkb::VMod::default(),
        0,
        0,
        0,
        0,
        0,
        0,
    )?;
    let group = usize::from(u8::from(state.reply()?.group));
    let keys = map.reply()?.map.syms_rtrn.unwrap_or_default();
    let symbols = |key: xkb::KeySymMap| {
        // A key that is the same in all layouts has only one.
        let groups = usize::from(key.group_info & 0xf).max(1);
        let mut layouts = key.syms.chunks(usize::from(key.width).max(1));
        layouts.nth(group % groups).unwrap_or_default().to_vec()
    };
    Ok(keys.into_iter().map(symbols).collect())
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

/// The names of the settings for the keys that are no letter, digit or function key.
const NAMES: &str = "Plus Space Tab Backspace Delete Insert Enter Up Down Left Right Home End PageUp \
    PageDown Escape VolumeUp VolumeDown VolumeMute MediaNextTrack MediaPreviousTrack MediaStop \
    MediaPlayPause PrintScreen numdec numadd numsub nummult numdiv num0 num1 num2 num3 num4 num5 num6 \
    num7 num8 num9";

/// As the settings write it, for example `CommandOrControl+Shift+F`.
pub(crate) fn accelerator(hotkey: &Hotkey) -> String {
    let names = [
        (CONTROL, "CommandOrControl+"),
        (ALT, "Alt+"),
        (SHIFT, "Shift+"),
        (SUPER, "Super+"),
    ];
    let held = names.iter().filter(|(bit, _)| hotkey.modifiers & bit != 0);
    let mut text: String = held.map(|(_, name)| *name).collect();
    match hotkey.key {
        F1..=0x87 => text.push_str(&format!("F{}", hotkey.key - F1 + 1)),
        key @ (0x30..=0x39 | 0x41..=0x5a) => text.push(char::from(key as u8)),
        key => {
            let is_it = |name: &&str| named_key(&name.to_ascii_lowercase()) == Some(key);
            text.push_str(NAMES.split_whitespace().find(is_it).unwrap_or_default());
        }
    }
    text
}

/// The keys in the text that a desktop shows for a shortcut: `Press <Control><Alt>g` in GNOME, also in
/// other languages, and `Ctrl+Alt+G` in Plasma. `None` for what cannot be read, such as Plasma's names
/// of keys in other languages, and keys that the settings do not take.
pub(crate) fn read_trigger(text: &str) -> Option<Hotkey> {
    let text = match text.find('<') {
        Some(at) => {
            let gtk = text[at..].split_whitespace().next()?;
            // Some languages put quotation marks around it.
            let gtk = gtk.trim_end_matches(|c: char| !c.is_ascii());
            gtk.replace("<Primary>", "<Control>")
                .replace('<', "")
                .replace('>', "+")
        }
        // The first of several, each a chord.
        None => text
            .split(", ")
            .next()?
            .split_whitespace()
            .last()?
            .to_owned(),
    };
    let (held, key) = match text.strip_suffix("++") {
        Some(held) => (format!("{held}+"), "Plus"),
        None => match text.rsplit_once('+') {
            Some((held, key)) => (format!("{held}+"), key),
            None => (String::new(), text.as_str()),
        },
    };
    // Qt's names, and those of GTK that xkb writes in another way.
    let known = [
        ("PgUp", "PageUp"),
        ("PgDown", "PageDown"),
        ("Page_Up", "PageUp"),
        ("Page_Down", "PageDown"),
        ("Ins", "Insert"),
        ("Del", "Delete"),
        ("Print", "PrintScreen"),
    ];
    let name = known
        .iter()
        .find(|(shown, _)| *shown == key)
        .map(|(_, name)| *name);
    let by_xkb = || {
        let is_it = |name: &&str| {
            let number = named_key(&name.to_ascii_lowercase());
            // GTK leaves the prefix out.
            let bare = |name: &str| name.trim_start_matches("XF86").to_owned();
            number.is_some_and(|number| bare(&named(number).1) == bare(key))
        };
        NAMES.split_whitespace().find(is_it)
    };
    let name = name.or_else(by_xkb).unwrap_or(key);
    parse(&format!("{held}{name}"))
}

/// The keys as the number that Qt has for them, or `None` for some that the settings do not take.
pub(crate) fn read_qt(number: u32) -> Option<Hotkey> {
    const KEYPAD: u32 = 0x2000_0000;
    let modifiers = [
        (0x0200_0000, SHIFT),
        (0x0400_0000, CONTROL),
        (0x0800_0000, ALT),
        (0x1000_0000, SUPER),
    ];
    let held = modifiers.iter().filter(|(bit, _)| number & bit != 0);
    let modifiers = held.fold(0, |all, (_, modifier)| all | modifier);
    let key = number & 0x01ff_ffff;
    let name = match (key, number & KEYPAD != 0) {
        (0x30..=0x39, true) => {
            return Some(Hotkey {
                modifiers,
                key: NUMPAD0 + key - 0x30,
            });
        }
        (0x2a, true) => "nummult",
        (0x2b, true) => "numadd",
        (0x2d, true) => "numsub",
        (0x2e, true) => "numdec",
        (0x2f, true) => "numdiv",
        (0x30..=0x39 | 0x41..=0x5a, _) => return Some(Hotkey { modifiers, key }),
        (0x0100_0030..=0x0100_0047, _) => {
            let key = F1 + key - 0x0100_0030;
            return Some(Hotkey { modifiers, key });
        }
        (0x20, _) => "space",
        (0x2b, _) => "plus",
        (0x0100_0000, _) => "escape",
        (0x0100_0001 | 0x0100_0002, _) => "tab",
        (0x0100_0003, _) => "backspace",
        (0x0100_0004 | 0x0100_0005, _) => "enter",
        (0x0100_0006, _) => "insert",
        (0x0100_0007, _) => "delete",
        (0x0100_0009, _) => "printscreen",
        (0x0100_0010, _) => "home",
        (0x0100_0011, _) => "end",
        (0x0100_0012, _) => "left",
        (0x0100_0013, _) => "up",
        (0x0100_0014, _) => "right",
        (0x0100_0015, _) => "down",
        (0x0100_0016, _) => "pageup",
        (0x0100_0017, _) => "pagedown",
        (0x0100_0070, _) => "volumedown",
        (0x0100_0071, _) => "volumemute",
        (0x0100_0072, _) => "volumeup",
        (0x0100_0080 | 0x0100_0086, _) => "mediaplaypause",
        (0x0100_0081, _) => "mediastop",
        (0x0100_0082, _) => "mediaprevioustrack",
        (0x0100_0083, _) => "medianexttrack",
        _ => return None,
    };
    let key = named_key(name)?;
    Some(Hotkey { modifiers, key })
}

/// Shift with a key that is another character then, which depends on the keyboard layout. Letters are none.
pub(crate) fn is_shifted_character(hotkey: &Hotkey) -> bool {
    hotkey.modifiers & SHIFT != 0 && matches!(hotkey.key, 0x30..=0x39 | 0xbb)
}

/// A letter or digit that no layout of the user has without Shift: French keyboards have `&` in place of the
/// 1, and Russian ones no Latin letters. Only for the thread of GTK, which knows the keyboard on Wayland, too.
/// False before the first window, as nobody has chosen a shortcut then.
pub(crate) fn needs_shift(hotkey: &Hotkey) -> bool {
    let keymap = || gdk::Keymap::for_display(&gdk::Display::default()?);
    matches!(hotkey.key, 0x30..=0x39 | 0x41..=0x5a)
        && gtk::is_initialized_main_thread()
        && keymap().is_some_and(|keymap| {
            let places = keymap.entries_for_keyval(symbols(hotkey.key)[0]);
            places.iter().all(|place| place.level() != 0)
        })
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
    fn the_settings_can_take_every_key_that_a_desktop_shows() {
        let keys = NAMES.split_whitespace().chain(["A", "7", "F1", "F24"]);
        for text in keys.map(|name| format!("CommandOrControl+Alt+{name}")) {
            let key: Hotkey = text.parse().unwrap();
            assert_eq!(accelerator(&key), text);
            let gnome = format!("<Control><Alt>{}", named(key.key).1);
            assert_eq!(read_trigger(&gnome), Some(key), "{gnome}");
            // GNOME writes the names of GTK, which are others here and there.
            let gtk = gtk::gdk::keys::Key::from(symbols(key.key)[0]).name();
            let gnome = format!("Press <Control><Alt>{}", gtk.unwrap());
            assert_eq!(read_trigger(&gnome), Some(key), "{gnome}");
        }
        for (shown, keys) in [
            ("Press <Control><Alt>g", Some("CommandOrControl+Alt+G")),
            ("<Shift><Super>Prior drücken", Some("Shift+Super+PageUp")),
            (
                "Press <Control><Alt>Page_Up",
                Some("CommandOrControl+Alt+PageUp"),
            ),
            (
                "Натиснете „<Control><Alt>g“",
                Some("CommandOrControl+Alt+G"),
            ),
            ("Press AudioPlay", Some("MediaPlayPause")),
            ("Press F9", Some("F9")),
            ("Ctrl+Shift+F", Some("CommandOrControl+Shift+F")),
            ("Meta+PgDown, Ctrl+K", Some("Super+PageDown")),
            ("Ctrl++", Some("CommandOrControl+Plus")),
            ("Strg+Umschalt+F", None),
            ("Press <Control>eacute", None),
            ("", None),
        ] {
            let read = read_trigger(shown);
            assert_eq!(read.map(|k| accelerator(&k)).as_deref(), keys, "{shown}");
        }
    }

    #[test]
    fn the_numbers_of_qt_are_read() {
        for (number, keys) in [
            (0x0c00_004f, "CommandOrControl+Alt+O"),
            (0x1200_0035, "Shift+Super+5"),
            (0x0100_0038, "F9"),
            (0x0400_002b, "CommandOrControl+Plus"),
            (0x2400_002b, "CommandOrControl+numadd"),
            (0x2800_0037, "Alt+num7"),
            (0x0500_0017, "CommandOrControl+PageDown"),
            (0x0100_0083, "MediaNextTrack"),
        ] {
            let read = read_qt(number).map(|key| accelerator(&key));
            assert_eq!(read.as_deref(), Some(keys));
            assert_eq!(read_trigger(keys), read_qt(number), "{keys}");
        }
        assert_eq!(read_qt(0x0400_0040), None); // Ctrl+@
    }

    #[test]
    fn a_layout_decides_where_a_key_is() {
        // Two symbols per key from code 10: French digits need Shift; then a Cyrillic letter.
        let keyboard = Keyboard {
            first: 10,
            per_code: 2,
            symbols: vec![0x26, 0x31, 0x61, 0x41, 0x6c1, 0x6e1],
            active: Vec::new(),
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
