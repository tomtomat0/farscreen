//! The panel on Wayland, in a compositor of our own (sway). Where that or WebKitGTK is not installed,
//! nothing is tested. Alone in its program, as GTK stays with the thread that started it.

#![cfg(target_os = "linux")]

use std::time::Duration;

use common::{Running, compositor};
use farscreen_shell::{EmbeddedAssets, Instance, acquire_instance};

mod common;

const PAGE: &[u8] = b"<!doctype html><title>Test</title><body>Hello";
const FILES: &[(&str, &[u8])] = &[("ui/index.html", PAGE)];

/// Without a token of the desktop, as from a terminal, GTK asks the compositor for one and waits.
#[test]
fn starting_again_brings_the_panel_up_every_time() {
    let Some(_compositor) = compositor() else {
        return;
    };
    let name = format!("Farscreen-test-{}", std::process::id());
    let Ok(Instance::First(_guard)) = acquire_instance(&name) else {
        panic!("not the first");
    };
    let same = name.clone();
    let running = Running::start("wayland", |options| {
        options.instance_name = same;
        options.assets = Box::new(EmbeddedAssets(FILES));
        options.linger = Duration::from_millis(200);
    });
    for n in 0..10 {
        let second = acquire_instance(&name);
        assert!(matches!(second, Ok(Instance::Second { asked: true })));
        if n == 0 {
            let first = running.next();
            if first.contains("WebKitGTK") {
                eprintln!("not tested: {first}");
                running.shell.quit();
                return running.ended();
            }
            assert_eq!(first, "PanelVisible(true)");
            running.wait_for("painted Panel");
        }
        // Answers only while the windows still work.
        let pinned = n % 2 == 0;
        running.shell.set_pinned(pinned, true);
        running.wait_for(&format!("Pinned {{ pinned: {pinned}, remember: true }}"));
    }
    // WebKitGTK does not let a thread end that still has a page. The app stays on its first thread.
    running.shell.hide_panel();
    running.wait_for("gone");
    running.shell.quit();
    running.ended();
}
