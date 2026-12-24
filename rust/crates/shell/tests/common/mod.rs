//! An app that writes down what the shell tells it, and a shell on a thread of its own.

#![allow(dead_code)] // each test program uses a part of it

use std::{
    io::{BufRead, BufReader},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex, MutexGuard, OnceLock, PoisonError,
        atomic::{AtomicUsize, Ordering::SeqCst},
        mpsc::{Receiver, Sender, channel},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use farscreen_shell::{
    EmbeddedAssets, Origin, Reply, Result, Shell, ShellEvent, ShellHandle, ShellHandler,
    ShellOptions, TrayState,
};
use serde_json::Value;

/// Only one thread at a time can have the main loop of GTK, and signals concern the whole process.
pub fn alone() -> MutexGuard<'static, ()> {
    static ONE: Mutex<()> = Mutex::new(());
    ONE.lock().unwrap_or_else(PoisonError::into_inner)
}

pub struct App {
    pub events: Sender<String>,
    pub shell: Arc<Mutex<Option<ShellHandle>>>,
    pub version: Arc<AtomicUsize>,
    pub seen: Arc<AtomicUsize>,
}

impl App {
    pub fn new(events: Sender<String>) -> Self {
        Self {
            events,
            shell: Arc::default(),
            version: Arc::default(),
            seen: Arc::default(),
        }
    }
}

impl ShellHandler for App {
    fn snapshot(&self) -> Arc<str> {
        r#"{"computerName":"R&D <1>"}"#.into()
    }

    fn tray_state(&self) -> Result<TrayState> {
        self.seen.store(self.version.load(SeqCst), SeqCst);
        Ok(TrayState::default())
    }

    fn command(&self, origin: Origin, command: Value, reply: Reply) {
        let _ = self.events.send(format!("{origin:?} {command}"));
        let shell = self.shell.lock().unwrap();
        if let Some(result) = shell.as_ref().and_then(|s| s.run_window_command(&command)) {
            reply.send(result);
        }
    }

    fn event(&self, event: ShellEvent) {
        let text = match event {
            // The missing tray icon.
            ShellEvent::Problem(e) if e.to_string().contains("assets/tray") => return,
            ShellEvent::Problem(e) => format!("problem {e}"),
            ShellEvent::HotkeyRefused { id, .. } => format!("refused {id}"),
            ShellEvent::HotkeyWorks { id, keys } => format!("{id} works with {keys}"),
            ShellEvent::Painted { window, .. } => format!("painted {window:?}"),
            ShellEvent::BrowserGone { .. } => "gone".into(),
            _ => format!("{event:?}"),
        };
        let _ = self.events.send(text);
    }

    fn end_session(&self) {
        let _ = self.events.send("end_session".into());
    }
}

pub struct Running {
    pub shell: ShellHandle,
    pub events: Receiver<String>,
    pub version: Arc<AtomicUsize>,
    pub seen: Arc<AtomicUsize>,
    thread: JoinHandle<()>,
}

impl Running {
    pub fn start(name: &str, set: impl FnOnce(&mut ShellOptions) + Send + 'static) -> Self {
        let name = format!("Farscreen-test-{}-{name}", std::process::id());
        let (events, received) = channel();
        let (tell, told) = channel();
        let app = App::new(events);
        let (version, seen, place) = (app.version.clone(), app.seen.clone(), app.shell.clone());
        let thread = thread::spawn(move || {
            let data = std::env::temp_dir().join(&name);
            let mut options = ShellOptions::new(name, EmbeddedAssets(&[]), data);
            options.show_without_tray = false;
            set(&mut options);
            let shell = Shell::new(options, app).unwrap();
            tell.send(shell.handle()).unwrap();
            shell.run().unwrap();
        });
        let shell = told.recv().unwrap();
        place.lock().unwrap().replace(shell.clone());
        Self {
            shell,
            events: received,
            version,
            seen,
            thread,
        }
    }

    pub fn next(&self) -> String {
        self.events
            .recv_timeout(Duration::from_secs(20))
            .unwrap_or_else(|e| e.to_string())
    }

    /// Leaves out what comes before.
    pub fn wait_for(&self, wanted: &str) {
        let mut others = Vec::new();
        loop {
            let event = self.next();
            if event == wanted {
                return;
            }
            assert!(!event.contains("timed out"), "no {wanted}, but {others:?}");
            others.push(event);
        }
    }

    /// Everything that was sent before has been handled when a request has been.
    pub fn settle(&self) -> Vec<String> {
        self.shell.set_pinned(self.shell.pinned(), false);
        std::iter::from_fn(|| Some(self.next()).filter(|e| !e.starts_with("Pinned"))).collect()
    }

    pub fn ended(self) {
        for _ in 0..1000 {
            if self.thread.is_finished() {
                return self.thread.join().unwrap();
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("the shell is still running");
    }
}

/// A Wayland compositor that shows nothing.
#[allow(dead_code)]
pub struct Compositor {
    process: Child,
    folder: std::path::PathBuf,
}

impl Drop for Compositor {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
        let _ = std::fs::remove_dir_all(&self.folder);
    }
}

/// Starts one and makes it the display of this process, where that is possible.
#[allow(dead_code)]
pub fn compositor() -> Option<Compositor> {
    let folder = std::env::temp_dir().join(format!("farscreen-wayland-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::set_permissions(&folder, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    std::fs::write(folder.join("config"), "xwayland disable\n").unwrap();
    let mut command = Command::new("sway");
    command.arg("--config").arg(folder.join("config"));
    command.env("WLR_BACKENDS", "headless");
    command.env("WLR_RENDERER", "pixman");
    command.env("WLR_LIBINPUT_NO_DEVICES", "1");
    command.env("XDG_RUNTIME_DIR", &folder);
    command.env_remove("WAYLAND_DISPLAY").env_remove("DISPLAY");
    command.stdout(Stdio::null()).stderr(Stdio::null());
    // SAFETY: only a system call between fork and exec.
    unsafe {
        std::os::unix::process::CommandExt::pre_exec(&mut command, || {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        })
    };
    let Ok(process) = command.spawn() else {
        eprintln!("not tested: there is no sway");
        let _ = std::fs::remove_dir_all(&folder);
        return None;
    };
    let mut started = Compositor {
        process,
        folder: folder.clone(),
    };
    let mut found = None;
    for _ in 0..100 {
        let names = std::fs::read_dir(&folder).unwrap().flatten();
        let mut names = names.map(|entry| entry.file_name().into_string().unwrap());
        found = names.find(|name| name.starts_with("wayland-") && !name.ends_with(".lock"));
        if found.is_some() || started.process.try_wait().unwrap().is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    let Some(name) = found else {
        eprintln!("not tested: sway does not run here");
        return None;
    };
    // SAFETY: the only test of the program comes here first, so no other thread reads the environment
    // yet.
    unsafe {
        std::env::set_var("XDG_RUNTIME_DIR", &folder);
        std::env::set_var("WAYLAND_DISPLAY", name);
        std::env::remove_var("DISPLAY");
        std::env::set_var("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent");
        std::env::set_var("DBUS_SYSTEM_BUS_ADDRESS", "unix:path=/nonexistent");
    }
    Some(started)
}

/// Ends with the test program: it is told when the pipe closes.
struct XServer(#[allow(dead_code)] Child);

/// Starts the server and makes it the display of this process. False where that is not possible.
pub fn x_server() -> bool {
    static SERVER: OnceLock<Option<XServer>> = OnceLock::new();
    let server = SERVER.get_or_init(|| {
        let mut command = Command::new("Xvfb");
        command.args(["-displayfd", "1", "-screen", "0", "1280x900x24"]);
        command.args(["-nolisten", "tcp", "-terminate"]);
        command.stdout(Stdio::piped()).stderr(Stdio::null());
        // SAFETY: only a system call between fork and exec.
        unsafe {
            std::os::unix::process::CommandExt::pre_exec(&mut command, || {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                Ok(())
            })
        };
        let mut server = command.spawn().ok()?;
        let mut number = String::new();
        let mut output = BufReader::new(server.stdout.take()?);
        output.read_line(&mut number).ok()?;
        // SAFETY: the only test of the program comes here first, so no other thread reads the environment
        // yet.
        unsafe {
            std::env::set_var("DISPLAY", format!(":{}", number.trim()));
            std::env::remove_var("WAYLAND_DISPLAY");
            std::env::remove_var("XDG_SESSION_TYPE");
            std::env::set_var("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent");
            std::env::set_var("DBUS_SYSTEM_BUS_ADDRESS", "unix:path=/nonexistent");
        }
        Some(XServer(server))
    });
    if server.is_none() {
        eprintln!("not tested: there is no Xvfb");
    }
    server.is_some()
}
