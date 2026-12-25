//! What tells a Linux program to end or to stop, and what it does without a desktop. The copies with
//! the real shell run on an X server of the test's own.

use super::support::linux::{Compositor, Desktop, Login, is_private, signal, wait_until};
use super::support::{EXE, FOCUS, Farscreen, QUIT_LIMIT, START_LIMIT, log, not_first_run};
use farscreen_core::testing::TempFolder;
use serde_json::{Value, json};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Longer than the shell waits for a tray before it opens the panel without one.
const NO_TRAY: Duration = Duration::from_secs(8);

/// No display, no bus and no sound server, as on a computer without a desktop. Whoever runs the tests
/// may ignore signals, which a program inherits; these copies get them.
fn bare(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: only system calls between fork and exec.
    unsafe {
        command.pre_exec(|| {
            for kind in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
                libc::signal(kind, libc::SIG_DFL);
            }
            Ok(())
        })
    };
    for name in ["DISPLAY", "WAYLAND_DISPLAY", "XDG_SESSION_TYPE"] {
        command.env_remove(name);
    }
    for name in ["DBUS_SESSION_BUS_ADDRESS", "DBUS_SYSTEM_BUS_ADDRESS"] {
        command.env(name, "unix:path=/nonexistent");
    }
    command
        .env("XDG_RUNTIME_DIR", "/nonexistent")
        .env("PULSE_SERVER", "unix:/nonexistent");
}

/// A copy with the real shell that has started its services. Another program may have the port, and
/// then the copy takes the next one, which is right.
fn with_shell(desktop: &Desktop, data: &Path, port: u16, extra: &[&str]) -> Farscreen {
    not_first_run(data);
    let mut app = Farscreen::start_with(data, port, extra, |c| desktop.environment(c));
    app.report("ready", START_LIMIT);
    app.until("listening", START_LIMIT, listens);
    app
}

fn listens(state: &Value) -> bool {
    state["server"]["port"].as_u64() > Some(0)
}

fn ended_in_order(app: &mut Farscreen, data: &Path) {
    app.report("ended", QUIT_LIMIT);
    assert_eq!(app.exit(QUIT_LIMIT), Some(0));
    let log = log(data);
    assert!(log.contains("shut down"), "{log}");
    assert!(!data.join("starts").exists(), "the start is not counted");
}

#[test]
fn a_signal_ends_a_copy_without_a_desktop_in_order() {
    for kind in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        let data = TempFolder::new();
        let mut app = Farscreen::start_with(data.path(), 4890, &["--headless"], bare);
        app.report("ready", START_LIMIT);
        app.until("listening", START_LIMIT, listens);
        let result = app.run(json!({ "type": "settings.reset" }));
        assert_eq!(result, json!({ "ok": true }));
        signal(&app.child, kind);
        ended_in_order(&mut app, data.path());
    }
}

/// `nohup` ignores SIGHUP for the programs it starts.
#[test]
fn a_signal_that_was_ignored_at_the_start_stays_ignored() {
    use std::os::unix::process::CommandExt;
    let data = TempFolder::new();
    let mut app = Farscreen::start_with(data.path(), 4891, &["--headless"], |command| {
        bare(command);
        // SAFETY: only a system call between fork and exec.
        unsafe {
            command.pre_exec(|| {
                libc::signal(libc::SIGHUP, libc::SIG_IGN);
                Ok(())
            })
        };
    });
    app.report("ready", START_LIMIT);
    signal(&app.child, libc::SIGHUP);
    assert_eq!(app.exit(Duration::from_millis(1500)), None);
    signal(&app.child, libc::SIGTERM);
    ended_in_order(&mut app, data.path());
}

#[test]
fn without_a_display_the_program_says_so_and_ends() {
    let data = TempFolder::new();
    let started = Instant::now();
    let mut command = Command::new(EXE);
    command.args(["--port", "4892", "--instance"]);
    command.arg(format!("farscreen-test-{}-bare", std::process::id()));
    command.arg("--data-dir").arg(data.path());
    bare(&mut command);
    let output = command.stdin(Stdio::null()).output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(said.contains("Farscreen could not start"), "{said}");
    assert!(said.contains("there is no display"), "{said}");
    assert!(
        started.elapsed() < START_LIMIT,
        "after {:?}",
        started.elapsed()
    );
    assert!(log(data.path()).contains("shut down"));
}

/// Before anything else, so a copy that runs hears nothing of it either.
#[test]
fn the_version_is_told_without_a_display() {
    let home = TempFolder::new();
    let mut command = Command::new(EXE);
    command.arg("--version").current_dir(home.path());
    bare(&mut command);
    for name in ["HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME"] {
        command.env(name, home.path());
    }
    let output = command.stdin(Stdio::null()).output().unwrap();
    let said = String::from_utf8_lossy(&output.stdout);
    assert_eq!(said, format!("Farscreen {}\n", env!("CARGO_PKG_VERSION")));
    assert_eq!((output.status.code(), &*output.stderr), (Some(0), &b""[..]));
    let made = std::fs::read_dir(home.path()).unwrap().count();
    assert_eq!(made, 0, "nothing was written");
}

/// Only a held lock means that another copy runs.
#[test]
fn a_data_folder_that_cannot_be_used_is_named() {
    let folder = TempFolder::new();
    let file = folder.path().join("a file");
    std::fs::write(&file, "").unwrap();
    let mut command = Command::new(EXE);
    command.args(["--headless", "--port", "4893", "--data-dir"]);
    command.arg(file.join("data"));
    bare(&mut command);
    let output = command.stdin(Stdio::null()).output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(said.contains("cannot use its folder"), "{said}");
    assert!(
        said.contains("a file/data") && !said.contains("copy"),
        "{said}"
    );
}

/// Also what was there before the lock: the count of starts.
#[test]
fn nobody_else_can_read_the_data() {
    let folder = TempFolder::new();
    let data = folder.path().join("new").join("data");
    let mut app = Farscreen::start_with(&data, 4894, &["--headless"], bare);
    app.report("ready", START_LIMIT);
    assert!(data.join("starts").exists() && data.join("logs").exists());
    assert!(is_private(&data) && is_private(&folder.path().join("new")));
    app.quit();
}

#[test]
fn sleep_waking_up_and_the_end_of_the_session_come_from_logind() {
    let Some(desktop) = Desktop::start() else {
        return;
    };
    let Some(login) = Login::start(&desktop) else {
        return;
    };
    let data = TempFolder::new();
    let mut app = with_shell(&desktop, data.path(), 4895, &["--hidden"]);
    let took = login.goes_down("PrepareForSleep");
    assert!(took < Duration::from_millis(1900), "{took:?}");
    let refused = app.run(json!({ "type": "settings.reset" }));
    assert_eq!(refused["error"], "The computer is going to sleep.");
    login.tell("PrepareForSleep", false);
    let end = Instant::now() + Duration::from_secs(5);
    while app.run(json!({ "type": "settings.reset" }))["ok"] != true {
        assert!(Instant::now() < end, "nothing works after waking up");
    }

    let took = login.goes_down("PrepareForShutdown");
    assert!(took < Duration::from_millis(2900), "{took:?}");
    ended_in_order(&mut app, data.path());
    let log = log(data.path());
    assert!(log.contains("ready for sleep"), "{log}");
    assert!(log.contains("ready for the end of the session"), "{log}");
    assert!(!desktop.listens(&app.instance));
}

/// What a second start of `app` says and returns. No display, so nothing waits for a click.
fn start_again(desktop: &Desktop, app: &Farscreen, data: &Path) -> (Option<i32>, String) {
    let mut again = Command::new(EXE);
    again.args(["--show-panel", "--instance", &app.instance]);
    again.arg("--data-dir").arg(data);
    desktop.environment(&mut again);
    again.env_remove("DISPLAY").stdin(Stdio::null());
    let output = again.output().unwrap();
    let said = String::from_utf8_lossy(&output.stderr).into_owned();
    (output.status.code(), said)
}

/// The next copy takes over from one that takes a while to end, and does not leave the user without.
#[test]
fn a_copy_started_while_the_old_one_ends_takes_over() {
    let Some(desktop) = Desktop::start() else {
        return;
    };
    let data = TempFolder::new();
    let mut app = with_shell(&desktop, data.path(), 4901, &["--hidden"]);
    app.send(json!({ "control": "block", "ms": 2000 }));
    std::thread::sleep(Duration::from_millis(300));
    signal(&app.child, libc::SIGTERM);
    std::thread::sleep(Duration::from_millis(100));
    let mut next = Farscreen::start_with(data.path(), 4901, &["--hidden"], |c| {
        desktop.environment(c);
    });
    assert_eq!(app.exit(QUIT_LIMIT), Some(0));
    next.report("ready", START_LIMIT);
    assert!(desktop.listens(&next.instance));
    next.quit();
}

#[test]
fn a_copy_that_hangs_is_named() {
    let Some(desktop) = Desktop::start() else {
        return;
    };
    let data = TempFolder::new();
    let mut app = with_shell(&desktop, data.path(), 4902, &["--hidden"]);
    signal(&app.child, libc::SIGSTOP);
    let (code, said) = start_again(&desktop, &app, data.path());
    signal(&app.child, libc::SIGCONT);
    assert_eq!(code, Some(1));
    assert!(said.contains("does not answer"), "{said}");
    app.quit();
}

/// The way most desktops and systemd end a program. A second signal, which follows at the end of a
/// session, does not cut the shutdown off.
#[test]
fn a_signal_ends_the_program_in_order() {
    let Some(desktop) = Desktop::start() else {
        return;
    };
    let data = TempFolder::new();
    let mut app = with_shell(&desktop, data.path(), 4896, &["--hidden"]);
    assert!(desktop.listens(&app.instance));
    signal(&app.child, libc::SIGTERM);
    let shutting_down = || log(data.path()).contains("ready for the end of the session");
    wait_until("the end of the session", shutting_down);
    if matches!(app.child.try_wait(), Ok(None)) {
        signal(&app.child, libc::SIGTERM);
    }
    ended_in_order(&mut app, data.path());
    assert!(!desktop.listens(&app.instance), "the instance is free");
}

#[test]
fn the_end_of_the_display_ends_the_program_in_order() {
    let Some(mut desktop) = Desktop::start() else {
        return;
    };
    let data = TempFolder::new();
    let mut app = with_shell(&desktop, data.path(), 4897, &["--hidden"]);
    desktop.end_display();
    ended_in_order(&mut app, data.path());
}

/// GTK has a connection of its own and ends the process when that ends. At a crash of the compositor either
/// one may end first.
#[test]
fn the_end_of_the_compositor_ends_the_program_in_order() {
    // Which one of the connections ends, or all of them.
    for first in [Some(1), Some(0), None] {
        let Some(mut compositor) = Compositor::start() else {
            return;
        };
        let data = TempFolder::new();
        not_first_run(data.path());
        // The panel starts GTK.
        let mut app = Farscreen::start_with(data.path(), 4905, &["--show-panel"], |c| {
            compositor.environment(c);
        });
        app.report("ready", START_LIMIT);
        app.until("listening", START_LIMIT, listens);
        let pid = app.child.id();
        wait_until("GTK", || compositor.connections(pid).len() > 1);
        // The window opens.
        app.watch(Duration::from_secs(1));
        match first {
            Some(first) => {
                let connection = &compositor.connections(pid)[first];
                connection.shutdown(std::net::Shutdown::Both).unwrap();
            }
            None => compositor.end(),
        }
        ended_in_order(&mut app, data.path());
        let log = log(data.path());
        assert!(log.contains("the display is gone"), "{log}");
    }
}

/// To bring a window to the front, GDK asks the compositor for a token and waits for it, also once the
/// connection has ended. The main loop does not turn again then, and no signal reaches it. Older ones, as
/// on Ubuntu 22.04, ask for no token and never wait: there the end has only to be in order.
#[test]
fn a_window_that_waits_for_the_compositor_does_not_hold_up_the_end() {
    for crashes in [true, false] {
        let Some(mut compositor) = Compositor::start() else {
            return;
        };
        let data = TempFolder::new();
        not_first_run(data.path());
        let mut app = Farscreen::start_with(data.path(), 4906, &["--show-panel", FOCUS], |c| {
            compositor.environment(c);
        });
        app.report("ready", START_LIMIT);
        app.until("listening", START_LIMIT, listens);
        let pid = app.child.id();
        wait_until("GTK", || compositor.connections(pid).len() > 1);
        app.watch(Duration::from_secs(1));
        let waits = gdk_asks_for_tokens(pid);
        compositor.stop();
        let mut again = Command::new(EXE);
        again.args(["--show-panel", "--instance", &app.instance]);
        again.arg("--data-dir").arg(data.path());
        compositor.environment(&mut again);
        // The panel may have opened only now, and then nobody answers this one.
        let mut again = again.spawn().unwrap();
        app.watch(Duration::from_millis(500));
        let _ = again.kill();
        let _ = again.wait();
        if crashes {
            compositor.end();
        } else {
            signal(&app.child, libc::SIGTERM);
        }
        ended_in_order(&mut app, data.path());
        let log = log(data.path());
        assert!(!waits || log.contains("the windows do not answer"), "{log}");
    }
}

/// Whether the GDK that the program has loaded knows the protocol for the tokens.
fn gdk_asks_for_tokens(pid: u32) -> bool {
    let maps = std::fs::read_to_string(format!("/proc/{pid}/maps")).unwrap();
    let gdk = maps
        .lines()
        .find_map(|line| {
            line.contains("/libgdk-3.so")
                .then(|| &line[line.find('/').unwrap()..])
        })
        .expect("GDK is loaded");
    let protocol = b"xdg_activation_v1";
    let library = std::fs::read(gdk).unwrap();
    library.windows(protocol.len()).any(|part| part == protocol)
}

/// The same on X11, where nearly every call waits for the server.
#[test]
fn a_signal_ends_the_program_while_the_x_server_does_not_answer() {
    let Some(desktop) = Desktop::start() else {
        return;
    };
    let data = TempFolder::new();
    let mut app = with_shell(&desktop, data.path(), 4907, &["--show-panel"]);
    wait_until("the panel", || desktop.panel(app.child.id()).is_some());
    desktop.stop_display();
    app.send(json!({ "control": "showPanel" }));
    app.watch(Duration::from_millis(500));
    signal(&app.child, libc::SIGTERM);
    ended_in_order(&mut app, data.path());
}

/// A panic on the core thread ends the program, tray included, instead of leaving an icon whose
/// menu does nothing; the start counts as one that did not last (7.2).
#[test]
fn a_broken_core_thread_ends_the_program() {
    let Some(desktop) = Desktop::start() else {
        return;
    };
    let data = TempFolder::new();
    let mut app = with_shell(&desktop, data.path(), 4898, &["--hidden"]);
    app.send(json!({ "control": "crash" }));
    let code = app.exit(QUIT_LIMIT);
    assert!(matches!(code, Some(c) if c > 0), "exit code {code:?}");
    assert!(!desktop.listens(&app.instance), "the shell has ended");
    let starts = std::fs::read_to_string(data.path().join("starts")).unwrap_or_default();
    assert_eq!(starts.trim(), "1");
}

/// Without a tray icon nothing would tell that Farscreen runs, so a start by hand opens the panel.
/// The one at sign-in opens nothing, until somebody starts Farscreen again.
#[test]
fn the_panel_opens_without_a_tray_but_not_at_sign_in() {
    let Some(desktop) = Desktop::start() else {
        return;
    };
    let shown = |app: &Farscreen| desktop.shows_window(app.child.id());
    let data = TempFolder::new();
    let mut by_hand = with_shell(&desktop, data.path(), 4899, &[]);
    wait_until("the panel", || shown(&by_hand));
    by_hand.quit();

    let data = TempFolder::new();
    let mut at_sign_in = with_shell(&desktop, data.path(), 4899, &["--hidden"]);
    at_sign_in.watch(NO_TRAY);
    assert!(!shown(&at_sign_in), "a window at sign-in");
    let mut again = Command::new(EXE);
    again.args(["--show-panel", "--instance", &at_sign_in.instance]);
    again.arg("--data-dir").arg(data.path());
    desktop.environment(&mut again);
    // What the launcher of an entry with StartupNotify gives it.
    again.env("DESKTOP_STARTUP_ID", "farscreen-test_TIME1");
    let starts = desktop.starts();
    assert_eq!(again.status().unwrap().code(), Some(0));
    wait_until("the panel", || shown(&at_sign_in));
    let mut said = String::new();
    wait_until("the end of the start", || {
        said.push_str(&starts.text());
        said.contains("remove:") && said.contains("farscreen-test_TIME1")
    });
    at_sign_in.quit();
}

/// Escape closes the panel each time. WebKitGTK swallowed the first key after the panel had been
/// closed by one that the page left to it.
#[test]
fn escape_closes_the_panel_again_and_again() {
    let Some(desktop) = Desktop::start() else {
        return;
    };
    let data = TempFolder::new();
    let mut app = with_shell(&desktop, data.path(), 4900, &["--show-panel"]);
    let pid = app.child.id();
    for time in 0..3 {
        if time > 0 {
            let mut again = Command::new(EXE);
            again.args(["--show-panel", "--instance", &app.instance]);
            again.arg("--data-dir").arg(data.path());
            desktop.environment(&mut again);
            assert_eq!(again.status().unwrap().code(), Some(0));
        }
        wait_until("the panel", || desktop.panel(pid).is_some());
        // The page is there once it has painted.
        app.watch(Duration::from_secs(if time == 0 { 5 } else { 1 }));
        desktop.press_escape(pid, desktop.panel(pid).unwrap());
        let end = Instant::now() + Duration::from_secs(2);
        while desktop.panel(pid).is_some() {
            assert!(Instant::now() < end, "still open at time {time}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    app.quit();
}

/// A package puts a new file in the place of the running one. The copy that runs says so, and hands
/// over to the new one when the user asks for it.
#[test]
fn a_new_program_file_is_noticed_and_started() {
    let Some(desktop) = Desktop::start() else {
        return;
    };
    let folder = TempFolder::new();
    let exe = folder.path().join("farscreen");
    std::fs::copy(EXE, &exe).unwrap();
    let data = TempFolder::new();
    not_first_run(data.path());
    let mut app = Farscreen::start_file(&exe, data.path(), 4903, &["--hidden"], |c| {
        desktop.environment(c);
    });
    let old = app.report("ready", START_LIMIT)["pid"].clone();
    app.until("listening", START_LIMIT, listens);
    app.send(json!({ "control": "showPanel" }));
    app.watch(Duration::from_secs(1));
    assert!(app.state["update"].get("restart").is_none());

    // As dpkg and rpm do it.
    let next = folder.path().join("farscreen.new");
    std::fs::copy(EXE, &next).unwrap();
    std::fs::rename(&next, &exe).unwrap();
    app.until("noticed", Duration::from_secs(10), |s| {
        s["update"]["restart"] == true
    });
    app.send(json!({ "type": "app.installUpdate" }));
    // The new copy writes to the same pipe.
    let new = app.report("ready", START_LIMIT)["pid"].clone();
    assert_ne!(old, new);
    assert_eq!(app.exit(QUIT_LIMIT), Some(0));
    let new = u32::try_from(new.as_u64().unwrap()).unwrap();
    wait_until("the panel of the new copy", || desktop.panel(new).is_some());
    app.send(json!({ "control": "quit" }));
    wait_until("the end of the new copy", || {
        !desktop.listens(&app.instance)
    });
}

/// WebKitGTK is loaded with the first window, so a missing one shows only then.
#[test]
fn without_the_web_engine_a_message_says_what_to_install() {
    let Some(desktop) = Desktop::start() else {
        return;
    };
    let folder = TempFolder::new();
    std::fs::write(folder.path().join("libwebkit2gtk-4.1.so.0"), "").unwrap();
    let data = TempFolder::new();
    not_first_run(data.path());
    let mut app = Farscreen::start_with(data.path(), 4904, &["--hidden"], |c| {
        desktop.environment(c);
        c.env("LD_LIBRARY_PATH", folder.path());
    });
    app.report("ready", START_LIMIT);
    app.until("listening", START_LIMIT, listens);
    app.send(json!({ "control": "showPanel" }));
    let pid = app.child.id();
    wait_until("the message", || desktop.shows_window(pid));
    assert!(desktop.panel(pid).is_none());
    app.quit();
}
