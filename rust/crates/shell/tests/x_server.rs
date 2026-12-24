//! Hotkeys on an X server of our own (Xvfb), with real key presses. Where Xvfb is not installed, nothing
//! is tested.

#![cfg(target_os = "linux")]

use common::{Running, x_server};
use farscreen_shell::Hotkey;
use x11rb::{
    connection::Connection,
    protocol::{
        xkb::{self, ConnectionExt as _},
        xproto::{ConnectionExt, GrabMode, KEY_PRESS_EVENT, KEY_RELEASE_EVENT, ModMask},
        xtest::ConnectionExt as _,
    },
    rust_connection::RustConnection,
};

mod common;

/// Another program, and the person at the keyboard.
struct Other {
    x: RustConnection,
    root: u32,
}

const CONTROL: u8 = 37;
const SHIFT: u8 = 50;
const ALT: u8 = 64;
const CAPS_LOCK: u8 = 66;
const NUM_LOCK: u8 = 77;
const K: u8 = 45;
const F10: u8 = 76;

impl Other {
    fn new() -> Self {
        let (x, screen) = x11rb::connect(None).unwrap();
        let root = x.setup().roots[screen].root;
        Self { x, root }
    }

    fn key(&self, kind: u8, code: u8) {
        self.x
            .xtest_fake_input(kind, code, 0, self.root, 0, 0, 0)
            .unwrap()
            .check()
            .unwrap();
    }

    fn press(&self, codes: &[u8]) {
        // A press within the millisecond of the last release is how the X server repeats a held key.
        std::thread::sleep(std::time::Duration::from_millis(5));
        codes.iter().for_each(|c| self.key(KEY_PRESS_EVENT, *c));
        let back = codes.iter().rev();
        back.for_each(|c| self.key(KEY_RELEASE_EVENT, *c));
    }

    fn grab(&self, code: u8) -> bool {
        let asynchronous = GrabMode::ASYNC;
        let any = ModMask::from(0u16);
        let asked = self
            .x
            .grab_key(false, self.root, any, code, asynchronous, asynchronous);
        asked.unwrap().check().is_ok()
    }

    fn give_back(&self, code: u8) {
        let asked = self.x.ungrab_key(code, self.root, ModMask::from(0u16));
        asked.unwrap().check().unwrap();
    }

    /// Another keyboard layout has something else on this key.
    fn remap(&self, code: u8, keysym: u32) {
        self.remap_all(code, &[keysym]);
    }

    /// Two symbols for each of its layouts.
    fn remap_all(&self, code: u8, keysyms: &[u32]) {
        let each = keysyms.len() as u8;
        let asked = self.x.change_keyboard_mapping(1, code, each, keysyms);
        asked.unwrap().check().unwrap();
    }

    fn switch_layout(&self, to: xkb::Group) {
        self.x.xkb_use_extension(1, 0).unwrap().reply().unwrap();
        let (keyboard, none) = (xkb::ID::USE_CORE_KBD.into(), ModMask::default());
        let asked = self
            .x
            .xkb_latch_lock_state(keyboard, none, none, true, to, none, false, 0);
        asked.unwrap().check().unwrap();
    }
}

#[test]
fn hotkeys_are_replaced_refused_and_told() {
    if !x_server() {
        return;
    }
    let other = Other::new();
    let running = Running::start("hotkeys", |_| {});
    let key = |text: &str| text.parse::<Hotkey>().unwrap();
    let (a, b) = (key("Ctrl+Alt+Shift+K"), key("F10"));
    let all = [CONTROL, ALT, SHIFT, K];

    running.shell.set_hotkeys(vec![(7, a), (8, b)]);
    assert!(running.settle().is_empty());
    other.press(&all);
    other.press(&[F10]);
    assert_eq!([running.next(), running.next()], ["Hotkey(7)", "Hotkey(8)"]);
    // Other keys held as well make another shortcut.
    other.press(&[CONTROL, F10]);
    other.press(&[CONTROL, K]);
    // The locks do not matter.
    for lock in [NUM_LOCK, CAPS_LOCK] {
        other.press(&[lock]);
        other.press(&all);
        assert_eq!(running.next(), "Hotkey(7)");
    }
    other.press(&[NUM_LOCK]);
    other.press(&[CAPS_LOCK]);
    assert!(running.settle().is_empty());

    // Swapped, then one removed and free for others.
    assert!(!other.grab(F10));
    running.shell.set_hotkeys(vec![(7, b), (8, a)]);
    assert!(running.settle().is_empty());
    other.press(&[F10]);
    assert_eq!(running.next(), "Hotkey(7)");
    running.shell.set_hotkeys(vec![(8, a)]);
    assert!(running.settle().is_empty());
    assert!(other.grab(F10));

    // The other program has it now, and what is free is not lost with it.
    running.shell.set_hotkeys(vec![(1, b), (2, a)]);
    assert_eq!(running.settle(), ["refused 1"]);
    other.press(&all);
    assert_eq!(running.next(), "Hotkey(2)");

    // That it works after all is told once, also when only the other one was chosen.
    other.give_back(F10);
    running.shell.set_hotkeys(vec![(1, b), (2, a)]);
    assert_eq!(running.settle(), ["1 works with F10"]);
    running.shell.set_hotkeys(vec![(1, b), (2, a)]);
    assert!(running.settle().is_empty());
    let (f10, f24) = (0xffc7, 0xffd5);
    other.remap(F10, f24);
    assert_eq!(running.settle(), ["refused 1"]);
    other.remap(F10, f10);
    assert_eq!(running.settle(), ["1 works with F10"]);
    other.press(&[F10]);
    assert_eq!(running.next(), "Hotkey(1)");

    // Y and Z of an American and a German keyboard, between which the user switches. The other shortcut
    // was refused before, which is no news then.
    let (y, z, both) = (29, 52, [0x79, 0x59, 0x7a, 0x5a]);
    other.remap_all(y, &both);
    other.remap_all(z, &[0x7a, 0x5a, 0x79, 0x59]);
    let y_or_z = (1, key("Ctrl+Alt+Z"));
    running.shell.set_hotkeys(vec![y_or_z]);
    running.settle();
    assert!(other.grab(F10));
    running.shell.set_hotkeys(vec![y_or_z, (2, b)]);
    assert_eq!(running.settle(), ["refused 2"]);
    let press = |code| {
        other.press(&[CONTROL, ALT, code]);
        running.settle()
    };
    assert_eq!((press(z), press(y)), (vec!["Hotkey(1)".into()], vec![]));
    other.switch_layout(xkb::Group::M2);
    assert!(running.settle().is_empty());
    assert_eq!((press(z), press(y)), (vec![], vec!["Hotkey(1)".into()]));
    other.switch_layout(xkb::Group::M1);
    assert!(running.settle().is_empty());
    assert_eq!((press(z), press(y)), (vec!["Hotkey(1)".into()], vec![]));
    // A choice of the user is answered again, and that it works after all is still told.
    running.shell.set_hotkeys(vec![y_or_z, (2, b)]);
    assert_eq!(running.settle(), ["refused 2"]);
    other.give_back(F10);
    other.switch_layout(xkb::Group::M2);
    assert_eq!(running.settle(), ["2 works with F10"]);
    other.switch_layout(xkb::Group::M1);
    assert!(running.settle().is_empty());

    // Of two with the same keys only one can work.
    running.shell.set_hotkeys(vec![(1, a), (2, a)]);
    assert_eq!(running.settle(), ["refused 2"]);
    other.press(&all);
    assert_eq!(running.next(), "Hotkey(1)");
    running.shell.set_hotkeys(vec![(1, b), (2, a)]);
    let keys = "CommandOrControl+Alt+Shift+K";
    assert_eq!(running.settle(), [format!("2 works with {keys}")]);
    running.shell.quit();
    running.ended();
    assert!(other.grab(K));
}
