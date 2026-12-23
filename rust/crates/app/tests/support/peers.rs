//! The peers of `rust/peers` as child processes. Each ends with its stdin, so none outlives a test
//! that was killed, and is killed by its handle if it does not.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Mutex, MutexGuard, OnceLock, mpsc};
use std::time::{Duration, Instant};

/// Encoders, fixed ports and the memory figures do not go together with a second test.
pub fn alone() -> MutexGuard<'static, ()> {
    static ONE: Mutex<()> = Mutex::new(());
    ONE.lock().unwrap_or_else(|broken| broken.into_inner())
}

fn folder() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../peers")
}

/// A program of `rust/peers/src/bin`, built once beside the target folder of this test.
pub fn program(name: &str) -> PathBuf {
    static BUILT: OnceLock<PathBuf> = OnceLock::new();
    let built = BUILT.get_or_init(|| {
        let target = Path::new(super::EXE)
            .ancestors()
            .nth(2)
            .expect("the exe is in target/<profile>")
            .join("peers");
        let status = Command::new(std::env::var_os("CARGO").unwrap_or("cargo".into()))
            .args(["build", "--quiet", "--offline", "--locked"])
            .arg("--manifest-path")
            .arg(folder().join("Cargo.toml"))
            .arg("--target-dir")
            .arg(&target)
            .status()
            .expect("cargo runs");
        assert!(status.success(), "the helper programs do not build");
        target.join("debug")
    });
    built.join(format!("{name}{}", std::env::consts::EXE_SUFFIX))
}

/// A child that prints JSON lines and ends with its stdin.
pub struct Talking {
    pub child: Child,
    stdin: Option<ChildStdin>,
    lines: mpsc::Receiver<Value>,
    /// Everything it said so far.
    pub said: Vec<Value>,
}

impl Talking {
    pub fn start(command: &mut Command) -> Self {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap_or_else(|error| panic!("{command:?}: {error}"));
        let stdout = child.stdout.take().expect("stdout is piped");
        let (send, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let value = serde_json::from_str(&line).unwrap_or(Value::String(line));
                if send.send(value).is_err() {
                    break;
                }
            }
        });
        Self {
            stdin: child.stdin.take(),
            child,
            lines,
            said: Vec::new(),
        }
    }

    pub fn tell(&mut self, line: &Value) {
        let stdin = self.stdin.as_mut().expect("stdin is open");
        writeln!(stdin, "{line}").expect("the program reads stdin");
    }

    /// The first line that `ok` accepts, those already read included.
    pub fn line(&mut self, what: &str, limit: Duration, ok: impl Fn(&Value) -> bool) -> Value {
        if let Some(found) = self.said.iter().find(|line| ok(line)) {
            return found.clone();
        }
        let end = Instant::now() + limit;
        loop {
            let left = end.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(left) {
                Ok(line) => {
                    self.said.push(line.clone());
                    if ok(&line) {
                        return line;
                    }
                }
                Err(error) => panic!("no {what} in {limit:?} ({error}): {:?}", self.said),
            }
        }
    }

    /// The first event of this kind.
    pub fn event(&mut self, kind: &str, limit: Duration) -> Value {
        self.line(kind, limit, |line| line["event"] == kind)
    }

    /// Closes stdin and waits for the end, which includes a look into what was received.
    fn end(&mut self) {
        drop(self.stdin.take());
        while let Ok(line) = self.lines.recv_timeout(Duration::from_secs(60)) {
            self.said.push(line);
        }
        let end = Instant::now() + Duration::from_secs(5);
        while Instant::now() < end && matches!(self.child.try_wait(), Ok(None)) {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Talking {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// A receiver played by node.
pub struct Peer(pub Talking);

impl Peer {
    pub fn start(name: &str, out: &Path, args: &[&str]) -> Self {
        let mut command = Command::new("node");
        command
            .arg(folder().join(format!("{name}.ts")))
            .arg("--out")
            .arg(out)
            .args(args);
        Self(Talking::start(&mut command))
    }

    /// What it says once it can be reached. The first start of a browser takes long on a busy
    /// machine, and after its own limit of 15 s for the page, a peer says itself what is missing.
    pub fn listening(&mut self) -> Value {
        self.0.event("listening", Duration::from_secs(60))
    }

    pub fn event(&mut self, kind: &str, limit: Duration) -> Value {
        self.0.event(kind, limit)
    }

    /// Has `chrome.ts` do something on the page, and waits until it is done.
    pub fn obey(&mut self, order: &Value) {
        self.0.tell(order);
        let ours = order.to_string();
        let answer = self.0.line("answer", Duration::from_secs(20), |line| {
            matches!(line["event"].as_str(), Some("done" | "failed")) && line["order"] == ours
        });
        assert_eq!(answer["event"], "done", "{answer}");
    }

    /// Ends the peer and returns its last line.
    pub fn finish(mut self) -> Value {
        self.0.end();
        let last = self.0.said.last().cloned().unwrap_or_default();
        assert_eq!(last["event"], "summary", "{:?}", self.0.said);
        last
    }
}

/// The moving picture on the screen. It never has the focus.
pub struct TestWindow {
    program: Talking,
    pub handle: i64,
}

impl TestWindow {
    pub fn open(args: &[&str]) -> Self {
        let mut program = Talking::start(Command::new(program("window")).args(args));
        let line = program.line("window", Duration::from_secs(10), |line| {
            line.get("window").is_some()
        });
        let handle = line["window"].as_i64().expect("a window handle");
        Self { program, handle }
    }

    /// The source to select.
    pub fn source(&self) -> Value {
        json!({ "kind": "window", "sourceId": format!("window:{}", self.handle) })
    }

    pub fn close(mut self) {
        self.program.end();
        let last = self.program.said.last().cloned().unwrap_or_default();
        println!("test window: {last}");
        assert_eq!(last["hadFocus"], false, "{last}");
        assert!(!is_window(self.handle), "the test window is gone");
    }
}

#[cfg(windows)]
fn is_window(handle: i64) -> bool {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::IsWindow;

    // SAFETY: only asks whether the handle is still a window.
    unsafe { IsWindow(Some(HWND(handle as *mut _))) }.as_bool()
}

#[cfg(target_os = "linux")]
fn is_window(handle: i64) -> bool {
    use x11rb::protocol::xproto::ConnectionExt;

    let (x, _) = x11rb::connect(None).expect("the X server answers");
    let asked = x.get_window_attributes(handle as u32).unwrap();
    asked.reply().is_ok()
}

/// Whether a program has its panel on the screen, and whether one of its windows has the focus.
#[cfg(target_os = "linux")]
pub fn panel_and_focus(pid: u32) -> (bool, bool) {
    super::linux::window_and_focus(None, pid)
}

/// Whether a program has its panel on the screen, and whether one of its windows has the focus.
#[cfg(windows)]
pub fn panel_and_focus(pid: u32) -> (bool, bool) {
    use windows::Win32::Foundation::{HWND, LPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GWL_EXSTYLE, GetForegroundWindow, GetWindowLongW, GetWindowThreadProcessId,
        IsWindowVisible, WS_EX_TOPMOST,
    };
    use windows::core::BOOL;

    extern "system" fn add(window: HWND, list: LPARAM) -> BOOL {
        // SAFETY: the list that EnumWindows was given below, on this thread.
        unsafe { &mut *(list.0 as *mut Vec<HWND>) }.push(window);
        true.into()
    }
    let owner = |window| {
        let mut owner = 0;
        // SAFETY: only asks; a window that is gone has no owner.
        unsafe { GetWindowThreadProcessId(window, Some(&mut owner)) };
        owner
    };
    let mut all: Vec<HWND> = Vec::new();
    // SAFETY: the list outlives the call; the others only ask.
    unsafe {
        let _ = EnumWindows(Some(add), LPARAM(&raw mut all as isize));
        let panel = all.iter().any(|w| {
            let style = GetWindowLongW(*w, GWL_EXSTYLE) as u32;
            owner(*w) == pid && style & WS_EX_TOPMOST.0 != 0 && IsWindowVisible(*w).as_bool()
        });
        (panel, owner(GetForegroundWindow()) == pid)
    }
}

/// The memory of a process and everything it started, see `rust/peers/src/bin/memory.rs`.
pub fn memory(pid: u32) -> Value {
    let output = Command::new(program("memory"))
        .arg(pid.to_string())
        .output()
        .expect("the memory program runs");
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "no memory of {pid}: {said}");
    serde_json::from_slice(&output.stdout).expect("one JSON line")
}

/// Runs ffmpeg to make a file for a test.
pub fn ffmpeg(args: &[&str], file: &Path) {
    let output = Command::new("ffmpeg")
        .args(["-hide_banner", "-nostdin", "-v", "error", "-y"])
        .args(args)
        .arg(file)
        .output()
        .expect("ffmpeg is installed");
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{said}");
}

/// `seconds` of H.264 with 30 pictures of `size` a second and a quiet 440 Hz tone in AAC. Nothing ever plays it aloud.
pub fn movie(folder: &Path, size: &str, seconds: u32) -> PathBuf {
    let file = folder.join("movie.mp4");
    let picture = format!("testsrc2=size={size}:rate=30:duration={seconds}");
    let tone = format!("sine=frequency=440:sample_rate=48000:duration={seconds},volume=0.2");
    let codecs = "-c:v libx264 -preset veryfast -pix_fmt yuv420p -c:a aac -ac 2 -shortest";
    let mut args = vec!["-f", "lavfi", "-i", &picture, "-f", "lavfi", "-i", &tone];
    args.extend(codecs.split(' '));
    args.extend(["-movflags", "+faststart"]);
    ffmpeg(&args, &file);
    file
}

/// The same in Matroska.
pub fn mkv(movie: &Path) -> PathBuf {
    let file = movie.with_extension("mkv");
    let input = movie.to_str().expect("a plain path");
    ffmpeg(&["-i", input, "-c", "copy"], &file);
    file
}

/// Only the tone.
pub fn tone(folder: &Path, seconds: u32) -> PathBuf {
    let file = folder.join("tone.m4a");
    let tone = format!("sine=frequency=440:sample_rate=48000:duration={seconds},volume=0.2");
    ffmpeg(
        &["-f", "lavfi", "-i", &tone, "-ac", "2", "-c:a", "aac"],
        &file,
    );
    file
}
