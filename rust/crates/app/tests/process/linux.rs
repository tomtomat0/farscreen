//! What tells a Linux program to end or to stop, and what it does without a desktop. The copies with
//! the real shell run on an X server of the test's own.

use super::support::linux::{Desktop, Login, is_private, signal, wait_until};
use super::support::{EXE, Farscreen, QUIT_LIMIT, START_LIMIT, log, not_first_run};
use farscreen_core::testing::TempFolder;
use serde_json::json;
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

/// A copy with the real shell that has started its services.
fn with_shell(desktop: &Desktop, data: &Path, port: u16, extra: &[&str]) -> Farscreen {
    not_first_run(data);
    let mut app = Farscreen::start_with(data, port, extra, |c| desktop.environment(c));
    app.report("ready", START_LIMIT);
    app.until("listening", START_LIMIT, |s| s["server"]["port"] == port);
    app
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
        app.until("listening", START_LIMIT, |s| s["server"]["port"] == 4890);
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
    assert_eq!(again.status().unwrap().code(), Some(0));
    wait_until("the panel", || shown(&at_sign_in));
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
