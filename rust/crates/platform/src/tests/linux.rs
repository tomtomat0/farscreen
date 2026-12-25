//! What only Linux does. The parts that talk to D-Bus and X11 are tested in `bus` and `x11`
//! against servers that the tests start themselves: no test touches the session of the user.

#[path = "linux_bus.rs"]
mod bus;
#[path = "linux_input.rs"]
mod portal;
#[path = "linux_x11.rs"]
mod x11;

use super::*;
use crate::linux::firewall::Rules;
use crate::{Platform, PlatformDeps};
use farscreen_core::Lease;
use farscreen_core::testing::{FakeStore, TempFolder, settle};
use farscreen_model::{CommandOrigin, CommandType};
use std::cell::Cell;
use std::process::{Child, Stdio};

/// What the fake file dialog returns.
pub const VIDEO: &str = "/home/user/Videos/a.mp4";
const EXE: &str = "/usr/bin/farscreen";

/// The text of the autostart file.
#[derive(Default)]
struct FakeLogin {
    entry: RefCell<Option<String>>,
    fails: Cell<bool>,
}

impl LoginStore for FakeLogin {
    fn read(&self) -> io::Result<Option<String>> {
        Ok(self.entry.borrow().clone())
    }

    fn write(&self, entry: Option<&str>) -> io::Result<()> {
        if self.fails.get() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        *self.entry.borrow_mut() = entry.map(str::to_owned);
        Ok(())
    }
}

struct FakeFirewall {
    rules: RefCell<Rules>,
    reads: Cell<usize>,
}

impl FirewallReader for FakeFirewall {
    fn read(&self) -> Task<Rules> {
        self.reads.set(self.reads.get() + 1);
        Box::pin(ready(self.rules.borrow().clone()))
    }
}

struct FakeScreens {
    extra: Cell<ExtraScreen>,
    looks: Cell<usize>,
}

impl Screens for FakeScreens {
    fn extra_screen(&self) -> Task<ExtraScreen> {
        self.looks.set(self.looks.get() + 1);
        let extra = self.extra.get();
        Box::pin(async move {
            tokio::task::yield_now().await;
            extra
        })
    }
}

pub struct Env {
    pub platform: Rc<Platform>,
    pub store: Rc<FakeStore>,
    pub launcher: Rc<FakeLauncher>,
    pub power: Rc<FakePower>,
    pub sink: Arc<FakeSink>,
    pub log: Log,
    login: Rc<FakeLogin>,
    firewall: Rc<FakeFirewall>,
    screens: Rc<FakeScreens>,
    deps: farscreen_core::BaseDeps,
}

fn build(input: InputTiming, launcher: FakeLauncher, dev: bool) -> Env {
    let (deps, store, _clock) = fake_deps();
    let log = Log::default();
    let hold = {
        let log = log.clone();
        Rc::new(move || {
            log.borrow_mut().push("hold".into());
            let log = log.clone();
            Lease::new(move || log.borrow_mut().push("release".into()))
        })
    };
    let launcher = Rc::new(launcher);
    let (power, login) = (Rc::new(FakePower::default()), Rc::new(FakeLogin::default()));
    let firewall = Rc::new(FakeFirewall {
        rules: RefCell::default(),
        reads: Cell::new(0),
    });
    let screens = Rc::new(FakeScreens {
        extra: Cell::new(ExtraScreen::X11),
        looks: Cell::new(0),
    });
    let sink = Arc::new(FakeSink::default());
    let seams = Seams {
        launcher: launcher.clone(),
        power: power.clone(),
        login: login.clone(),
        picker: Rc::new(FakePicker(log.clone(), vec![PathBuf::from(VIDEO)])),
        firewall: firewall.clone(),
        screens: screens.clone(),
        sink: sink.clone(),
        exe: PathBuf::from(EXE),
        input,
    };
    let base = deps.clone();
    // fake_deps describes a development copy; `dev` decides here instead.
    let platform = Platform::with_seams(PlatformDeps { base, hold }, seams, !dev);
    Env {
        platform,
        store,
        launcher,
        power,
        sink,
        log,
        login,
        firewall,
        screens,
        deps,
    }
}

/// The service for tests that both systems share.
pub fn plain() -> Env {
    plain_with(InputTiming::default())
}

pub fn plain_with(input: InputTiming) -> Env {
    build(input, FakeLauncher::default(), false)
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn the_hint_says_where_an_extra_screen_comes_from_and_never_names_windows() {
    let e = plain();
    let p = &e.platform;
    let mut events = p.events().subscribe();
    let (a, b) = tokio::join!(p.refresh_virtual_display(), p.refresh_virtual_display());
    assert_eq!(a, b);
    assert_eq!(e.screens.looks.get(), 1, "both share one look");
    assert!(events.try_recv().is_some());
    assert!(!a.driver_installed && !a.controllable && !a.active);
    assert!(a.hint.unwrap().contains("X11"));
    p.refresh_virtual_display().await;
    assert!(events.try_recv().is_none(), "no event when nothing changed");

    e.screens.extra.set(ExtraScreen::Portal);
    let offered = p.refresh_virtual_display().await;
    assert!(offered.driver_installed && !offered.controllable);
    assert!(offered.hint.unwrap().contains("Choose “Extra screen”"));
    settle().await;
    assert!(e.deps.state.snapshot().virtual_display.driver_installed);

    for extra in [
        ExtraScreen::X11,
        ExtraScreen::Portal,
        ExtraScreen::NotOffered,
        ExtraScreen::Unknown,
    ] {
        e.screens.extra.set(extra);
        // There is nothing to switch, and the answer says what to do instead.
        let hint = p.refresh_virtual_display().await.hint.unwrap();
        assert!(!hint.contains("Windows"), "{hint}");
        for on in [true, false] {
            let error = p.set_virtual_display(on).await.unwrap_err();
            assert_eq!(error.code, ErrorCode::Unsupported);
            assert_eq!(error.message, hint);
        }
    }
}

#[test]
fn made_up_outputs_are_virtual_the_screen_of_a_virtual_machine_is_not() {
    let runtime = farscreen_core::local_runtime().unwrap();
    runtime.block_on(async {
        let p = plain().platform;
        for name in ["HEADLESS-1", "VIRTUAL1", "DUMMY0", "Extra screen"] {
            assert!(p.is_virtual_monitor_name(name), "{name}");
        }
        for name in [
            "",
            "Virtual-1",
            "HDMI-1",
            "DELL U2720Q",
            "VIRTUAL",
            "HEADLESS-",
        ] {
            assert!(!p.is_virtual_monitor_name(name), "{name}");
        }
    });
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn there_is_no_cast_panel_of_the_system() {
    let e = plain();
    let error = e.platform.open_system_cast().await.unwrap_err();
    assert_eq!(error.code, ErrorCode::Unsupported);
    assert!(!error.message.contains("Windows"), "{}", error.message);
    assert!(e.launcher.opened.borrow().is_empty());
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn the_firewall_is_read_once_a_minute_and_judged_for_each_port() {
    let e = plain();
    let p = &e.platform;
    assert!(p.check_inbound_reachable(0).await);
    assert_eq!(e.firewall.reads.get(), 0);
    assert!(p.check_inbound_reachable(4747).await, "unknown is open");
    *e.firewall.rules.borrow_mut() = Rules {
        // One zone in use, without any open port.
        firewalld: Some(vec![Default::default()]),
        ..Rules::default()
    };
    assert!(p.check_inbound_reachable(4747).await, "cached");
    tokio::time::advance(Duration::from_secs(61)).await;
    let (a, b) = tokio::join!(
        p.check_inbound_reachable(4747),
        p.check_inbound_reachable(4748)
    );
    assert!(!a && !b);
    assert_eq!(e.firewall.reads.get(), 2);

    assert_eq!(p.unread_firewall(), None);
    *e.firewall.rules.borrow_mut() = Rules {
        unread: Some("ufw"),
        ..Rules::default()
    };
    tokio::time::advance(Duration::from_secs(61)).await;
    assert!(p.check_inbound_reachable(4747).await);
    assert_eq!(p.unread_firewall(), Some("ufw"));
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn the_autostart_entry_is_written_read_and_removed() {
    let e = plain();
    let p = &e.platform;
    assert_eq!(p.login_item(), Some(false));
    p.set_login_item(true).unwrap();
    let written = e.login.entry.borrow().clone().unwrap();
    assert!(written.contains("\nExec=\"/usr/bin/farscreen\" --hidden\n"));
    assert_eq!(p.login_item(), Some(true));
    // Switched off in the settings of the desktop, and on again by us.
    let off = written.replace("enabled=true", "enabled=false");
    *e.login.entry.borrow_mut() = Some(off);
    assert_eq!(p.login_item(), None);
    p.set_login_item(true).unwrap();
    assert_eq!(p.login_item(), Some(true));
    // Another program under our name is not us.
    *e.login.entry.borrow_mut() = Some(written.replace(EXE, "/opt/farscreen"));
    assert_eq!(p.login_item(), Some(false));
    p.set_login_item(false).unwrap();
    assert_eq!(*e.login.entry.borrow(), None);
    e.login.fails.set(true);
    let error = p.set_login_item(true).unwrap_err();
    assert_eq!(error.code, ErrorCode::Internal);
    assert!(!error.message.contains("Windows"));
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_development_copy_leaves_the_autostart_entry_alone() {
    let e = build(InputTiming::default(), FakeLauncher::default(), true);
    *e.login.entry.borrow_mut() = Some("untouched".into());
    assert_eq!(e.platform.login_item(), Some(false));
    let refused = e.platform.set_login_item(false).unwrap_err();
    assert_eq!(refused.code, ErrorCode::Unsupported);
    assert_eq!(e.login.entry.borrow().as_deref(), Some("untouched"));
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_link_that_does_not_open_gives_a_plain_error() {
    let launcher = FakeLauncher {
        failing: vec!["https://ffmpeg.org/".into()],
        ..FakeLauncher::default()
    };
    let e = build(InputTiming::default(), launcher, false);
    let error = e
        .platform
        .open_url("https://ffmpeg.org/")
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Internal);
    assert!(!error.message.contains("Windows"), "{}", error.message);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn the_commands_are_registered_and_remote_input_is_routed() {
    let e = plain();
    e.store.change(|s| s.remote_input_enabled = true);
    let bus = &e.deps.bus;
    let run = |command, origin| bus.execute(command, origin);
    assert!(
        run(Command::VirtualDisplayRefresh, CommandOrigin::Panel)
            .await
            .ok
    );
    for command in [Command::VirtualDisplayEnable, Command::AppOpenSystemCast] {
        let result = run(command, CommandOrigin::Panel).await;
        assert_eq!(result.error_code, Some(ErrorCode::Unsupported));
    }
    assert!(run(key(RemoteKey::Enter), CommandOrigin::Remote).await.ok);
    let types = [CommandType::VirtualDisplayDisable, CommandType::InputKey];
    assert!(bus.unhandled().iter().all(|t| !types.contains(t)));
    drop(e.platform.close());
    drop(e.platform.close());
}

#[tokio::test(flavor = "local")]
async fn input_the_desktop_does_not_take_is_reported_once() {
    let (input, sink, deps) = input(quick(10_000, 10_000, 40.0));
    *sink.limit.lock().unwrap() = Some(0);
    input.handle(&key(RemoteKey::Enter));
    input.handle(&key(RemoteKey::Escape));
    until("both keys", || sink.steps().len() == 4).await;
    until("the notice", || !deps.notices.list().is_empty()).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let notices = deps.notices.list();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].text, crate::input::BLOCKED);
    assert!(!notices[0].text.contains("Windows"));
    drop(input.close());
}

// ---- servers of our own -------------------------------------------------------------------------

/// A program that a test started; ends with it.
struct Server(Child);

impl Server {
    /// Starts `command` and returns the first line it prints.
    fn start(mut command: std::process::Command) -> (Self, String) {
        use std::io::BufRead;
        let name = command.get_program().to_string_lossy().into_owned();
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap_or_else(|e| panic!("these tests need {name}: {e}"));
        let output = child.stdout.take().unwrap();
        let server = Self(child);
        let mut line = String::new();
        std::io::BufReader::new(output)
            .read_line(&mut line)
            .unwrap();
        assert!(!line.trim().is_empty(), "{name} did not start");
        (server, line.trim().to_owned())
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A message bus that only this test knows. It starts no services but those of `can_start`.
struct PrivateBus {
    _server: Server,
    folder: TempFolder,
    address: String,
}

impl PrivateBus {
    fn start() -> Self {
        let folder = TempFolder::new();
        std::fs::create_dir(folder.path().join("services")).unwrap();
        let config = folder.path().join("bus.conf");
        let text = BUS_CONFIG.replace("FOLDER", folder.path().to_str().unwrap());
        std::fs::write(&config, text).unwrap();
        let mut command = std::process::Command::new("dbus-daemon");
        command.args(["--nofork", "--nosyslog", "--print-address=1"]);
        command.arg("--config-file").arg(config);
        let (server, address) = Server::start(command);
        Self {
            _server: server,
            folder,
            address,
        }
    }

    /// From now on this file appears when somebody has the service `name` started.
    async fn can_start(&self, name: &str) -> PathBuf {
        let started = self.folder.path().join(format!("{name}.started"));
        let service = format!(
            "[D-BUS Service]\nName={name}\nExec=/usr/bin/touch {}\n",
            started.display()
        );
        let folder = self.folder.path().join("services");
        std::fs::write(folder.join(format!("{name}.service")), service).unwrap();
        let bus = self.connect().await;
        let daemon = zbus::fdo::DBusProxy::new(&bus).await.unwrap();
        daemon.reload_config().await.unwrap();
        started
    }

    fn bus(&self) -> crate::linux::bus::Bus {
        crate::linux::bus::Bus::At(self.address.clone())
    }

    async fn connect(&self) -> zbus::Connection {
        self.bus().connect().await.unwrap()
    }
}

const BUS_CONFIG: &str = r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>unix:tmpdir=FOLDER</listen>
  <servicedir>FOLDER/services</servicedir>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
"#;
