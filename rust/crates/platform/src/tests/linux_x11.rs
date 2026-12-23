//! Remote input through XTEST, seen by a window of our own on an X server of our own.

use super::*;
use crate::input::linux::chars::char_key;
use crate::input::linux::x11::X11Sink;
use crate::linux::awake::Inhibitors;
use std::sync::Arc;
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xkb::{self, ConnectionExt as _};
use x11rb::protocol::xproto::*;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

struct Screen {
    _server: Server,
    display: String,
    x11: RustConnection,
    root: u32,
}

const WIDTH: u16 = 1280;
const HEIGHT: u16 = 800;

impl Screen {
    fn start() -> Self {
        let mut command = std::process::Command::new("Xvfb");
        command.args(["-displayfd", "1", "-nolisten", "tcp", "-noreset"]);
        command.args(["-screen", "0", &format!("{WIDTH}x{HEIGHT}x24")]);
        let (server, number) = Server::start(command);
        let display = format!(":{number}");
        let (x11, screen) = x11rb::connect(Some(&display)).unwrap();
        let root = x11.setup().roots[screen].root;
        // A window over everything that has the keyboard.
        let window = x11.generate_id().unwrap();
        let events = EventMask::KEY_PRESS
            | EventMask::KEY_RELEASE
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::EXPOSURE;
        let values = CreateWindowAux::new()
            .event_mask(events)
            .override_redirect(1);
        x11.create_window(
            0,
            window,
            root,
            0,
            0,
            WIDTH,
            HEIGHT,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &values,
        )
        .unwrap();
        x11.map_window(window).unwrap();
        x11.sync().unwrap();
        while !matches!(x11.wait_for_event().unwrap(), Event::Expose(_)) {}
        x11.set_input_focus(InputFocus::PARENT, window, 0u32)
            .unwrap();
        x11.xkb_use_extension(1, 0).unwrap().reply().unwrap();
        x11.sync().unwrap();
        Self {
            _server: server,
            display,
            x11,
            root,
        }
    }

    fn layout(&self, arguments: &[&str]) {
        let status = std::process::Command::new("setxkbmap")
            .args(["-display", &self.display])
            .args(arguments)
            .status()
            .expect("these tests need setxkbmap");
        assert!(status.success());
    }

    fn input(&self) -> Rc<Input> {
        let sink = X11Sink::new(Some(self.display.clone()));
        let (deps, _store, _clock) = fake_deps();
        let timing = quick(10_000, 10_000, 100.0);
        Input::new(Arc::new(sink), timing, deps.notices.clone())
    }

    fn mapping(&self) -> (usize, Vec<u32>) {
        let map = self.x11.get_keyboard_mapping(8, 248).unwrap();
        let map = map.reply().unwrap();
        (usize::from(map.keysyms_per_keycode), map.keysyms)
    }

    /// What a program sees that looks each key up when it gets to its event, as they all do.
    fn seen(&self) -> Vec<Seen> {
        let mut out = Vec::new();
        while let Some(event) = self.x11.poll_for_event().unwrap() {
            match event {
                Event::KeyPress(e) => {
                    let state = u16::from(e.state);
                    let (columns, keys) = self.mapping();
                    let row = &keys[usize::from(e.detail - 8) * columns..][..columns];
                    let group = usize::from(state >> 13 & 3);
                    let start = if row.get(2 * group).is_none_or(|&k| k == 0) {
                        0
                    } else {
                        2 * group
                    };
                    let key = row[start + usize::from(state & 1)];
                    if key != 0 {
                        out.push(Seen::Key(key, state & 0xff));
                    }
                }
                Event::ButtonPress(e) => out.push(Seen::Press(e.detail, e.root_x, e.root_y)),
                Event::ButtonRelease(e) => out.push(Seen::Release(e.detail)),
                _ => {}
            }
        }
        out
    }

    fn pointer(&self) -> (i16, i16) {
        let at = self.x11.query_pointer(self.root).unwrap().reply().unwrap();
        (at.root_x, at.root_y)
    }

    /// Reads what arrives until `text` was typed.
    async fn typed(&self, text: &str) -> Vec<Seen> {
        let mut all = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            all.extend(self.seen());
            if characters(&all, text) == text {
                return all;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "{:?} is not {text:?}",
                characters(&all, text)
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Seen {
    /// Keysym and modifiers.
    Key(u32, u16),
    Press(u8, i16, i16),
    Release(u8),
}

/// The text that was typed. Each character of `wanted` counts by its keysym, anything else as `?`.
fn characters(seen: &[Seen], wanted: &str) -> String {
    let character = |s: &Seen| match *s {
        Seen::Key(0xff0d, _) => Some('\n'),
        // Shift and the like.
        Seen::Key(0xffe1..=0xffee, _) | Seen::Press(..) | Seen::Release(_) => None,
        Seen::Key(key, _) => Some(wanted.chars().find(|&c| char_key(c) == key).unwrap_or('?')),
    };
    seen.iter().filter_map(character).collect()
}

fn type_text(input: &Input, text: &str) {
    input.handle(&Command::InputText { text: text.into() });
}

#[tokio::test(flavor = "local")]
async fn the_pointer_moves_over_the_whole_screen_and_clicks_where_it_is() {
    let s = Screen::start();
    let input = s.input();
    let far = |dx: f64, dy: f64| Command::InputPointerMove { dx, dy };
    input.handle(&far(-9000.0, -9000.0));
    until("the corner", || s.pointer() == (0, 0)).await;
    // Slow enough for the smallest gain: 1.2 plus 0.06 a pixel.
    input.handle(&far(10.0, 0.0));
    until("18 pixels", || s.pointer() == (18, 0)).await;
    input.handle(&far(9000.0, 9000.0));
    until("the other corner", || {
        s.pointer() == (WIDTH.cast_signed() - 1, HEIGHT.cast_signed() - 1)
    })
    .await;
    input.handle(&far(-10.0, 0.0));
    input.handle(&Command::InputPointerButton {
        button: PointerButton::Right,
        action: PointerAction::Double,
    });
    let mut seen = Vec::new();
    until_some(|| {
        seen.extend(s.seen());
        seen.len() == 4
    })
    .await;
    let press = Seen::Press(3, WIDTH.cast_signed() - 19, HEIGHT.cast_signed() - 1);
    assert_eq!(seen, [press, Seen::Release(3), press, Seen::Release(3)]);

    // A notch is 40 pixels of the finger; less is kept for later.
    for (dx, dy) in [(0.0, 30.0), (0.0, 50.0), (-40.0, 0.0), (0.0, -40.0)] {
        input.handle(&Command::InputScroll { dx, dy });
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    let mut seen = Vec::new();
    until_some(|| {
        seen.extend(s.seen());
        seen.len() == 8
    })
    .await;
    let buttons: Vec<u8> = seen
        .iter()
        .filter_map(|s| match s {
            Seen::Press(b, ..) => Some(*b),
            _ => None,
        })
        .collect();
    assert_eq!(buttons, [5, 5, 6, 4]);
    input.close();
}

async fn until_some(mut check: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !check() {
        assert!(std::time::Instant::now() < deadline, "timed out");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test(flavor = "local")]
async fn text_is_typed_as_it_is_in_every_layout_and_the_keyboard_is_as_before_afterwards() {
    let s = Screen::start();
    // Capitals, a line break, characters no layout here has, and one beyond 16 bits.
    let text = "Hello, World! zyZY @{}\\\nÄß€ Жук ελ 日本 😀";
    for layout in [
        &["-layout", "us"][..],
        &["-layout", "de"],
        &["-layout", "fr"],
        &["-layout", "us,ru"],
    ] {
        s.layout(layout);
        s.x11.sync().unwrap();
        s.seen();
        let before = s.mapping();
        let input = s.input();
        type_text(&input, text);
        s.typed(text).await;
        // Again, now that the keys are borrowed already.
        type_text(&input, "Жä");
        s.typed("Жä").await;
        assert_ne!(s.mapping(), before, "{layout:?}: nothing was borrowed");
        input.stop();
        let restored = std::time::Instant::now();
        while s.mapping() != before {
            assert!(restored.elapsed() < Duration::from_secs(3), "{layout:?}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

#[tokio::test(flavor = "local")]
async fn text_comes_out_right_in_another_group_and_with_caps_lock() {
    let s = Screen::start();
    s.layout(&["-layout", "us,ru"]);
    let locks = |mods: ModMask, group: xkb::Group| {
        let none = ModMask::default();
        let core = u16::from(xkb::ID::USE_CORE_KBD);
        s.x11
            .xkb_latch_lock_state(core, ModMask::LOCK, mods, true, group, none, false, 0)
            .unwrap();
        s.x11.sync().unwrap();
    };
    let state = || {
        let mask = s.x11.query_pointer(s.root).unwrap().reply().unwrap().mask;
        u16::from(mask)
    };
    // The Russian group is on: Latin letters are not on its keys.
    locks(ModMask::LOCK, xkb::Group::M2);
    assert_eq!(state(), 0x2002);
    let input = s.input();
    type_text(&input, "aB, ЖяЭ");
    let seen = s.typed("aB, ЖяЭ").await;
    let caps = |s: &Seen| matches!(s, Seen::Key(_, state) if state & 2 != 0);
    assert!(
        !seen.iter().any(caps),
        "Caps Lock would turn letters around"
    );
    until("Caps Lock", || state() == 0x2002).await;
    input.close();
}

#[tokio::test(flavor = "local")]
async fn more_strange_characters_than_spare_keys_still_come_out_in_order() {
    let s = Screen::start();
    let text: String = (0x4e00..0x4e00 + 300).filter_map(char::from_u32).collect();
    let input = s.input();
    type_text(&input, &text);
    s.typed(&text).await;
    input.close();
}

#[tokio::test(flavor = "local")]
async fn chords_hold_their_modifiers_and_media_keys_exist() {
    let s = Screen::start();
    let input = s.input();
    input.handle(&Command::InputKey {
        key: RemoteKey::Tab,
        modifiers: Some(vec![KeyModifier::Alt, KeyModifier::Ctrl]),
    });
    input.handle(&key(RemoteKey::VolumeUp));
    input.handle(&key(RemoteKey::MediaPlayPause));
    input.handle(&key(RemoteKey::Escape));
    let mut seen = Vec::new();
    until_some(|| {
        seen.extend(s.seen());
        seen.contains(&Seen::Key(0xff1b, 0))
    })
    .await;
    let (control, alt) = (4, 8);
    assert_eq!(
        seen,
        [
            Seen::Key(0xffe3, 0),
            Seen::Key(0xffe9, control),
            Seen::Key(0xff09, control | alt),
            Seen::Key(0x1008_ff13, 0),
            Seen::Key(0x1008_ff14, 0),
            Seen::Key(0xff1b, 0),
        ]
    );
    input.close();
}

#[tokio::test(flavor = "local")]
async fn without_an_x_server_input_is_reported() {
    let sink = X11Sink::new(Some(":4999".into()));
    let (deps, _store, _clock) = fake_deps();
    let timing = quick(10_000, 10_000, 100.0);
    let input = Input::new(Arc::new(sink), timing, deps.notices.clone());
    input.handle(&key(RemoteKey::Enter));
    until("the notice", || deps.notices.list().len() == 1).await;
    assert!(!deps.notices.list()[0].text.contains("Windows"));
    input.close();
}

#[tokio::test(flavor = "local")]
async fn the_x_servers_screen_saver_waits_while_the_screen_must_stay_on() {
    use x11rb::protocol::screensaver::ConnectionExt as _;
    let s = Screen::start();
    let nowhere = || crate::linux::bus::Bus::At("unix:path=/nonexistent/bus".into());
    let power = Inhibitors {
        session: nowhere(),
        system: nowhere(),
        x11: Some(Some(s.display.clone())),
    };
    // One second until it starts.
    s.x11
        .set_screen_saver(1, 0, Blanking::NOT_PREFERRED, Exposures::ALLOWED)
        .unwrap();
    s.x11
        .screensaver_query_version(1, 1)
        .unwrap()
        .reply()
        .unwrap();
    let on = || {
        let info = s.x11.screensaver_query_info(s.root).unwrap().reply();
        info.unwrap().state == 1
    };
    let request = power.request(true).unwrap();
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert!(!on(), "it started although the screen must stay on");
    drop(request);
    until("the screen saver", on).await;
}
