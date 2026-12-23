//! A second start and a real page in WebKitGTK, on an X server of our own (Xvfb): what it may do, and how it ends. Where one
//! of them is not installed, nothing is tested. Alone in its program, as GTK stays with the thread that
//! started it.

#![cfg(target_os = "linux")]

use std::{net::TcpListener, thread, time::Duration};

use common::{Running, x_server};
use farscreen_shell::{EmbeddedAssets, Instance, WindowKind, acquire_instance};

mod common;

/// Tells what works, in commands that only a test understands.
const PAGE: &str = r#"
const say = (type, more) => window.farscreen.command({ type, ...more })
const { windowKind, getState, onState, onSignal } = window.farscreen
onSignal(signal => say('signal', { signal }))
const state = await getState()
document.body.textContent = state.computerName
await say('state', { name: state.computerName, windowKind })
const tried = await Promise.allSettled([fetch('/index.html'), fetch('http://127.0.0.1:PORT/fetch')])
const frame = document.createElement('iframe')
frame.src = 'http://127.0.0.1:PORT/frame'
document.body.append(frame)
const opened = window.open('http://127.0.0.1:PORT/window')
location.href = 'http://127.0.0.1:PORT/page'
setTimeout(() => {
  location.href = 'farscreen://app/other.html'
  setTimeout(() => say('still here', {
    at: location.href, fetched: tried.filter(t => t.status === 'fulfilled').length, opened: !!opened,
    secure: isSecureContext, titled: document.documentElement.classList.contains('titled'),
  }), 300)
}, 300)
"#;

#[test]
fn a_page_talks_to_the_app_and_stays_where_it_is() {
    if !x_server() {
        return;
    }
    let outside = TcpListener::bind("127.0.0.1:0").unwrap();
    outside.set_nonblocking(true).unwrap();
    let port = outside.local_addr().unwrap().port().to_string();
    let script = PAGE.replace("PORT", &port).into_bytes();
    let html =
        r#"<!doctype html><title>Test</title><body><script type="module" src="app.js"></script>"#;
    let files = vec![
        ("ui/index.html", html.as_bytes()),
        ("ui/other.html", html.as_bytes()),
        ("ui/app.js", &*script.leak()),
    ];
    let name = format!("Farscreen-test-{}", std::process::id());
    let Ok(Instance::First(guard)) = acquire_instance(&name) else {
        panic!("not the first");
    };
    let same = name.clone();
    let running = Running::start("page", |options| {
        options.instance_name = same;
        options.assets = Box::new(EmbeddedAssets(files.leak()));
        options.linger = Duration::from_millis(200);
        options.pinned = true;
    });
    // A second start shows the panel of the first.
    let second = acquire_instance(&name);
    assert!(matches!(second, Ok(Instance::Second { asked: true })));
    let first = running.next();
    if first.contains("WebKitGTK") {
        eprintln!("not tested: {first}");
        running.shell.quit();
        return running.ended();
    }
    assert_eq!(first, "PanelVisible(true)");
    running.wait_for(r#"Panel {"name":"R&D <1>","type":"state","windowKind":"panel"}"#);
    running.wait_for("painted Panel");
    // Without a tray icon the panel is a window with a title bar, and the page knows it.
    running.wait_for(
        r#"Panel {"at":"farscreen://app/index.html?window=panel","fetched":0,"opened":false,"secure":true,"titled":true,"type":"still here"}"#,
    );
    assert!(outside.accept().is_err(), "the page reached a server");
    assert!(running.shell.window(WindowKind::Panel).is_some());

    // A panel that is hidden for long goes, with everything behind it.
    running.shell.hide_panel();
    assert_eq!(running.next(), "PanelVisible(false)");
    running.wait_for("gone");
    assert_eq!(running.shell.window(WindowKind::Panel), None);

    // A page that crashes is reported, and the next one is a fresh one.
    running.shell.open_settings(Some("network".into()));
    running.wait_for(r#"Settings {"name":"R&D <1>","type":"state","windowKind":"settings"}"#);
    running.shell.open_settings(Some("files".into()));
    running.wait_for(r#"Settings {"signal":{"section":"files","type":"section"},"type":"signal"}"#);
    kill_page();
    running.wait_for("problem a page process stopped (kind 0)");
    running.wait_for("gone");
    running.shell.open_settings(None);
    running.wait_for(r#"Settings {"name":"R&D <1>","type":"state","windowKind":"settings"}"#);
    running.shell.quit();
    running.ended();
    drop(guard);
    let next = acquire_instance(&name);
    assert!(matches!(next, Ok(Instance::First(_))));
}

/// Ends the web process of our page.
fn kill_page() {
    let mut killed = 0;
    for thread in std::fs::read_dir("/proc/self/task").unwrap().flatten() {
        let children = std::fs::read_to_string(thread.path().join("children")).unwrap_or_default();
        for id in children.split_whitespace() {
            let name = std::fs::read_to_string(format!("/proc/{id}/comm")).unwrap_or_default();
            if name.starts_with("WebKitWebProc") {
                // SAFETY: a child of this process.
                unsafe { libc::kill(id.parse().unwrap(), libc::SIGKILL) };
                killed += 1;
            }
        }
    }
    assert_eq!(killed, 1);
    thread::sleep(Duration::from_millis(50));
}
