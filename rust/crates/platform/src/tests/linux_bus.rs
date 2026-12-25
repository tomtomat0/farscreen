//! The D-Bus parts against services of our own on a bus of our own.

use super::*;
use crate::linux::awake::Inhibitors;
use crate::linux::bus::end_session;
use crate::linux::firewall::Reader;
use crate::linux::open::XdgOpen;
use crate::linux::picker::PortalDialog;
use crate::linux::screens::ScreenPortal;
use std::collections::HashMap;
use std::io::Read;
use std::os::fd::OwnedFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use zbus::message::Header;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};
use zbus::{Connection, fdo, interface};

pub const PORTAL: &str = "org.freedesktop.portal.Desktop";
pub const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";

pub type Calls = Arc<Mutex<Vec<String>>>;
pub type Options = HashMap<String, OwnedValue>;

pub fn calls(calls: &Calls) -> Vec<String> {
    calls.lock().unwrap().clone()
}

fn note(calls: &Calls, text: impl Into<String>) {
    calls.lock().unwrap().push(text.into());
}

// ---- staying awake ------------------------------------------------------------------------------

struct Logind {
    calls: Calls,
    refuse_sleep: bool,
    locks: Arc<Mutex<Vec<UnixStream>>>,
}

#[interface(name = "org.freedesktop.login1.Manager")]
impl Logind {
    fn inhibit(
        &self,
        what: &str,
        who: &str,
        _why: &str,
        mode: &str,
    ) -> fdo::Result<zbus::zvariant::OwnedFd> {
        note(&self.calls, format!("inhibit {what} {who} {mode}"));
        if self.refuse_sleep && what.contains("sleep") {
            return Err(fdo::Error::AccessDenied("no".into()));
        }
        let (ours, theirs) = UnixStream::pair().unwrap();
        ours.set_nonblocking(true).unwrap();
        self.locks.lock().unwrap().push(ours);
        Ok(OwnedFd::from(theirs).into())
    }
}

/// Whether the other end of a lock is open.
fn is_held(lock: &mut UnixStream) -> bool {
    match lock.read(&mut [0]) {
        Ok(n) => n != 0,
        Err(e) => e.kind() == io::ErrorKind::WouldBlock,
    }
}

struct Saver(Calls);

#[interface(name = "org.freedesktop.ScreenSaver")]
impl Saver {
    fn inhibit(&self, who: &str, _why: &str) -> u32 {
        note(&self.0, format!("screen {who}"));
        77
    }

    #[zbus(name = "UnInhibit")]
    fn un_inhibit(&self, cookie: u32) {
        note(&self.0, format!("screen off {cookie}"));
    }
}

struct Gnome(Calls);

#[interface(name = "org.gnome.SessionManager")]
impl Gnome {
    fn inhibit(&self, who: &str, _xid: u32, _why: &str, flags: u32) -> u32 {
        note(&self.0, format!("gnome {who} {flags}"));
        5
    }

    fn uninhibit(&self, cookie: u32) {
        note(&self.0, format!("gnome off {cookie}"));
    }
}

/// logind, and what else a test adds, on a private bus.
async fn awake(refuse_sleep: bool) -> (PrivateBus, Connection, Calls, Arc<Mutex<Vec<UnixStream>>>) {
    let bus = PrivateBus::start();
    let services = bus.connect().await;
    let (calls, locks) = (Calls::default(), Arc::default());
    let logind = Logind {
        calls: calls.clone(),
        refuse_sleep,
        locks: Arc::clone(&locks),
    };
    let server = services.object_server();
    server.at("/org/freedesktop/login1", logind).await.unwrap();
    services
        .request_name("org.freedesktop.login1")
        .await
        .unwrap();
    (bus, services, calls, locks)
}

fn inhibitors(bus: &PrivateBus) -> Inhibitors {
    Inhibitors {
        session: bus.bus(),
        system: bus.bus(),
        x11: None,
        notices: Rc::default(),
    }
}

#[tokio::test(flavor = "local")]
async fn the_computer_and_the_screen_stay_awake_until_the_request_is_dropped() {
    let (bus, services, log, locks) = awake(false).await;
    let server = services.object_server();
    let path = "/org/freedesktop/ScreenSaver";
    server.at(path, Saver(log.clone())).await.unwrap();
    let name = "org.freedesktop.ScreenSaver";
    services.request_name(name).await.unwrap();

    let power = inhibitors(&bus);
    let request = power.request(true).unwrap();
    until("both", || calls(&log).len() == 2).await;
    let mut seen = calls(&log);
    seen.sort();
    assert_eq!(
        seen,
        ["inhibit idle:sleep Farscreen block", "screen Farscreen"]
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(is_held(&mut locks.lock().unwrap()[0]));
    drop(request);
    until("the lock to go", || !is_held(&mut locks.lock().unwrap()[0])).await;
    until("the cookie", || {
        calls(&log).contains(&"screen off 77".into())
    })
    .await;

    // Without the screen only logind is asked.
    let request = power.request(false).unwrap();
    until("the lock", || locks.lock().unwrap().len() == 2).await;
    assert_eq!(calls(&log).len(), 4);
    // Dropped before everything was there: nothing stays.
    let hasty = power.request(true).unwrap();
    drop(hasty);
    drop(request);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut locks = locks.lock().unwrap();
    assert!(locks.iter_mut().all(|lock| !is_held(lock)));
}

/// When the desktop ends, its services go before Farscreen does, and one that begins anew would be in the
/// way of that.
#[tokio::test(flavor = "local")]
async fn nothing_is_started_again_to_say_goodbye() {
    let (bus, services, log, _locks) = awake(false).await;
    let path = "/org/freedesktop/ScreenSaver";
    let server = services.object_server();
    server.at(path, Saver(log.clone())).await.unwrap();
    let name = "org.freedesktop.ScreenSaver";
    services.request_name(name).await.unwrap();
    let request = inhibitors(&bus).request(true).unwrap();
    until("both", || calls(&log).len() == 2).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let saver = bus.can_start(name).await;
    services.release_name(name).await.unwrap();
    drop(request);
    let portal = bus.can_start(PORTAL).await;
    let session = format!("{PORTAL_PATH}/session/1_2/some");
    let closed = end_session(&services, &session).await;
    assert!(closed.is_err(), "there is no portal");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!saver.exists(), "to give the cookie back");
    assert!(!portal.exists(), "to end the session");

    // With a portal the session does end.
    let ends = Closes(log.clone());
    server.at(session.as_str(), ends).await.unwrap();
    services.request_name(PORTAL).await.unwrap();
    end_session(&bus.connect().await, &session).await.unwrap();
    assert!(calls(&log).contains(&"session closed".into()));
}

struct Closes(Calls);

#[interface(name = "org.freedesktop.portal.Session")]
impl Closes {
    fn close(&self) {
        note(&self.0, "session closed");
    }
}

#[tokio::test(flavor = "local")]
async fn staying_awake_falls_back_to_less_and_to_gnome() {
    let (bus, services, log, _locks) = awake(true).await;
    let server = services.object_server();
    let path = "/org/gnome/SessionManager";
    server.at(path, Gnome(log.clone())).await.unwrap();
    let name = "org.gnome.SessionManager";
    services.request_name(name).await.unwrap();
    let request = inhibitors(&bus).request(true).unwrap();
    until("all", || calls(&log).len() == 3).await;
    let mut seen = calls(&log);
    seen.sort();
    assert_eq!(
        seen,
        [
            "gnome Farscreen 8",
            "inhibit idle Farscreen block",
            "inhibit idle:sleep Farscreen block"
        ]
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    drop(request);
    until("the cookie", || calls(&log).contains(&"gnome off 5".into())).await;
}

#[tokio::test(flavor = "local")]
async fn a_computer_without_any_of_the_services_goes_on() {
    let bus = PrivateBus::start();
    let power = inhibitors(&bus);
    let (deps, _store, _clock) = fake_deps();
    power.report_to(deps.notices.clone());
    let said = || deps.notices.list().len();
    // For sound and files the screen may go off.
    drop(power.request(false).unwrap());
    let request = power.request(true).unwrap();
    until("the notice", || said() == 1).await;
    drop(request);
    deps.notices.dismiss(&deps.notices.list()[0].id);
    let request = power.request(true).unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(said(), 0, "once is enough");
    drop(request);
    // And without a bus at all.
    let nowhere = || crate::linux::bus::Bus::At("unix:path=/nonexistent/bus".into());
    let power = Inhibitors {
        session: nowhere(),
        system: nowhere(),
        x11: Some(Some(":4999".into())),
        notices: Rc::default(),
    };
    drop(power.request(true).unwrap());
    let started = std::time::Instant::now();
    let screens = ScreenPortal {
        wayland: true,
        bus: nowhere(),
    };
    assert_eq!(screens.extra_screen().await, ExtraScreen::Unknown);
    let error = PortalDialog(nowhere()).pick(None).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::Unsupported);
    assert!(started.elapsed() < Duration::from_secs(5));
}

// ---- the portal ---------------------------------------------------------------------------------

/// The path of the request that a call with these options makes.
pub fn request_path(header: &Header<'_>, options: &Options) -> OwnedObjectPath {
    let sender = header.sender().unwrap().trim_start_matches(':');
    let sender = sender.replace('.', "_");
    let token = <&str>::try_from(&options["handle_token"]).unwrap();
    let path = format!("{PORTAL_PATH}/request/{sender}/{token}");
    path.try_into().unwrap()
}

/// Sends the answer of a request, after the call itself has returned.
pub fn answer(
    bus: &Connection,
    path: &OwnedObjectPath,
    code: u32,
    results: HashMap<&'static str, Value<'static>>,
) {
    let (bus, path) = (bus.clone(), path.clone());
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        let interface = "org.freedesktop.portal.Request";
        bus.emit_signal(None::<&str>, path, interface, "Response", &(code, results))
            .await
            .unwrap();
    });
}

struct Screencast(u32);

#[interface(name = "org.freedesktop.portal.ScreenCast")]
impl Screencast {
    #[zbus(property)]
    fn available_source_types(&self) -> u32 {
        self.0
    }

    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        5
    }
}

#[tokio::test(flavor = "local")]
async fn an_extra_screen_is_offered_where_the_portal_has_virtual_sources() {
    let bus = PrivateBus::start();
    let look = async |wayland| {
        let bus = bus.bus();
        ScreenPortal { wayland, bus }.extra_screen().await
    };
    assert_eq!(look(false).await, ExtraScreen::X11);
    assert_eq!(look(true).await, ExtraScreen::Unknown, "no portal");
    let services = bus.connect().await;
    services.request_name(PORTAL).await.unwrap();
    assert_eq!(look(true).await, ExtraScreen::Unknown, "no ScreenCast");
    let server = services.object_server();
    server.at(PORTAL_PATH, Screencast(7)).await.unwrap();
    assert_eq!(look(true).await, ExtraScreen::Portal);
    server.remove::<Screencast, _>(PORTAL_PATH).await.unwrap();
    server.at(PORTAL_PATH, Screencast(3)).await.unwrap();
    assert_eq!(look(true).await, ExtraScreen::NotOffered);
}

/// What the user does in the file dialog.
#[derive(Clone, Copy)]
enum User {
    Picks,
    PicksRemote,
    Cancels,
    Waits,
}

struct Chooser {
    calls: Calls,
    user: Arc<Mutex<User>>,
}

#[interface(name = "org.freedesktop.portal.FileChooser")]
impl Chooser {
    async fn open_file(
        &self,
        parent: &str,
        title: &str,
        options: Options,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] bus: &Connection,
    ) -> OwnedObjectPath {
        let path = request_path(&header, &options);
        let multiple = bool::try_from(&options["multiple"]).unwrap();
        type Filters = Vec<(String, Vec<(u32, String)>)>;
        let filters = Filters::try_from(options["filters"].try_clone().unwrap()).unwrap();
        let names: Vec<&str> = filters.iter().map(|f| f.0.as_str()).collect();
        assert_eq!(
            names,
            [
                "Video, music and pictures",
                "Video",
                "Music",
                "Pictures",
                "All files"
            ]
        );
        assert_eq!(filters[1].1[0], (0, "*.[mM][pP]4".into()));
        assert_eq!(filters[0].1.len(), 15 + 12 + 7);
        note(&self.calls, format!("{title}|{parent}|{multiple}"));
        let uris = |uris: &[&str]| {
            let uris: Vec<String> = uris.iter().map(|u| (*u).to_owned()).collect();
            HashMap::from([("uris", Value::from(uris))])
        };
        match *self.user.lock().unwrap() {
            User::Picks => {
                let both = uris(&["file:///home/a%20b.mp4", "file:///x/%C3%A4.png"]);
                answer(bus, &path, 0, both);
            }
            User::PicksRemote => answer(bus, &path, 0, uris(&["smb://nas/a.mp4"])),
            User::Cancels => answer(bus, &path, 1, HashMap::new()),
            User::Waits => {}
        }
        path
    }

    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        4
    }
}

#[tokio::test(flavor = "local")]
async fn the_file_dialog_of_the_portal_returns_paths_and_belongs_to_our_window() {
    let bus = PrivateBus::start();
    let dialog = PortalDialog(bus.bus());
    let missing = dialog.pick(None).await.unwrap_err();
    assert_eq!(missing.code, ErrorCode::Unsupported);
    assert!(missing.message.contains("xdg-desktop-portal"));

    let services = bus.connect().await;
    let log = Calls::default();
    let user = Arc::new(Mutex::new(User::Picks));
    let chooser = Chooser {
        calls: log.clone(),
        user: user.clone(),
    };
    let server = services.object_server();
    server.at(PORTAL_PATH, chooser).await.unwrap();
    services.request_name(PORTAL).await.unwrap();
    let picked = dialog.pick(Some(0x2a0_0007)).await.unwrap();
    assert_eq!(
        picked,
        [PathBuf::from("/home/a b.mp4"), PathBuf::from("/x/ä.png")]
    );
    assert_eq!(calls(&log), ["Choose files to send|x11:2a00007|true"]);

    *user.lock().unwrap() = User::Cancels;
    assert!(dialog.pick(None).await.unwrap().is_empty());
    assert_eq!(calls(&log)[1], "Choose files to send||true");

    *user.lock().unwrap() = User::PicksRemote;
    let remote = dialog.pick(None).await.unwrap_err();
    assert_eq!(remote.code, ErrorCode::Unsupported);

    // The portal crashes while the dialog is open: nobody would ever answer.
    *user.lock().unwrap() = User::Waits;
    let waiting = tokio::task::spawn_local(dialog.pick(None));
    until("the dialog", || calls(&log).len() == 4).await;
    assert!(!waiting.is_finished());
    services.release_name(PORTAL).await.unwrap();
    let broken = waiting.await.unwrap().unwrap_err();
    assert_eq!(broken.code, ErrorCode::Internal);
}

// ---- links --------------------------------------------------------------------------------------

struct OpenUri(Calls);

#[interface(name = "org.freedesktop.portal.OpenURI")]
impl OpenUri {
    #[zbus(name = "OpenURI")]
    fn open_uri(&self, parent: &str, uri: &str, _options: Options) -> OwnedObjectPath {
        note(&self.0, format!("{parent}|{uri}"));
        format!("{PORTAL_PATH}/request/x/y").try_into().unwrap()
    }
}

/// A script in place of `xdg-open`.
fn script(folder: &TempFolder, text: &str) -> PathBuf {
    let path = folder.path().join(format!("open-{}", text.len()));
    std::fs::write(&path, format!("#!/bin/sh\n{text}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[tokio::test(flavor = "local")]
async fn links_go_to_xdg_open_as_one_argument_and_to_the_portal_when_it_fails() {
    let bus = PrivateBus::start();
    let folder = TempFolder::new();
    let seen = folder.path().join("seen");
    let link = "https://example.org/?a=1&b=$(id);c d";
    let good = script(
        &folder,
        &format!("printf '%s|%s' \"$#\" \"$1\" > '{}'", seen.display()),
    );
    let open = async |program: PathBuf| {
        let launcher = XdgOpen::new(program, bus.bus());
        launcher.open(link.to_owned()).await
    };
    open(good).await.unwrap();
    assert_eq!(std::fs::read_to_string(&seen).unwrap(), format!("1|{link}"));

    let bad = script(&folder, "exit 3");
    let error = open(bad.clone()).await.unwrap_err();
    assert!(error.to_string().contains("exit status: 3"), "{error}");
    assert!(open(folder.path().join("missing")).await.is_err());

    let services = bus.connect().await;
    let log = Calls::default();
    let server = services.object_server();
    server.at(PORTAL_PATH, OpenUri(log.clone())).await.unwrap();
    services.request_name(PORTAL).await.unwrap();
    open(bad).await.unwrap();
    assert_eq!(calls(&log), [format!("|{link}")]);
}

#[tokio::test(flavor = "local")]
async fn a_browser_that_stays_in_the_foreground_counts_as_open_and_is_collected_at_its_end() {
    let folder = TempFolder::new();
    let pid = folder.path().join("pid");
    let slow = script(
        &folder,
        &format!("echo $$ > '{}'; exec sleep 5", pid.display()),
    );
    let nowhere = crate::linux::bus::Bus::At("unix:path=/nonexistent/bus".into());
    let started = std::time::Instant::now();
    XdgOpen::new(slow, nowhere)
        .open("https://example.org/".into())
        .await
        .unwrap();
    assert!(started.elapsed() < Duration::from_millis(4900));
    let pid = std::fs::read_to_string(pid).unwrap();
    let stat = PathBuf::from(format!("/proc/{}/stat", pid.trim()));
    let text = std::fs::read_to_string(&stat).unwrap();
    // After the name in brackets: state, parent, process group.
    let group = text.rsplit(") ").next().unwrap().split(' ').nth(2).unwrap();
    assert_eq!(group, pid.trim(), "it has a group of its own");
    until("the end", || !stat.exists()).await;
}

// ---- firewalld ----------------------------------------------------------------------------------

struct Polkit(bool, Calls);

#[interface(name = "org.freedesktop.PolicyKit1.Authority")]
impl Polkit {
    /// One value, a structure, as in the real one.
    fn check_authorization(
        &self,
        subject: (String, Options),
        action: &str,
        _details: HashMap<String, String>,
        flags: u32,
        _cancel: &str,
    ) -> ((bool, bool, HashMap<String, String>),) {
        assert_eq!(subject.0, "system-bus-name");
        assert_eq!(flags, 0, "nobody may be asked for a password");
        note(&self.1, format!("may {action}"));
        let allowed = self.0 || !action.contains("config");
        ((allowed, false, HashMap::new()),)
    }
}

struct Firewalld(Calls);

fn dict(entries: Vec<(&str, Value<'static>)>) -> Options {
    let own = |(k, v): (&str, Value<'static>)| (k.to_owned(), v.try_to_owned().unwrap());
    entries.into_iter().map(own).collect()
}

fn strings(list: &[&str]) -> Value<'static> {
    Value::from(list.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>())
}

fn ports(list: &[(&str, &str)]) -> Value<'static> {
    let own = |(p, q): &(&str, &str)| ((*p).to_owned(), (*q).to_owned());
    Value::from(list.iter().map(own).collect::<Vec<_>>())
}

#[interface(name = "org.fedoraproject.FirewallD1")]
impl Firewalld {
    #[zbus(name = "getDefaultZone")]
    fn default_zone(&self) -> String {
        "public".into()
    }

    #[zbus(name = "getServiceSettings2")]
    fn service_settings(&self, name: &str) -> Options {
        note(&self.0, format!("service {name}"));
        match name {
            "ssh" => dict(vec![("ports", ports(&[("22", "tcp")]))]),
            "all" => dict(vec![("includes", strings(&["farscreen", "all"]))]),
            _ => dict(vec![("ports", ports(&[("4747", "tcp")]))]),
        }
    }
}

struct Zones(Calls);

#[interface(name = "org.fedoraproject.FirewallD1.zone")]
impl Zones {
    #[zbus(name = "getActiveZones")]
    fn active(&self) -> HashMap<String, HashMap<String, Vec<String>>> {
        let zone = |interface: &str| HashMap::from([("interfaces".into(), vec![interface.into()])]);
        HashMap::from([
            ("home".into(), zone("wlan0")),
            ("work".into(), zone("eth0")),
            ("trusted".into(), zone("lo9")),
        ])
    }

    #[zbus(name = "getZoneSettings2")]
    fn zone_settings(&self, name: &str) -> Options {
        note(&self.0, format!("zone {name}"));
        match name {
            "public" => dict(vec![
                ("target", Value::from("default")),
                ("services", strings(&["ssh"])),
                ("ports", ports(&[("4747", "udp"), ("8000-8010", "tcp")])),
            ]),
            "home" => dict(vec![("services", strings(&["ssh", "all"]))]),
            "work" => dict(vec![(
                "rules_str",
                strings(&["rule family=\"ipv4\" service name=\"x\" accept"]),
            )]),
            _ => dict(vec![("target", Value::from("ACCEPT"))]),
        }
    }
}

#[tokio::test(flavor = "local")]
async fn firewalld_is_read_for_the_network_in_use_and_only_when_no_password_is_needed() {
    let bus = PrivateBus::start();
    let root = TempFolder::new();
    std::fs::create_dir_all(root.path().join("proc/net")).unwrap();
    let read = async |interface: &str| {
        let route =
            format!("Iface\tDestination\tGateway\tFlags\n{interface}\t00000000\t01\t0003\n");
        std::fs::write(root.path().join("proc/net/route"), route).unwrap();
        let reader = Reader {
            bus: bus.bus(),
            root: root.path().to_owned(),
        };
        reader.read().await
    };
    assert_eq!(read("tun0").await, Rules::default(), "no firewalld");

    let services = bus.connect().await;
    let log = Calls::default();
    let server = services.object_server();
    let path = "/org/fedoraproject/FirewallD1";
    server.at(path, Firewalld(log.clone())).await.unwrap();
    server.at(path, Zones(log.clone())).await.unwrap();
    let name = "org.fedoraproject.FirewallD1";
    services.request_name(name).await.unwrap();
    assert_eq!(read("tun0").await, Rules::default(), "no polkit");
    let authority = "/org/freedesktop/PolicyKit1/Authority";
    let polkit = "org.freedesktop.PolicyKit1";
    server
        .at(authority, Polkit(false, log.clone()))
        .await
        .unwrap();
    services.request_name(polkit).await.unwrap();
    let closed = read("tun0").await;
    assert_eq!(closed.unread, Some("firewalld"), "administrators only");
    assert!(closed.reachable(4747));
    assert!(
        calls(&log).iter().all(|c| c.starts_with("may ")),
        "asking firewalld now would show a password prompt: {:?}",
        calls(&log)
    );

    server.remove::<Polkit, _>(authority).await.unwrap();
    server
        .at(authority, Polkit(true, log.clone()))
        .await
        .unwrap();
    // An interface without a zone has the default one.
    let public = read("tun0").await;
    assert!(!public.reachable(4747));
    assert!(public.reachable(22) && public.reachable(8005));
    // A service that includes another one, in a circle.
    assert!(read("wlan0").await.reachable(4747));
    assert!(!read("wlan0").await.reachable(4748));
    // Rules that are not understood give no warning.
    assert!(read("eth0").await.reachable(4747));
    assert!(read("lo9").await.reachable(4747));
}

/// For the other tests of the portal.
pub async fn emit_closed(bus: &Connection, session: &str) {
    let emitter = SignalEmitter::new(bus, session.to_owned()).unwrap();
    let details = HashMap::<&str, Value<'_>>::new();
    emitter
        .emit("org.freedesktop.portal.Session", "Closed", &details)
        .await
        .unwrap();
}

/// A portal that is there and does not get to answering, as if every call had taken too long.
pub async fn frozen_portal(bus: &PrivateBus) -> tokio::task::JoinHandle<()> {
    use futures_util::StreamExt;
    let portal = bus.connect().await;
    let mut calls = zbus::MessageStream::from(&portal);
    portal.request_name(PORTAL).await.unwrap();
    tokio::spawn(async move {
        while let Some(Ok(call)) = calls.next().await {
            if call.message_type() == zbus::message::Type::MethodCall {
                let (call, name) = (call.header(), "org.freedesktop.DBus.Error.NoReply");
                portal.reply_error(&call, name, &"too late").await.unwrap();
            }
        }
    })
}

#[tokio::test(flavor = "local")]
async fn a_portal_that_stands_still_is_not_called_missing_by_the_file_dialog() {
    let bus = PrivateBus::start();
    let _portal = frozen_portal(&bus).await;
    let error = PortalDialog(bus.bus()).pick(None).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::Unsupported);
    assert!(error.message.contains("does not answer"), "{error:?}");
}
