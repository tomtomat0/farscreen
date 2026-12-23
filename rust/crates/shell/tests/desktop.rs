//! What the system and the desktop tell the shell on Linux, without any window: the display is a
//! socket that says nothing, and logind a program that only this test talks to. The same promises for
//! Windows are in control_window.rs, and those that need an X server in x_server.rs and page.rs.

#![cfg(target_os = "linux")]

use std::{
    os::unix::net::UnixListener,
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex, OnceLock, atomic::Ordering::SeqCst, mpsc::channel},
    thread,
    time::Duration,
};

use common::{App, Running, alone};
use farscreen_shell::{
    EmbeddedAssets, Origin, Reply, Shell, ShellEvent, ShellHandler, ShellOptions,
};
use serde_json::Value;

mod common;

/// A display that takes connections and is silent, and no bus.
fn display() -> &'static PathBuf {
    static FOLDER: OnceLock<PathBuf> = OnceLock::new();
    FOLDER.get_or_init(|| {
        let folder = std::env::temp_dir().join(format!("farscreen-desktop-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let listener = UnixListener::bind(folder.join("wayland")).unwrap();
        // SAFETY: every test comes here first, under the lock of `alone`, so no other thread reads
        // the environment yet.
        unsafe {
            // Whoever runs the tests may ignore some of them.
            for kind in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
                libc::signal(kind, libc::SIG_DFL);
            }
            std::env::set_var("XDG_RUNTIME_DIR", &folder);
            std::env::set_var("WAYLAND_DISPLAY", "wayland");
            std::env::set_var("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent");
            std::env::set_var(
                "DBUS_SYSTEM_BUS_ADDRESS",
                format!("unix:path={}", folder.join("system").display()),
            );
        }
        thread::spawn(move || {
            let mut connections = Vec::new();
            for connection in listener.incoming() {
                connections.push(connection); // dropped, it would be the end of the display
            }
        });
        folder
    })
}

fn signal(signal: i32) {
    // SAFETY: goes to this process, where the shell waits for it.
    assert_eq!(unsafe { libc::kill(libc::getpid(), signal) }, 0);
}

#[test]
fn a_signal_ends_the_session_once() {
    let _alone = alone();
    display();
    for kind in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        let running = Running::start("signal", |_| {});
        assert!(running.settle().is_empty());
        signal(kind);
        assert_eq!(running.next(), "end_session");
        // Nothing more until the shell has ended and dropped the app.
        assert!(running.events.recv().is_err());
        running.ended();
    }
    // One more while the rest of the program puts everything in order. Only Ctrl+C is taken at its
    // word. Not between the rounds: glib notes a signal and hands it out a moment later, which could
    // be to the shell of the next round.
    signal(libc::SIGTERM);
    signal(libc::SIGHUP);
    thread::sleep(Duration::from_secs(1));
}

#[test]
fn a_thread_can_run_one_shell_after_another() {
    let _alone = alone();
    display();
    let name = format!("Farscreen-test-{}-again", std::process::id());
    for _ in 0..2 {
        let options = ShellOptions::new(&name, EmbeddedAssets(&[]), std::env::temp_dir());
        let shell = Shell::new(options, App::new(channel().0)).unwrap();
        let handle = shell.handle();
        handle.quit();
        handle.quit();
        shell.run().unwrap();
        handle.show_panel();
    }
}

#[test]
fn only_one_thread_can_have_a_shell() {
    let _alone = alone();
    display();
    let running = Running::start("first", |_| {});
    let new = || {
        let options = ShellOptions::new("second", EmbeddedAssets(&[]), std::env::temp_dir());
        Shell::new(options, App::new(channel().0)).map(drop)
    };
    let error = new().unwrap_err().to_string();
    assert!(error.contains("another thread"), "{error}");
    running.shell.quit();
    running.ended();
    new().unwrap();
}

/// Runs a main loop of its own inside an event, as a dialog of GTK does.
struct Nested(std::sync::mpsc::Sender<()>);

impl ShellHandler for Nested {
    fn snapshot(&self) -> Arc<str> {
        "{}".into()
    }

    fn command(&self, _: Origin, _: Value, _: Reply) {}

    fn event(&self, event: ShellEvent) {
        if matches!(event, ShellEvent::Pinned { .. }) {
            let inner = gtk::glib::MainLoop::new(None, false);
            let end = inner.clone();
            gtk::glib::timeout_add_local_once(Duration::from_millis(300), move || end.quit());
            let _ = self.0.send(());
            inner.run();
        }
    }

    fn end_session(&self) {}
}

#[test]
fn a_quit_inside_another_loop_is_not_lost() {
    let _alone = alone();
    display();
    let ways: [fn(&farscreen_shell::ShellHandle); 2] =
        [|shell| shell.quit(), |_| signal(libc::SIGTERM)];
    for leave in ways {
        let (tell, told) = channel();
        let (looping, in_loop) = channel();
        let thread = thread::spawn(move || {
            let mut options = ShellOptions::new("x", EmbeddedAssets(&[]), std::env::temp_dir());
            options.show_without_tray = false;
            let shell = Shell::new(options, Nested(looping)).unwrap();
            tell.send(shell.handle()).unwrap();
            shell.run().unwrap();
        });
        let shell = told.recv().unwrap();
        shell.set_pinned(true, false);
        in_loop.recv_timeout(Duration::from_secs(10)).unwrap();
        leave(&shell);
        thread.join().unwrap();
    }
}

#[test]
fn the_last_change_is_always_seen() {
    let _alone = alone();
    display();
    let running = Running::start("stress", |_| {});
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

#[test]
fn a_missing_display_is_an_error() {
    let _alone = alone();
    display();
    let mut child = Command::new(std::env::current_exe().unwrap());
    child
        .args(["--exact", "helper_without_display", "--ignored"])
        .env_remove("DISPLAY")
        .env_remove("XDG_SESSION_TYPE");
    for name in [None, Some("nobody-is-here")] {
        match name {
            Some(name) => child.env("WAYLAND_DISPLAY", name),
            None => child.env_remove("WAYLAND_DISPLAY"),
        };
        let output = child.output().unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{text}");
        assert!(text.contains("1 passed"), "{text}");
    }
}

/// Runs in a process of its own, see above.
#[test]
#[ignore = "started by a_missing_display_is_an_error"]
fn helper_without_display() {
    let options = ShellOptions::new("none", EmbeddedAssets(&[]), std::env::temp_dir());
    let error = Shell::new(options, App::new(channel().0))
        .err()
        .unwrap()
        .to_string();
    assert!(error.starts_with("there is no display"), "{error}");
}

struct Bus(Child);

impl Drop for Bus {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A bus at the address of the system bus, or `None` where there is no dbus-daemon to run.
fn system_bus() -> Option<Bus> {
    let folder = display();
    let socket = folder.join("system");
    let _ = std::fs::remove_file(&socket);
    let config = folder.join("bus.conf");
    let text = format!(
        r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
         "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
        <busconfig><type>session</type><listen>unix:path={}</listen><auth>EXTERNAL</auth>
        <policy context="default"><allow send_destination="*" eavesdrop="true"/>
        <allow eavesdrop="true"/><allow own="*"/></policy></busconfig>"#,
        socket.display()
    );
    std::fs::write(&config, text).unwrap();
    let mut command = Command::new("dbus-daemon");
    command
        .arg(format!("--config-file={}", config.display()))
        .arg("--nofork")
        .stderr(Stdio::null());
    let bus = Bus(command.spawn().ok()?);
    for _ in 0..200 {
        if socket.exists() {
            return Some(bus);
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!("the bus did not start");
}

/// What logind does with programs that want to be told before the computer sleeps.
struct Login(Arc<Mutex<Vec<std::io::PipeReader>>>);

#[zbus::interface(name = "org.freedesktop.login1.Manager")]
impl Login {
    fn inhibit(&self, what: &str, _who: &str, _why: &str, mode: &str) -> zbus::zvariant::OwnedFd {
        assert_eq!((what, mode), ("sleep:shutdown", "delay"));
        let (reader, writer) = std::io::pipe().unwrap();
        self.0.lock().unwrap().push(reader);
        std::os::fd::OwnedFd::from(writer).into()
    }
}

#[test]
fn suspend_and_resume_come_in_pairs() {
    let _alone = alone();
    let Some(_bus) = system_bus() else {
        return eprintln!("not tested: there is no dbus-daemon");
    };
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let delays = Arc::new(Mutex::new(Vec::new()));
    let login = Login(delays.clone());
    const PATH: &str = "/org/freedesktop/login1";
    let bus = runtime
        .block_on(async {
            zbus::connection::Builder::system()?
                .serve_at(PATH, login)?
                .name("org.freedesktop.login1")?
                .build()
                .await
        })
        .unwrap();
    let tell = |signal: &str, starts: bool| {
        let interface = "org.freedesktop.login1.Manager";
        let sent = bus.emit_signal(None::<()>, PATH, interface, signal, &starts);
        runtime.block_on(sent).unwrap();
    };
    // Waits until the shell lets go of the newest delay.
    let released = || {
        use std::io::Read;
        let mut delay = delays.lock().unwrap().pop().unwrap();
        delay.read_to_end(&mut Vec::new()).unwrap();
    };
    let held = || {
        for _ in 0..1000 {
            if !delays.lock().unwrap().is_empty() {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("the shell did not ask for a delay");
    };

    let running = Running::start("power", |_| {});
    for _ in 0..2 {
        held();
        tell("PrepareForSleep", true);
        tell("PrepareForSleep", true);
        // The computer only sleeps after the app knows.
        released();
        assert_eq!(running.events.try_recv().as_deref(), Ok("Suspend"));
        tell("PrepareForSleep", false);
        tell("PrepareForSleep", false);
        assert_eq!(running.next(), "Resume");
    }
    held();
    assert!(running.settle().is_empty());
    tell("PrepareForShutdown", true);
    released();
    assert_eq!(running.events.try_recv().as_deref(), Ok("end_session"));
    running.ended();
}
