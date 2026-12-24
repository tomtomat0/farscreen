//! What the black-box tests share: a running Farscreen.exe, and for the end-to-end tests the
//! peers, the test window and the helper programs of `rust/peers`.

#![allow(dead_code, reason = "each test program uses its own part")]

// An installed app ignores --port, --data-dir and --headless: it would take the user's settings and
// listen on every network.
#[cfg(farscreen_release)]
compile_error!("these tests start Farscreen: build them without FARSCREEN_RELEASE");

#[cfg(target_os = "linux")]
pub mod linux;
pub mod peers;
pub mod steps;

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

pub const EXE: &str = env!("CARGO_BIN_EXE_Farscreen");
/// A debug build reads ffmpeg, displays and devices; generous, as tests may run side by side.
pub const START_LIMIT: Duration = Duration::from_secs(20);
/// The watchdog ends the process after 12 s; an orderly end takes far less.
pub const QUIT_LIMIT: Duration = Duration::from_secs(5);

/// Among the arguments of a copy: its windows may take the focus, as those of the user's own copy do. Only
/// for a display that belongs to the test.
pub const FOCUS: &str = "--focus";

/// A running copy, killed by its handle if a test fails.
pub struct Farscreen {
    pub child: Child,
    pub stdin: Option<ChildStdin>,
    lines: mpsc::Receiver<Value>,
    pub instance: String,
    /// The newest `AppState` read so far.
    pub state: Value,
}

impl Farscreen {
    pub fn start(data: &Path, port: u16, extra: &[&str]) -> Self {
        Self::start_with(data, port, extra, |_| {})
    }

    /// `prepare` may change the environment.
    pub fn start_with(
        data: &Path,
        port: u16,
        extra: &[&str],
        prepare: impl FnOnce(&mut Command),
    ) -> Self {
        Self::start_file(Path::new(EXE), data, port, extra, prepare)
    }

    /// The same with the program in another place.
    pub fn start_file(
        exe: &Path,
        data: &Path,
        port: u16,
        extra: &[&str],
        prepare: impl FnOnce(&mut Command),
    ) -> Self {
        let instance = format!("farscreen-test-{}-{port}", std::process::id());
        let mut command = Command::new(exe);
        command
            .args(["--stdio", "--port", &port.to_string()])
            .arg("--data-dir")
            .arg(data)
            .args(["--instance", &instance])
            .args(extra)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if !extra.contains(&FOCUS) {
            command.arg("--no-focus");
        }
        prepare(&mut command);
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
            state: Value::Null,
        }
    }

    pub fn send(&mut self, message: Value) {
        let stdin = self.stdin.as_mut().expect("stdin is open");
        writeln!(stdin, "{message}").expect("the program reads stdin");
        stdin.flush().expect("the program reads stdin");
    }

    /// The first report `{"farscreen": kind}` within `limit`, skipping states.
    pub fn report(&mut self, kind: &str, limit: Duration) -> Value {
        let end = Instant::now() + limit;
        loop {
            let left = end.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(left) {
                Ok(line) if line["farscreen"] == kind => return line,
                Ok(line) => self.keep(line),
                Err(error) => panic!("no {kind} within {limit:?}: {error}"),
            }
        }
    }

    /// The answer to one command.
    pub fn run(&mut self, command: Value) -> Value {
        let kind = command["type"].clone();
        self.send(command);
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            let left = end.saturating_duration_since(Instant::now());
            let line = (self.lines.recv_timeout(left))
                .unwrap_or_else(|error| panic!("no answer to {kind}: {error}. {}", self.state));
            if line["farscreen"] == "result" && line["type"] == kind {
                return line["result"].clone();
            }
            self.keep(line);
        }
    }

    fn keep(&mut self, line: Value) {
        if line.get("appVersion").is_some() {
            self.state = line;
        }
    }

    /// Runs a command that has to work.
    pub fn must(&mut self, command: Value) {
        let result = self.run(command.clone());
        assert_eq!(result["ok"], true, "{command}: {result}");
    }

    /// The first state that `ok` accepts, the current one included.
    pub fn until(&mut self, what: &str, limit: Duration, ok: impl Fn(&Value) -> bool) -> Value {
        let end = Instant::now() + limit;
        while !ok(&self.state) {
            let left = end.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(left) {
                Ok(line) => self.keep(line),
                Err(error) => {
                    let (sessions, notices) = (&self.state["sessions"], &self.state["notices"]);
                    let port = &self.state["server"]["port"];
                    panic!("not {what} in {limit:?} ({error}), port {port}: {sessions} {notices}")
                }
            }
        }
        self.state.clone()
    }

    /// Reads states for a while, so the newest one is known and the pipe does not fill up.
    pub fn watch(&mut self, time: Duration) {
        let end = Instant::now() + time;
        while let Ok(line) =
            (self.lines).recv_timeout(end.saturating_duration_since(Instant::now()))
        {
            self.keep(line);
        }
    }

    /// Quits in order and expects exit code 0.
    pub fn quit(&mut self) {
        self.send(json!({ "control": "quit" }));
        assert_eq!(self.exit(QUIT_LIMIT), Some(0));
    }

    /// Waits for the process to end, at most `limit`.
    pub fn exit(&mut self, limit: Duration) -> Option<i32> {
        let end = Instant::now() + limit;
        while Instant::now() < end {
            if let Some(status) = self.child.try_wait().expect("the process can be asked") {
                return Some(status.code().unwrap_or(-1));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        None
    }

    pub fn kill(&mut self) {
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

/// The log of a copy.
pub fn log(data: &Path) -> String {
    std::fs::read_to_string(data.join("logs").join("farscreen.log")).unwrap_or_default()
}

/// Seeds the settings file so a copy with the real shell leaves the desktop alone: no panel on
/// the first start, no global shortcut and no notifications.
pub fn not_first_run(data: &Path) {
    let file = json!({
        "version": 1,
        "settings": { "showNotifications": false, "panelShortcut": "", "stopShortcut": "" },
        "values": { "launchedBefore": true },
    });
    std::fs::write(data.join("farscreen.json"), file.to_string()).expect("the folder is writable");
}
