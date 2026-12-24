//! A desktop of its own for copies with the real shell: an X server without a screen, and on request
//! a bus where the test plays logind. Nothing of the desktop of whoever runs the tests is touched.

use std::io::{BufRead, BufReader, Read};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use farscreen_core::testing::TempFolder;
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    AtomEnum, ChangeWindowAttributesAux, ClientMessageEvent, ConnectionExt, EventMask,
    KEY_PRESS_EVENT, KEY_RELEASE_EVENT, MapState,
};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;

/// A program that ends with the test.
struct Helper(Child);

impl Helper {
    fn start(command: &mut Command) -> std::io::Result<Self> {
        // SAFETY: only a system call between fork and exec.
        unsafe {
            command.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                Ok(())
            })
        };
        command.spawn().map(Self)
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The X server, and the folder of the user session.
pub struct Desktop {
    server: Option<Helper>,
    pub display: String,
    folder: TempFolder,
}

impl Desktop {
    /// `None` where Xvfb is not installed; then nothing is tested.
    pub fn start() -> Option<Self> {
        let mut command = Command::new("Xvfb");
        command
            .args(["-displayfd", "1", "-screen", "0", "1280x900x24"])
            .args(["-nolisten", "tcp", "-noreset"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let Ok(mut server) = Helper::start(&mut command) else {
            eprintln!("not tested: there is no Xvfb");
            return None;
        };
        let mut number = String::new();
        let said = server.0.stdout.take().expect("stdout is piped");
        BufReader::new(said)
            .read_line(&mut number)
            .expect("the server says its number");
        Some(Self {
            server: Some(server),
            display: format!(":{}", number.trim()),
            folder: TempFolder::new(),
        })
    }

    /// What a copy needs to run here. There is no bus unless the test starts one.
    pub fn environment(&self, command: &mut Command) {
        let nowhere = "unix:path=/nonexistent";
        command
            .env("DISPLAY", &self.display)
            .env("XDG_RUNTIME_DIR", self.folder.path())
            .env("DBUS_SESSION_BUS_ADDRESS", nowhere)
            .env("DBUS_SYSTEM_BUS_ADDRESS", self.system_bus())
            .env("PULSE_SERVER", "unix:/nonexistent")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("XDG_SESSION_TYPE");
    }

    /// The X server answers nobody any more.
    pub fn stop_display(&self) {
        signal(&self.server.as_ref().expect("it runs").0, libc::SIGSTOP);
    }

    /// The X server ends, as when it crashes or the user is signed out by force.
    pub fn end_display(&mut self) {
        self.server = None;
    }

    /// Whether the copy of this name listens for a second one.
    pub fn listens(&self, instance: &str) -> bool {
        self.folder.path().join(format!("{instance}.sock")).exists()
    }

    /// Listens for the ends of program starts, which end the busy pointer.
    pub fn starts(&self) -> Starts {
        let (x, screen) = RustConnection::connect(Some(&self.display)).unwrap();
        let root = x.setup().roots[screen].root;
        let change = ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE);
        let asked = x.change_window_attributes(root, &change).unwrap();
        asked.check().unwrap();
        Starts(x)
    }

    fn system_bus(&self) -> String {
        format!("unix:path={}", self.socket().display())
    }

    fn socket(&self) -> PathBuf {
        self.folder.path().join("system")
    }

    /// Whether a window of this process is on the screen.
    pub fn shows_window(&self, pid: u32) -> bool {
        window_and_focus(Some(&self.display), pid).0
    }

    /// The panel, when it is on the screen. What says that Farscreen goes on is far lower.
    pub fn panel(&self, pid: u32) -> Option<u32> {
        let (x, screen) = RustConnection::connect(Some(&self.display)).unwrap();
        let high = |window: &u32| {
            let asked = x.get_geometry(*window).ok();
            let answer = asked.and_then(|asked| asked.reply().ok());
            answer.is_some_and(|answer| answer.height > 500)
        };
        let all = windows_of(&x, x.setup().roots[screen].root, pid);
        all.into_iter().find(high)
    }

    /// Offers the focus to a window of this process, as a window manager does, and presses Escape.
    pub fn press_escape(&self, pid: u32, window: u32) {
        let (x, screen) = RustConnection::connect(Some(&self.display)).unwrap();
        let root = x.setup().roots[screen].root;
        let atom = |name: &[u8]| {
            let atom = x.intern_atom(false, name).unwrap();
            atom.reply().unwrap().atom
        };
        let take = [atom(b"WM_TAKE_FOCUS"), x11rb::CURRENT_TIME, 0, 0, 0];
        let ask = ClientMessageEvent::new(32, window, atom(b"WM_PROTOCOLS"), take);
        let sent = x.send_event(false, window, EventMask::NO_EVENT, ask);
        sent.unwrap().check().unwrap();
        wait_until("the focus", || window_and_focus(Some(&self.display), pid).1);
        let (first, last) = (x.setup().min_keycode, x.setup().max_keycode);
        let keys = x.get_keyboard_mapping(first, last - first + 1).unwrap();
        let keys = keys.reply().unwrap();
        let mut rows = keys.keysyms.chunks(keys.keysyms_per_keycode.into());
        let at = rows.position(|row| row[0] == 0xff1b).expect("Escape");
        // GTK hears of the focus before the key.
        std::thread::sleep(Duration::from_millis(100));
        for kind in [KEY_PRESS_EVENT, KEY_RELEASE_EVENT] {
            let key = first + u8::try_from(at).unwrap();
            let sent = x.xtest_fake_input(kind, key, 0, root, 0, 0, 0).unwrap();
            sent.check().unwrap();
        }
    }
}

/// A Wayland compositor that shows nothing, with the folder of the user session.
pub struct Compositor {
    server: Option<Helper>,
    socket: String,
    folder: TempFolder,
}

impl Compositor {
    /// `None` where sway is not installed or does not run; then nothing is tested.
    pub fn start() -> Option<Self> {
        let folder = TempFolder::new();
        let config = folder.path().join("config");
        std::fs::write(&config, "xwayland disable\n").unwrap();
        let mut command = Command::new("sway");
        command
            .arg("--config")
            .arg(config)
            .env("WLR_BACKENDS", "headless")
            .env("WLR_RENDERER", "pixman")
            .env("WLR_LIBINPUT_NO_DEVICES", "1")
            .env("XDG_RUNTIME_DIR", folder.path())
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DISPLAY")
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let Ok(mut server) = Helper::start(&mut command) else {
            eprintln!("not tested: there is no sway");
            return None;
        };
        let socket = || {
            let names = std::fs::read_dir(folder.path()).unwrap().flatten();
            let mut names = names.map(|entry| entry.file_name().into_string().unwrap());
            names.find(|name| name.starts_with("wayland-") && !name.ends_with(".lock"))
        };
        let end = Instant::now() + Duration::from_secs(10);
        while socket().is_none() {
            if Instant::now() > end || server.0.try_wait().unwrap().is_some() {
                eprintln!("not tested: sway does not run here");
                return None;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Some(Self {
            socket: socket()?,
            server: Some(server),
            folder,
        })
    }

    /// See [`Desktop::environment`].
    pub fn environment(&self, command: &mut Command) {
        let nowhere = "unix:path=/nonexistent";
        command
            .env("WAYLAND_DISPLAY", &self.socket)
            .env("XDG_SESSION_TYPE", "wayland")
            .env("XDG_RUNTIME_DIR", self.folder.path())
            .env("DBUS_SESSION_BUS_ADDRESS", nowhere)
            .env("DBUS_SYSTEM_BUS_ADDRESS", nowhere)
            .env("PULSE_SERVER", "unix:/nonexistent")
            .env_remove("DISPLAY");
    }

    /// It answers nobody any more.
    pub fn stop(&self) {
        signal(&self.server.as_ref().expect("it runs").0, libc::SIGSTOP);
    }

    /// It crashes.
    pub fn end(&mut self) {
        self.server = None;
    }

    /// The connections of a process to it, the oldest one first. They can be ended one by one, which is
    /// what the order in which the kernel closes them at a crash looks like from there.
    pub fn connections(&self, pid: u32) -> Vec<UnixStream> {
        let all = std::fs::read_dir(format!("/proc/{pid}/fd")).unwrap();
        let mut numbers: Vec<i32> = all
            .flatten()
            .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
            .collect();
        numbers.sort_unstable();
        // SAFETY: plain calls. What they return belongs to nobody else yet.
        let process = unsafe {
            let process = libc::syscall(libc::SYS_pidfd_open, pid, 0);
            assert!(process >= 0, "{}", std::io::Error::last_os_error());
            OwnedFd::from_raw_fd(process as i32)
        };
        let wanted = self.folder.path().join(&self.socket);
        let copy = |number: &i32| {
            // SAFETY: as above.
            let copy = unsafe {
                let copy = libc::syscall(libc::SYS_pidfd_getfd, process.as_raw_fd(), *number, 0);
                (copy >= 0).then(|| OwnedFd::from_raw_fd(copy as i32))?
            };
            let stream = UnixStream::from(copy);
            let peer = stream.peer_addr().ok()?;
            (peer.as_pathname() == Some(&wanted)).then_some(stream)
        };
        numbers.iter().filter_map(copy).collect()
    }
}

pub struct Starts(RustConnection);

impl Starts {
    /// What was said since the last look, in pieces of 20 bytes.
    pub fn text(&self) -> String {
        let events = std::iter::from_fn(|| self.0.poll_for_event().unwrap());
        let mut text = Vec::new();
        for event in events {
            if let Event::ClientMessage(message) = event
                && message.format == 8
            {
                text.extend(message.data.as_data8());
            }
        }
        String::from_utf8_lossy(&text).replace('\0', "")
    }
}

fn pid_atom(x: &RustConnection) -> u32 {
    let atom = x.intern_atom(false, b"_NET_WM_PID").unwrap();
    atom.reply().unwrap().atom
}

fn is_of(x: &RustConnection, window: u32, atom: u32, pid: u32) -> bool {
    let asked = x.get_property(false, window, atom, AtomEnum::CARDINAL, 0, 1);
    let answer = asked.ok().and_then(|asked| asked.reply().ok());
    answer.and_then(|answer| answer.value32()?.next()) == Some(pid)
}

/// The windows of a process that are on the screen.
fn windows_of(x: &RustConnection, root: u32, pid: u32) -> Vec<u32> {
    let atom = pid_atom(x);
    let children = |window: u32| {
        let tree = x.query_tree(window).ok().and_then(|t| t.reply().ok());
        tree.map(|tree| tree.children).unwrap_or_default()
    };
    let visible = |window: u32| {
        let asked = x.get_window_attributes(window).ok();
        let answer = asked.and_then(|asked| asked.reply().ok());
        answer.is_some_and(|answer| answer.map_state == MapState::VIEWABLE)
    };
    // A window manager puts them into frames.
    let mut all = children(root);
    let framed: Vec<u32> = all.iter().flat_map(|w| children(*w)).collect();
    all.extend(framed);
    all.retain(|w| is_of(x, *w, atom, pid) && visible(*w));
    all
}

/// Whether a process has a window on the screen, and whether one of its windows has the focus.
pub fn window_and_focus(display: Option<&str>, pid: u32) -> (bool, bool) {
    let (x, screen) = RustConnection::connect(display).expect("the X server answers");
    let root = x.setup().roots[screen].root;
    let atom = pid_atom(&x);
    let mut at = x.get_input_focus().unwrap().reply().unwrap().focus;
    let mut focused = false;
    // GTK has the focus in a window inside the one it is about.
    while at > 1 && at != root && !focused {
        focused = is_of(&x, at, atom, pid);
        let tree = x.query_tree(at).ok().and_then(|t| t.reply().ok());
        at = tree.map_or(0, |tree| tree.parent);
    }
    (!windows_of(&x, root, pid).is_empty(), focused)
}

/// Where the pointer is on the display of the tests.
pub fn pointer() -> (i32, i32) {
    let (x, screen) = RustConnection::connect(None).expect("the X server answers");
    let root = x.setup().roots[screen].root;
    let at = x.query_pointer(root).unwrap().reply().unwrap();
    (at.root_x.into(), at.root_y.into())
}

pub fn move_pointer(to_x: i16, to_y: i16) {
    let (x, screen) = RustConnection::connect(None).expect("the X server answers");
    let root = x.setup().roots[screen].root;
    x.warp_pointer(x11rb::NONE, root, 0, 0, 0, 0, to_x, to_y)
        .unwrap()
        .check()
        .unwrap();
}

/// What logind does with programs that want to be told before the computer sleeps.
struct Manager(Arc<Mutex<Vec<std::io::PipeReader>>>);

#[zbus::interface(name = "org.freedesktop.login1.Manager")]
impl Manager {
    fn inhibit(&self, _what: &str, _who: &str, _why: &str, mode: &str) -> zbus::zvariant::OwnedFd {
        let (reader, writer) = std::io::pipe().expect("a pipe");
        // Keep-awake asks for another kind.
        if mode == "delay" {
            self.0.lock().unwrap().push(reader);
        }
        std::os::fd::OwnedFd::from(writer).into()
    }
}

/// logind on a bus of the desktop's own.
pub struct Login {
    runtime: tokio::runtime::Runtime,
    bus: zbus::Connection,
    delays: Arc<Mutex<Vec<std::io::PipeReader>>>,
    _daemon: Helper,
}

const LOGIN_PATH: &str = "/org/freedesktop/login1";

impl Login {
    /// `None` where there is no dbus-daemon. To be started before the copy.
    pub fn start(desktop: &Desktop) -> Option<Self> {
        let config = desktop.folder.path().join("bus.conf");
        let address = desktop.system_bus();
        let text = format!(
            r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
             "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
            <busconfig><type>session</type><listen>{address}</listen><auth>EXTERNAL</auth>
            <policy context="default"><allow send_destination="*" eavesdrop="true"/>
            <allow eavesdrop="true"/><allow own="*"/></policy></busconfig>"#
        );
        std::fs::write(&config, text).unwrap();
        let mut command = Command::new("dbus-daemon");
        command
            .arg(format!("--config-file={}", config.display()))
            .arg("--nofork")
            .stderr(Stdio::null());
        let Ok(daemon) = Helper::start(&mut command) else {
            eprintln!("not tested: there is no dbus-daemon");
            return None;
        };
        wait_until("the bus", || desktop.socket().exists());
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let delays = Arc::new(Mutex::new(Vec::new()));
        let manager = Manager(delays.clone());
        let bus = runtime.block_on(async {
            zbus::connection::Builder::address(address.as_str())?
                .serve_at(LOGIN_PATH, manager)?
                .name("org.freedesktop.login1")?
                .build()
                .await
        });
        Some(Self {
            runtime,
            bus: bus.expect("a place on the bus"),
            delays,
            _daemon: daemon,
        })
    }

    pub fn tell(&self, signal: &str, starts: bool) {
        let interface = "org.freedesktop.login1.Manager";
        let to = None::<()>;
        let sent = (self.bus).emit_signal(to, LOGIN_PATH, interface, signal, &starts);
        self.runtime.block_on(sent).unwrap();
    }

    /// Tells that the computer goes to sleep, or shuts down, and waits until the copy has let go of
    /// its delay. Returns how long that took.
    pub fn goes_down(&self, signal: &str) -> Duration {
        let held = || !self.delays.lock().unwrap().is_empty();
        wait_until("the delay", held);
        let mut delay = self.delays.lock().unwrap().pop().unwrap();
        let told = Instant::now();
        self.tell(signal, true);
        delay.read_to_end(&mut Vec::new()).unwrap();
        told.elapsed()
    }
}

/// Fails after ten seconds.
pub fn wait_until(what: &str, mut ok: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
    while !ok() {
        assert!(Instant::now() < end, "{what} is not there");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Sends a signal to a copy.
pub fn signal(child: &Child, signal: i32) {
    // SAFETY: the child was not waited for, so the number is still its own.
    assert_eq!(unsafe { libc::kill(child.id() as i32, signal) }, 0);
}

/// Whether `folder` and everything in it belongs to its owner alone, or lies in a folder that does.
pub fn is_private(folder: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(folder).is_ok_and(|m| m.permissions().mode() & 0o077 == 0)
}
