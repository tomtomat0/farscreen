//! Which keys a page in WebKitGTK hears of, for the field that takes a shortcut. On an X server of our
//! own (Xvfb), with real key presses; where one of them is not installed, nothing is tested. Alone in its
//! program, as GTK stays with the thread that started it.

#![cfg(target_os = "linux")]

use common::{Running, x_server};
use farscreen_shell::EmbeddedAssets;
use std::time::Duration;
use x11rb::protocol::{
    xproto::{ConnectionExt as _, InputFocus, KEY_PRESS_EVENT, KEY_RELEASE_EVENT, MapState},
    xtest::ConnectionExt as _,
};

mod common;

const PAGE: &str = r#"
const say = (type, more) => window.farscreen.command({ type, ...more })
document.addEventListener('keydown', e => {
  const held = ['ctrl', 'alt', 'shift', 'meta'].filter(name => e[name + 'Key'])
  say('key', { keys: [...held, e.code].join(' ') })
})
await window.farscreen.getState()
await say('ready')
"#;

const SHIFT: u8 = 50;
const ALT: u8 = 64;
const F: u8 = 41;
const F9: u8 = 75;
const SUPER: u8 = 133;

#[test]
fn a_page_is_told_that_super_is_held() {
    if !x_server() {
        return;
    }
    let html =
        r#"<!doctype html><title>Test</title><body><script type="module" src="app.js"></script>"#;
    let files = vec![
        ("ui/index.html", html.as_bytes()),
        ("ui/app.js", PAGE.as_bytes()),
    ];
    let running = Running::start("keys", |options| {
        options.assets = Box::new(EmbeddedAssets(files.leak()));
        options.pinned = true;
    });
    running.shell.open_settings(None);
    let first = running.next();
    if first.contains("WebKitGTK") {
        eprintln!("not tested: {first}");
        running.shell.quit();
        return running.ended();
    }
    assert_eq!(first, r#"Settings {"type":"ready"}"#);
    std::thread::sleep(Duration::from_millis(300));

    let (x, screen) = x11rb::connect(None).unwrap();
    let root = x11rb::connection::Connection::setup(&x).roots[screen].root;
    // There is no window manager that would do it.
    for window in x.query_tree(root).unwrap().reply().unwrap().children {
        let shown = x.get_window_attributes(window).unwrap().reply().unwrap();
        if shown.map_state == MapState::VIEWABLE {
            let asked = x.set_input_focus(InputFocus::PARENT, window, 0u32);
            asked.unwrap().check().unwrap();
        }
    }
    std::thread::sleep(Duration::from_millis(300));
    let press = |codes: &[u8]| {
        let key = |kind, code| {
            let asked = x.xtest_fake_input(kind, code, 0, root, 640, 450, 0);
            asked.unwrap().check().unwrap();
        };
        codes.iter().for_each(|code| key(KEY_PRESS_EVENT, *code));
        codes.iter().for_each(|code| key(KEY_RELEASE_EVENT, *code));
    };
    for (codes, keys) in [
        (&[SHIFT, SUPER, F9][..], "shift meta F9"),
        (&[SUPER, ALT, F], "alt meta KeyF"),
        (&[SHIFT, F9], "shift F9"),
        (&[F9], "F9"),
    ] {
        press(codes);
        running.wait_for(&format!(r#"Settings {{"keys":"{keys}","type":"key"}}"#));
    }
    running.shell.quit();
    running.ended();
}
