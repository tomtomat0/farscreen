//! Farscreen.exe from the outside: start, a command and shutdown with `--headless --stdio`,
//! standby, the end of the session with a slow core, WM_CLOSE from another program and the count
//! of starts that did not last (ARCHITECTURE.md 2.6, 2.7, 7.2, 8).
//!
//! Every copy binds 127.0.0.1 on a port of its own in 4879-4889 and keeps its data in a temp
//! folder. Each is killed by its process handle if a test fails.

use farscreen_core::testing::TempFolder;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const EXE: &str = env!("CARGO_BIN_EXE_Farscreen");
/// A debug build reads ffmpeg, displays and devices; generous, as tests may run side by side.
const START_LIMIT: Duration = Duration::from_secs(20);
/// The watchdog ends the process after 12 s; an orderly end takes far less.
const QUIT_LIMIT: Duration = Duration::from_secs(5);

struct Farscreen {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: mpsc::Receiver<Value>,
    instance: String,
}

impl Farscreen {
    fn start(data: &Path, port: u16, extra: &[&str]) -> Self {
        let instance = format!("farscreen-test-{}-{port}", std::process::id());
        let mut command = Command::new(EXE);
        command
            .args(["--stdio", "--no-focus", "--port", &port.to_string()])
            .arg("--data-dir")
            .arg(data)
            .args(["--instance", &instance])
            .args(extra)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = command.spawn().expect("Farscreen.exe starts");
        let stdout = child.stdout.take().expect("stdout is piped");
        let (send, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                match serde_json::from_str(&line) {
                    Ok(value) => {
                        if send.send(value).is_err() {
                            break;
                        }
                    }
                    Err(error) => eprintln!("not JSON: {line} ({error})"),
                }
            }
        });
        let stdin = child.stdin.take();
        Self {
            child,
            stdin,
            lines,
            instance,
        }
    }

    fn send(&mut self, message: Value) {
        let stdin = self.stdin.as_mut().expect("stdin is open");
        writeln!(stdin, "{message}").expect("the program reads stdin");
        stdin.flush().expect("the program reads stdin");
    }

    /// The first report `{"farscreen": kind}` within `limit`, skipping states.
    fn report(&self, kind: &str, limit: Duration) -> Value {
        let end = Instant::now() + limit;
        loop {
            let left = end.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(left) {
                Ok(line) if line["farscreen"] == kind => return line,
                Ok(_) => {}
                Err(error) => panic!("no {kind} within {limit:?}: {error}"),
            }
        }
    }

    /// The answer to one command.
    fn run(&mut self, command: Value) -> Value {
        let kind = command["type"].clone();
        self.send(command);
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            let left = end.saturating_duration_since(Instant::now());
            let line = self.lines.recv_timeout(left).expect("an answer");
            if line["farscreen"] == "result" && line["type"] == kind {
                return line["result"].clone();
            }
        }
    }

    /// Waits for the process to end, at most `limit`.
    fn exit(&mut self, limit: Duration) -> Option<i32> {
        let end = Instant::now() + limit;
        while Instant::now() < end {
            if let Some(status) = self.child.try_wait().expect("the process can be asked") {
                return Some(status.code().unwrap_or(-1));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        None
    }

    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Farscreen {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            self.kill();
        }
    }
}

fn log(data: &Path) -> String {
    std::fs::read_to_string(data.join("logs").join("farscreen.log")).unwrap_or_default()
}

/// Seeds the settings file so a copy with the real shell leaves the desktop alone: no panel on
/// the first start, no global shortcut and no notifications.
fn not_first_run(data: &Path) {
    let file = json!({
        "version": 1,
        "settings": { "showNotifications": false, "panelShortcut": "", "stopShortcut": "" },
        "values": { "launchedBefore": true },
    });
    std::fs::write(data.join("farscreen.json"), file.to_string()).expect("the folder is writable");
}

#[test]
fn start_a_command_and_quit_within_limits() {
    let data = TempFolder::new();
    let started = Instant::now();
    let mut app = Farscreen::start(data.path(), 4881, &["--headless"]);
    let ready = app.report("ready", START_LIMIT);
    eprintln!("ready after {:?}", started.elapsed());
    assert_eq!(ready["unhandled"], json!([]), "every command has a handler");
    assert_eq!(ready["pid"], app.child.id());

    let result = app.run(json!({ "type": "settings.update", "patch": { "theme": "dark" } }));
    assert_eq!(result, json!({ "ok": true }));
    let refused = app.run(json!({ "type": "app.openExternal", "url": "https://evil.example/" }));
    assert_eq!(refused["error"], "Farscreen does not open this link.");
    let broken = app.run(json!({ "type": "no.such" }));
    assert_eq!(broken["ok"], false);

    let asked = Instant::now();
    app.send(json!({ "control": "quit" }));
    app.report("ended", QUIT_LIMIT);
    assert_eq!(app.exit(QUIT_LIMIT), Some(0));
    eprintln!("ended after {:?}", asked.elapsed());
    let saved = std::fs::read_to_string(data.path().join("farscreen.json")).unwrap();
    assert!(saved.contains(r#""theme": "dark""#), "{saved}");
    let log = log(data.path());
    assert!(log.contains("listening on port 4881"), "{log}");
    assert!(log.contains("shut down"), "{log}");
    // A start that ended in order is not counted (7.2).
    assert!(!data.path().join("starts").exists());
}

#[test]
fn the_end_of_stdin_quits() {
    let data = TempFolder::new();
    let mut app = Farscreen::start(data.path(), 4882, &["--headless"]);
    app.report("ready", START_LIMIT);
    drop(app.stdin.take());
    assert_eq!(app.exit(QUIT_LIMIT), Some(0));
}

/// Harnesses on .NET start stdin with a byte order mark; the first line still counts.
#[test]
fn a_byte_order_mark_before_the_first_line_is_ignored() {
    let data = TempFolder::new();
    let mut app = Farscreen::start(data.path(), 4879, &["--headless"]);
    app.report("ready", START_LIMIT);
    let stdin = app.stdin.as_mut().expect("stdin is open");
    stdin
        .write_all(b"\xef\xbb\xbf{\"control\":\"quit\"}\n")
        .expect("the program reads stdin");
    stdin.flush().expect("the program reads stdin");
    app.report("ended", QUIT_LIMIT);
    assert_eq!(app.exit(QUIT_LIMIT), Some(0));
}

#[test]
fn no_command_is_taken_after_suspend_until_resume() {
    let data = TempFolder::new();
    let mut app = Farscreen::start(data.path(), 4883, &["--headless"]);
    app.report("ready", START_LIMIT);
    app.send(json!({ "control": "suspend" }));
    let suspended = app.report("suspended", Duration::from_secs(5));
    assert!(suspended["ms"].as_u64().unwrap() < 1800, "{suspended}");
    let refused = app.run(json!({ "type": "settings.reset" }));
    assert_eq!(refused["error"], "The computer is going to sleep.");
    app.send(json!({ "control": "resume" }));
    let taken = app.run(json!({ "type": "settings.reset" }));
    assert_eq!(taken, json!({ "ok": true }));
    app.send(json!({ "control": "quit" }));
    assert_eq!(app.exit(QUIT_LIMIT), Some(0));
}

#[test]
fn the_end_of_the_session_does_not_wait_for_a_slow_core() {
    let data = TempFolder::new();
    let mut app = Farscreen::start(data.path(), 4884, &["--headless"]);
    app.report("ready", START_LIMIT);
    // The core thread is busy for 5 s; Windows gives 5 s in all, so the answer must come first.
    app.send(json!({ "control": "block", "ms": 5000 }));
    app.send(json!({ "control": "endSession" }));
    let ended = app.report("sessionEnded", Duration::from_secs(5));
    let ms = ended["ms"].as_u64().unwrap();
    assert!((2700..3300).contains(&ms), "{ended}");
    // Once the core is free again it ends the session and still quits in order.
    let refused = app.run(json!({ "type": "settings.reset" }));
    assert_eq!(refused["error"], "Farscreen is stopping.");
    app.send(json!({ "control": "quit" }));
    assert_eq!(app.exit(QUIT_LIMIT), Some(0));
}

/// The real shell, without a window that takes focus: another program closes us.
#[test]
fn wm_close_from_outside_runs_the_shutdown() {
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        FindWindowW, PBT_APMRESUMEAUTOMATIC, PBT_APMSUSPEND, PostMessageW, WM_CLOSE,
        WM_POWERBROADCAST,
    };
    use windows::core::HSTRING;

    let data = TempFolder::new();
    not_first_run(data.path());
    let mut app = Farscreen::start(data.path(), 4885, &[]);
    app.report("ready", START_LIMIT);
    let class = HSTRING::from(format!("{}.control", app.instance));
    let end = Instant::now() + START_LIMIT;
    let control = loop {
        // SAFETY: the class name outlives the call.
        match unsafe { FindWindowW(&class, None) } {
            Ok(hwnd) => break hwnd,
            Err(_) if Instant::now() < end => std::thread::sleep(Duration::from_millis(50)),
            Err(error) => panic!("no control window: {error}"),
        }
    };
    let post = |msg, wparam| {
        // SAFETY: posting to a window of another process; it may be gone, which is an error.
        unsafe { PostMessageW(Some(control), msg, WPARAM(wparam), LPARAM(0)) }
    };
    // Sleep and wake as Windows sends them.
    post(WM_POWERBROADCAST, PBT_APMSUSPEND as usize).unwrap();
    let end = Instant::now() + Duration::from_secs(5);
    while !log(data.path()).contains("ready for sleep") && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(50));
    }
    let refused = app.run(json!({ "type": "settings.reset" }));
    assert_eq!(refused["error"], "The computer is going to sleep.");
    post(WM_POWERBROADCAST, PBT_APMRESUMEAUTOMATIC as usize).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        app.run(json!({ "type": "settings.reset" })),
        json!({ "ok": true })
    );

    let asked = Instant::now();
    post(WM_CLOSE, 0).unwrap();
    app.report("ended", QUIT_LIMIT);
    assert_eq!(app.exit(QUIT_LIMIT), Some(0));
    eprintln!("ended {:?} after WM_CLOSE", asked.elapsed());
    let log = log(data.path());
    assert!(log.contains("ready for sleep"), "{log}");
    assert!(log.contains("shut down"), "{log}");
}

/// A panic on the core thread ends the program, tray included, instead of leaving an icon whose
/// menu does nothing; the start counts as one that did not last (7.2).
#[test]
fn a_broken_core_thread_ends_the_program() {
    use windows::Win32::UI::WindowsAndMessaging::FindWindowW;
    use windows::core::HSTRING;

    let data = TempFolder::new();
    not_first_run(data.path());
    let mut app = Farscreen::start(data.path(), 4880, &[]);
    app.report("ready", START_LIMIT);
    let class = HSTRING::from(format!("{}.control", app.instance));
    // SAFETY: the class name outlives the call.
    let window = || unsafe { FindWindowW(&class, None) }.is_ok();
    let end = Instant::now() + START_LIMIT;
    while !window() {
        assert!(Instant::now() < end, "no control window");
        std::thread::sleep(Duration::from_millis(50));
    }
    // The shell has started the services.
    assert_eq!(
        app.run(json!({ "type": "settings.reset" })),
        json!({ "ok": true })
    );
    app.send(json!({ "control": "crash" }));
    let code = app.exit(QUIT_LIMIT);
    assert!(matches!(code, Some(c) if c != 0), "exit code {code:?}");
    assert!(!window(), "the control window is gone");
    let starts = std::fs::read_to_string(data.path().join("starts")).unwrap_or_default();
    assert_eq!(starts.trim(), "1");
}

/// Starts that end before 60 s are counted in `starts`; an orderly end clears the count (7.2).
#[test]
fn starts_that_did_not_last_are_counted() {
    let data = TempFolder::new();
    let starts = data.path().join("starts");
    let count = || std::fs::read_to_string(&starts).ok();
    for expected in ["1", "2"] {
        let mut app = Farscreen::start(data.path(), 4886, &["--headless"]);
        app.report("ready", START_LIMIT);
        assert_eq!(count().as_deref().map(str::trim), Some(expected));
        // Killed like a crash: nothing is written at the end.
        app.kill();
        // The lock file goes with the process.
        std::thread::sleep(Duration::from_millis(200));
    }
    let mut app = Farscreen::start(data.path(), 4886, &["--headless"]);
    app.report("ready", START_LIMIT);
    assert_eq!(count().as_deref().map(str::trim), Some("3"));
    app.send(json!({ "control": "quit" }));
    assert_eq!(app.exit(QUIT_LIMIT), Some(0));
    assert_eq!(count(), None);
}

/// Windows may end the process as soon as the end of the session is answered, so that answer
/// already counts as an orderly end (7.2).
#[test]
fn the_end_of_the_session_is_an_orderly_end() {
    let data = TempFolder::new();
    let starts = data.path().join("starts");
    let mut app = Farscreen::start(data.path(), 4889, &["--headless"]);
    app.report("ready", START_LIMIT);
    assert!(starts.exists());
    app.send(json!({ "control": "endSession" }));
    app.report("sessionEnded", Duration::from_secs(5));
    // Ended by Windows: nothing runs after the answer.
    app.kill();
    assert!(!starts.exists(), "the count was not cleared");
}

/// A second copy on the same data folder gives up and says why, without harm to the first.
#[test]
fn a_second_copy_on_the_same_data_does_not_start() {
    let data = TempFolder::new();
    let mut first = Farscreen::start(data.path(), 4887, &["--headless"]);
    first.report("ready", START_LIMIT);
    let second = Command::new(EXE)
        .args(["--headless", "--stdio", "--port", "4888", "--data-dir"])
        .arg(data.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .expect("the second copy runs");
    assert_eq!(second.status.code(), Some(1));
    let said = String::from_utf8_lossy(&second.stderr);
    assert!(
        said.contains("An older version of Farscreen is still running"),
        "{said}"
    );
    // The count of the first start is left as it was (7.2).
    let starts = std::fs::read_to_string(data.path().join("starts")).unwrap_or_default();
    assert_eq!(starts.trim(), "1");
    let taken = first.run(json!({ "type": "settings.reset" }));
    assert_eq!(taken, json!({ "ok": true }));
    first.send(json!({ "control": "quit" }));
    assert_eq!(first.exit(QUIT_LIMIT), Some(0));
}
