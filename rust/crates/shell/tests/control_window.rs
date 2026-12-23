//! What other programs and Windows tell the control window, with real windows but no browser and, for
//! lack of assets, no tray icon. Messages are sent to our own windows; nothing here puts the PC to
//! sleep or presses keys. The same promises for Linux are in desktop.rs, x_server.rs
//! and page.rs.

#![cfg(windows)]

use std::{
    ffi::c_void,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicUsize, Ordering::SeqCst},
        mpsc::{Receiver, Sender, channel},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use farscreen_shell::{
    EmbeddedAssets, Hotkey, Origin, Reply, Result, Shell, ShellEvent, ShellHandle, ShellHandler,
    ShellOptions, TrayState,
};
use serde_json::Value;
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, WPARAM},
        UI::WindowsAndMessaging::*,
    },
    core::{HSTRING, PCWSTR},
};

struct App {
    events: Sender<String>,
    /// Locked by a test to hold the shell thread up inside a `Pinned` event.
    gate: Arc<Mutex<()>>,
    version: Arc<AtomicUsize>,
    seen: Arc<AtomicUsize>,
}

impl ShellHandler for App {
    fn snapshot(&self) -> Arc<str> {
        "{}".into()
    }

    fn tray_state(&self) -> Result<TrayState> {
        self.seen.store(self.version.load(SeqCst), SeqCst);
        Ok(TrayState::default())
    }

    fn command(&self, _: Origin, _: Value, _: Reply) {}

    fn event(&self, event: ShellEvent) {
        match event {
            ShellEvent::Problem(_) => return, // the missing tray icon
            ShellEvent::HotkeyRefused { id, .. } => {
                let _ = self.events.send(format!("refused {id}"));
                return;
            }
            _ => {}
        }
        let pinned = matches!(event, ShellEvent::Pinned { .. });
        let _ = self.events.send(format!("{event:?}"));
        if pinned {
            drop(self.gate.lock().unwrap_or_else(PoisonError::into_inner));
        }
    }

    fn end_session(&self) {
        let _ = self.events.send("end_session".into());
    }
}

struct Running {
    shell: ShellHandle,
    control: isize,
    events: Receiver<String>,
    gate: Arc<Mutex<()>>,
    version: Arc<AtomicUsize>,
    seen: Arc<AtomicUsize>,
    thread: JoinHandle<()>,
}

impl Running {
    fn start(test: &str) -> Self {
        let name = format!("Farscreen-test-{}-{test}", std::process::id());
        let (events, received) = channel();
        let (tell, told) = channel();
        let gate = Arc::new(Mutex::new(()));
        let (version, seen) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let app = App {
            events,
            gate: gate.clone(),
            version: version.clone(),
            seen: seen.clone(),
        };
        let class = HSTRING::from(format!("{name}.control"));
        let thread = thread::spawn(move || {
            let data = std::env::temp_dir().join(&name);
            let options = ShellOptions::new(name, EmbeddedAssets(&[]), data);
            let shell = Shell::new(options, app).unwrap();
            tell.send(shell.handle()).unwrap();
            shell.run().unwrap();
        });
        let shell = told.recv().unwrap();
        // SAFETY: the class name outlives the call.
        let control = unsafe { FindWindowW(PCWSTR(class.as_ptr()), None) }.unwrap();
        Self {
            shell,
            control: control.0 as isize,
            events: received,
            gate,
            version,
            seen,
            thread,
        }
    }

    fn window(&self) -> HWND {
        HWND(self.control as *mut c_void)
    }

    fn send(&self, message: u32, wparam: u32, lparam: isize) -> isize {
        let wparam = WPARAM(wparam as usize);
        // SAFETY: pointers passed in `lparam` outlive the call, and it is the same process.
        unsafe { SendMessageW(self.window(), message, Some(wparam), Some(LPARAM(lparam))) }.0
    }

    fn post(&self, message: u32, lparam: isize) -> bool {
        // SAFETY: no pointers.
        unsafe { PostMessageW(Some(self.window()), message, WPARAM(0), LPARAM(lparam)) }.is_ok()
    }

    fn next(&self) -> String {
        self.events
            .recv_timeout(Duration::from_secs(10))
            .unwrap_or_else(|e| e.to_string())
    }

    /// Everything that was sent before has been handled when a request has been.
    fn settle(&self) -> Vec<String> {
        self.shell.set_pinned(true, false);
        std::iter::from_fn(|| Some(self.next()).filter(|e| !e.starts_with("Pinned"))).collect()
    }

    fn ended(self) {
        for _ in 0..1000 {
            if self.thread.is_finished() {
                return self.thread.join().unwrap();
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("the shell is still running");
    }
}

#[test]
fn closing_the_control_window_ends_the_shell() {
    let running = Running::start("close");
    assert!(running.post(WM_CLOSE, 0));
    running.ended();
}

#[test]
fn the_end_of_the_session_is_told_once() {
    let running = Running::start("session");
    assert_eq!(running.send(WM_QUERYENDSESSION, 0, 0), 1);
    running.send(WM_ENDSESSION, 0, 0); // another program refused
    assert!(running.settle().is_empty());
    assert_eq!(running.send(WM_QUERYENDSESSION, 0, 0), 1);
    running.send(WM_ENDSESSION, 1, 0);
    // Sent, not posted: the app has saved by the time the message returns.
    assert_eq!(running.events.try_recv().as_deref(), Ok("end_session"));
    running.ended();
}

#[test]
fn an_installer_closes_the_shell() {
    let running = Running::start("installer");
    let closeapp = ENDSESSION_CLOSEAPP as isize;
    assert_eq!(running.send(WM_QUERYENDSESSION, 0, closeapp), 1);
    running.send(WM_ENDSESSION, 1, closeapp);
    running.post(WM_CLOSE, 0);
    assert_eq!(running.next(), "end_session");
    running.ended();
}

#[test]
fn a_thread_can_run_one_shell_after_another() {
    let app = || App {
        events: channel().0,
        gate: Arc::default(),
        version: Arc::default(),
        seen: Arc::default(),
    };
    let name = format!("Farscreen-test-{}-again", std::process::id());
    for _ in 0..2 {
        let options = ShellOptions::new(&name, EmbeddedAssets(&[]), std::env::temp_dir());
        let shell = Shell::new(options, app()).unwrap();
        let handle = shell.handle();
        // Left over, this would end the second loop before it does anything.
        handle.quit();
        handle.quit();
        shell.run().unwrap();
        handle.show_panel();
    }
}

/// Runs a message loop of its own inside an event and swallows the WM_QUIT that ends it, as Windows
/// does while the user moves or resizes a window.
struct Swallows(Sender<()>);

impl ShellHandler for Swallows {
    fn snapshot(&self) -> Arc<str> {
        "{}".into()
    }

    fn command(&self, _: Origin, _: Value, _: Reply) {}

    fn event(&self, event: ShellEvent) {
        if matches!(event, ShellEvent::Pinned { .. }) {
            let _ = self.0.send(());
            let mut msg = MSG::default();
            // SAFETY: the usual message loop.
            while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
                unsafe { DispatchMessageW(&msg) };
            }
        }
    }

    fn end_session(&self) {}
}

#[test]
fn a_loop_that_swallows_the_quit_does_not_keep_the_shell() {
    let ways: [fn(&ShellHandle, HWND); 3] = [
        |shell, _| shell.quit(),
        // SAFETY: no pointers.
        |_, hwnd| unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) }.unwrap(),
        |_, hwnd| {
            // SAFETY: no pointers.
            unsafe { SendMessageW(hwnd, WM_ENDSESSION, Some(WPARAM(1)), None) };
        },
    ];
    for (i, leave) in ways.into_iter().enumerate() {
        let name = format!("Farscreen-test-{}-swallow-{i}", std::process::id());
        let class = HSTRING::from(format!("{name}.control"));
        let (tell, told) = channel();
        let (looping, in_loop) = channel();
        let (done, ended) = channel();
        let thread = thread::spawn(move || {
            let options = ShellOptions::new(name, EmbeddedAssets(&[]), std::env::temp_dir());
            let shell = Shell::new(options, Swallows(looping)).unwrap();
            tell.send(shell.handle()).unwrap();
            shell.run().unwrap();
            let mut msg = MSG::default();
            // SAFETY: `msg` outlives the call.
            let left = unsafe { PeekMessageW(&mut msg, None, WM_QUIT, WM_QUIT, PM_REMOVE) };
            done.send(left.as_bool()).unwrap();
        });
        let shell = told.recv().unwrap();
        shell.set_pinned(true, false);
        in_loop.recv_timeout(Duration::from_secs(10)).unwrap();
        // SAFETY: the class name outlives the call.
        leave(
            &shell,
            unsafe { FindWindowW(PCWSTR(class.as_ptr()), None) }.unwrap(),
        );
        let left = ended.recv_timeout(Duration::from_secs(10));
        assert_eq!(left, Ok(false), "way {i}");
        thread.join().unwrap();
    }
}

/// The run that ends normally must take its WM_QUIT along too.
#[test]
fn no_quit_is_left_for_the_next_loop_of_the_thread() {
    let app = App {
        events: channel().0,
        gate: Arc::default(),
        version: Arc::default(),
        seen: Arc::default(),
    };
    let name = format!("Farscreen-test-{}-left", std::process::id());
    let options = ShellOptions::new(name, EmbeddedAssets(&[]), std::env::temp_dir());
    let shell = Shell::new(options, app).unwrap();
    shell.handle().quit();
    shell.run().unwrap();
    let mut msg = MSG::default();
    // SAFETY: `msg` outlives the call.
    assert!(!unsafe { PeekMessageW(&mut msg, None, WM_QUIT, WM_QUIT, PM_REMOVE) }.as_bool());
}

#[test]
fn suspend_and_resume_come_in_pairs() {
    let running = Running::start("power");
    let power = |code| running.send(WM_POWERBROADCAST, code, 0);
    running.settle();
    for code in [PBT_APMSUSPEND, PBT_APMSUSPEND] {
        assert_eq!(power(code), 1);
    }
    power(PBT_APMRESUMEAUTOMATIC);
    power(PBT_APMRESUMESUSPEND);
    power(PBT_APMPOWERSTATUSCHANGE);
    power(PBT_APMSUSPEND);
    power(PBT_APMRESUMEAUTOMATIC);
    assert_eq!(running.settle(), ["Suspend", "Resume", "Suspend", "Resume"]);
    running.shell.quit();
    running.ended();
}

#[test]
fn hotkeys_are_replaced_refused_and_told() {
    let running = Running::start("hotkeys");
    let key = |text: &str| text.parse::<Hotkey>().unwrap();
    let (a, b) = (
        key("Ctrl+Alt+Shift+F22"),
        key("CommandOrControl+Alt+Shift+F23"),
    );
    // What Windows would post: the modifiers (Alt 1, Ctrl 2, Shift 4) and the key.
    let press = |f: isize| assert!(running.post(WM_HOTKEY, (0x6f + f) << 16 | 7));
    running.shell.set_hotkeys(vec![(7, a), (8, b)]);
    running.settle();
    press(22);
    press(23);
    assert_eq!([running.next(), running.next()], ["Hotkey(7)", "Hotkey(8)"]);

    let other = Running::start("hotkeys-other");
    other.shell.set_hotkeys(vec![(1, a)]);
    assert_eq!(other.settle(), ["refused 1"]);

    // Swapped, then one removed and free for others.
    running.shell.set_hotkeys(vec![(7, b), (8, a)]);
    assert!(running.settle().is_empty());
    press(22);
    assert_eq!(running.next(), "Hotkey(8)");
    running.shell.set_hotkeys(vec![(7, b)]);
    running.settle();
    press(22); // from before the change
    assert!(running.settle().is_empty());
    other.shell.set_hotkeys(vec![(1, a)]);
    assert!(other.settle().is_empty());

    running.shell.quit();
    running.ended();
    other.shell.set_hotkeys(vec![(1, a), (2, b)]);
    assert!(other.settle().is_empty());
    other.shell.quit();
    other.ended();
}

/// Windows refuses to post a wake-up while 10,000 messages wait.
#[test]
fn a_full_message_queue_loses_nothing() {
    let running = Running::start("full");
    let gate = running.gate.lock().unwrap();
    running.shell.set_pinned(true, false);
    assert!(running.next().starts_with("Pinned"));
    while running.post(WM_NULL, 0) {}
    running.shell.set_hotkeys(Vec::new());
    running.version.store(5, SeqCst);
    running.shell.state_changed();
    running.shell.quit();
    drop(gate);
    let seen = running.seen.clone();
    running.ended();
    assert_eq!(seen.load(SeqCst), 5);
}

#[test]
fn the_last_change_is_always_seen() {
    let running = Running::start("stress");
    for round in 1..=50 {
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let (shell, version) = (running.shell.clone(), running.version.clone());
                thread::spawn(move || {
                    for _ in 0..500 {
                        version.fetch_add(1, SeqCst);
                        shell.state_changed();
                    }
                })
            })
            .collect();
        threads.into_iter().for_each(|t| t.join().unwrap());
        // No further request here, which would wake the shell up.
        for _ in 0..1000 {
            if running.seen.load(SeqCst) == round * 2000 {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(running.seen.load(SeqCst), round * 2000);
    }
    running.shell.quit();
    running.ended();
}
