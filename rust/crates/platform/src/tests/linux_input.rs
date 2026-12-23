//! Remote input through a RemoteDesktop portal of our own.

use super::bus::{Calls, Options, PORTAL_PATH, answer, calls, emit_closed, request_path};
use super::*;
use crate::input::linux::portal::{PortalSink, PortalTiming};
use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use zbus::message::Header;
use zbus::zvariant::{OwnedObjectPath, Value};
use zbus::{Connection, interface};

/// What the user answers, and the session that was made last.
struct Desktop {
    calls: Calls,
    code: Arc<Mutex<Option<u32>>>,
    session: Arc<Mutex<String>>,
}

fn text(options: &Options, key: &str) -> String {
    let value = options.get(key).and_then(|v| <&str>::try_from(v).ok());
    value.unwrap_or("-").to_owned()
}

impl Desktop {
    fn note(&self, text: String) {
        self.calls.lock().unwrap().push(text);
    }
}

#[interface(name = "org.freedesktop.portal.RemoteDesktop")]
impl Desktop {
    async fn create_session(
        &self,
        options: Options,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] bus: &Connection,
    ) -> OwnedObjectPath {
        let path = request_path(&header, &options);
        let session = path.as_str().replace("/request/", "/session/");
        let parent = session.rsplit_once('/').unwrap().0;
        let session = format!("{parent}/{}", text(&options, "session_handle_token"));
        *self.session.lock().unwrap() = session.clone();
        self.note("create".into());
        let results = HashMap::from([("session_handle", Value::from(session))]);
        answer(bus, &path, 0, results);
        path
    }

    async fn select_devices(
        &self,
        _session: OwnedObjectPath,
        options: Options,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] bus: &Connection,
    ) -> Result<OwnedObjectPath, PortalError> {
        let path = request_path(&header, &options);
        let number = |key| u32::try_from(&options[key]).unwrap();
        let (types, mode) = (number("types"), number("persist_mode"));
        let token = text(&options, "restore_token");
        self.note(format!("select {types} {mode} {token}"));
        if token == "damaged" {
            let text = "Restore token is not a valid UUID string";
            return Err(PortalError::InvalidArgument(text.into()));
        }
        answer(bus, &path, 0, HashMap::new());
        Ok(path)
    }

    async fn start(
        &self,
        _session: OwnedObjectPath,
        _parent: &str,
        options: Options,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] bus: &Connection,
    ) -> OwnedObjectPath {
        let path = request_path(&header, &options);
        let count = calls(&self.calls)
            .iter()
            .filter(|c| c.starts_with("start"))
            .count();
        self.note("start".into());
        let code = *self.code.lock().unwrap();
        let results = HashMap::from([
            ("devices", Value::from(3u32)),
            ("restore_token", Value::from(format!("token-{count}"))),
        ]);
        match code {
            Some(0) => answer(bus, &path, 0, results),
            Some(code) => answer(bus, &path, code, HashMap::new()),
            // The user does not answer.
            None => {}
        }
        path
    }

    fn notify_pointer_motion(&self, _s: OwnedObjectPath, _o: Options, dx: f64, dy: f64) {
        self.note(format!("move {dx} {dy}"));
    }

    fn notify_pointer_axis(&self, _s: OwnedObjectPath, _o: Options, dx: f64, dy: f64) {
        self.note(format!("axis {dx} {dy}"));
    }

    fn notify_pointer_button(&self, _s: OwnedObjectPath, _o: Options, button: i32, state: u32) {
        self.note(format!("button {button:x} {state}"));
    }

    fn notify_keyboard_keysym(&self, _s: OwnedObjectPath, _o: Options, key: i32, state: u32) {
        self.note(format!("key {key:x} {state}"));
    }

    #[zbus(property)]
    fn available_device_types(&self) -> u32 {
        7
    }

    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        2
    }
}

/// The error of the real portal.
#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.freedesktop.portal.Error")]
enum PortalError {
    #[zbus(error)]
    ZBus(zbus::Error),
    InvalidArgument(String),
}

/// The session of logind, which says whether the screen is locked.
struct Session(Arc<Mutex<bool>>);

#[interface(name = "org.freedesktop.login1.Session")]
impl Session {
    #[zbus(property)]
    fn locked_hint(&self) -> bool {
        *self.0.lock().unwrap()
    }
}

/// logind with that session alone, on a bus of its own.
pub struct LockedSession {
    bus: PrivateBus,
    _services: Connection,
    locked: Arc<Mutex<bool>>,
}

impl LockedSession {
    pub async fn start() -> Self {
        let bus = PrivateBus::start();
        let services = bus.connect().await;
        let locked = Arc::<Mutex<bool>>::default();
        serve_session(&services, &locked).await;
        Self {
            bus,
            _services: services,
            locked,
        }
    }

    pub fn bus(&self) -> crate::linux::bus::Bus {
        self.bus.bus()
    }

    pub fn lock(&self, locked: bool) {
        *self.locked.lock().unwrap() = locked;
    }
}

async fn serve_session(services: &Connection, locked: &Arc<Mutex<bool>>) {
    let path = "/org/freedesktop/login1/session/auto";
    let session = Session(locked.clone());
    services.object_server().at(path, session).await.unwrap();
    let name = "org.freedesktop.login1";
    services.request_name(name).await.unwrap();
}

struct Setup {
    bus: PrivateBus,
    services: Connection,
    calls: Calls,
    code: Arc<Mutex<Option<u32>>>,
    session: Arc<Mutex<String>>,
    locked: Arc<Mutex<bool>>,
    folder: TempFolder,
}

impl Setup {
    /// A desktop whose user answers `code` (0 is yes, 1 no).
    async fn new(code: Option<u32>) -> Self {
        let bus = PrivateBus::start();
        let services = bus.connect().await;
        let setup = Self {
            bus,
            services,
            calls: Calls::default(),
            code: Arc::new(Mutex::new(code)),
            session: Arc::default(),
            locked: Arc::default(),
            folder: TempFolder::new(),
        };
        let server = setup.services.object_server();
        let desktop = Desktop {
            calls: setup.calls.clone(),
            code: setup.code.clone(),
            session: setup.session.clone(),
        };
        server.at(PORTAL_PATH, desktop).await.unwrap();
        let name = "org.freedesktop.portal.Desktop";
        setup.services.request_name(name).await.unwrap();
        serve_session(&setup.services, &setup.locked).await;
        setup
    }

    fn token(&self) -> PathBuf {
        self.folder.path().join("input-portal.token")
    }

    /// Remote input that sends to this desktop, as the service has it.
    fn input(&self) -> (Rc<Input>, farscreen_core::BaseDeps) {
        let timing = PortalTiming {
            fresh: Duration::from_secs(5),
            retry: Duration::from_millis(300),
            locked: Duration::from_millis(100),
            lock: Duration::from_millis(300),
            ..PortalTiming::default()
        };
        self.input_with(timing)
    }

    fn input_with(&self, timing: PortalTiming) -> (Rc<Input>, farscreen_core::BaseDeps) {
        let (session, system) = (self.bus.bus(), self.bus.bus());
        let sink = PortalSink::new(session, system, Some(self.token()), timing);
        let (deps, _store, _clock) = fake_deps();
        let timing = quick(10_000, 10_000, 100.0);
        let input = Input::new(Arc::new(sink), timing, deps.notices.clone());
        (input, deps)
    }

    /// The desktop ends the session that was made last.
    async fn end_session(&self) {
        let session = self.session.lock().unwrap().clone();
        emit_closed(&self.services, &session).await;
    }

    /// The calls after the session was opened.
    fn sent(&self) -> Vec<String> {
        let calls = calls(&self.calls);
        let start = calls.iter().rposition(|c| c == "start");
        start.map_or(Vec::new(), |i| calls[i + 1..].to_vec())
    }

    fn count(&self, call: &str) -> usize {
        calls(&self.calls).iter().filter(|c| *c == call).count()
    }
}

#[tokio::test(flavor = "local")]
async fn the_first_input_opens_one_session_and_everything_arrives_in_order() {
    let s = Setup::new(Some(0)).await;
    let (input, _deps) = s.input();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(calls(&s.calls).is_empty(), "nobody is asked before that");
    input.handle(&Command::InputPointerMove { dx: 10.0, dy: 0.0 });
    input.handle(&button(PointerAction::Click));
    input.handle(&Command::InputScroll { dx: 0.0, dy: 40.0 });
    input.handle(&Command::InputText {
        text: "aЖ\n".into(),
    });
    input.handle(&Command::InputKey {
        key: RemoteKey::VolumeUp,
        modifiers: Some(vec![KeyModifier::Ctrl]),
    });
    until("the last key", || {
        s.sent().last().is_some_and(|c| c == "key ffe3 0")
    })
    .await;
    assert_eq!(calls(&s.calls)[..3], ["create", "select 3 2 -", "start"]);
    assert_eq!(
        s.sent(),
        [
            "move 18 0",
            "button 110 1",
            "button 110 0",
            "axis 0 10",
            "key 61 1",
            "key 61 0",
            "key 6f6 1",
            "key 6f6 0",
            "key ff0d 1",
            "key ff0d 0",
            "key ffe3 1",
            "key 1008ff13 1",
            "key 1008ff13 0",
            "key ffe3 0",
        ]
    );
    let token = std::fs::metadata(s.token()).unwrap();
    assert_eq!(token.permissions().mode() & 0o777, 0o600);
    assert_eq!(std::fs::read_to_string(s.token()).unwrap(), "token-0");

    // Switched off and on: the token opens it again.
    input.stop();
    tokio::time::sleep(Duration::from_millis(100)).await;
    input.handle(&key(RemoteKey::Enter));
    until("the key", || s.sent().len() == 2).await;
    assert!(calls(&s.calls).contains(&"select 3 2 token-0".into()));
    assert_eq!(std::fs::read_to_string(s.token()).unwrap(), "token-1");
    drop(input.close());
}

#[tokio::test(flavor = "local")]
async fn a_damaged_token_is_dropped_and_the_user_asked_instead() {
    let s = Setup::new(Some(0)).await;
    std::fs::write(s.token(), "damaged").unwrap();
    let (input, _deps) = s.input();
    input.handle(&key(RemoteKey::Enter));
    until("the key", || s.sent().len() == 2).await;
    assert_eq!(s.count("start"), 1);
    assert_eq!(std::fs::read_to_string(s.token()).unwrap(), "token-0");
    drop(input.close());
}

#[tokio::test(flavor = "local")]
async fn a_refusal_ends_input_with_one_notice_and_no_second_question() {
    let s = Setup::new(Some(1)).await;
    std::fs::write(s.token(), "old").unwrap();
    let (input, deps) = s.input();
    input.handle(&key(RemoteKey::Enter));
    until("the refusal", || !s.token().exists()).await;
    for _ in 0..5 {
        input.handle(&key(RemoteKey::Enter));
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
    input.stop();
    input.handle(&key(RemoteKey::Enter));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(s.count("start"), 1);
    assert!(s.sent().is_empty());
    let notices = deps.notices.list();
    assert_eq!(notices.len(), 1);
    assert!(
        notices[0].text.contains("not allowed"),
        "{}",
        notices[0].text
    );
}

#[tokio::test(flavor = "local")]
async fn taps_from_while_the_question_was_open_are_not_carried_out_later() {
    let s = Setup::new(Some(0)).await;
    let timing = PortalTiming {
        fresh: Duration::ZERO,
        ..PortalTiming::default()
    };
    let (input, _deps) = s.input_with(timing);
    input.handle(&key(RemoteKey::Enter));
    until("the start", || s.count("start") == 1).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    input.handle(&key(RemoteKey::Escape));
    until("the key", || s.sent().len() == 2).await;
    assert_eq!(s.sent(), ["key ff1b 1", "key ff1b 0"]);
    drop(input.close());
}

#[tokio::test(flavor = "local")]
async fn switching_remote_input_off_ends_the_question_and_core_never_waits_for_it() {
    let s = Setup::new(None).await;
    let (input, _deps) = s.input();
    let started = std::time::Instant::now();
    for _ in 0..500 {
        input.handle(&key(RemoteKey::Enter));
    }
    assert!(started.elapsed() < Duration::from_millis(200));
    until("the question", || s.count("start") == 1).await;
    let client = s.session.lock().unwrap().clone();
    let client = client.split('/').nth(6).unwrap().replace('_', ".");
    let client = format!(":{client}");
    let bus = s.bus.connect().await;
    let there = async || crate::linux::bus::has_owner(&bus, &client).await.unwrap();
    assert!(there().await);
    input.stop();
    // The portal closes what a vanished program had open.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while there().await {
        assert!(std::time::Instant::now() < deadline, "still connected");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "local")]
async fn a_locked_screen_only_interrupts_and_a_session_ended_by_the_user_stays_ended() {
    let s = Setup::new(Some(0)).await;
    let (input, deps) = s.input();
    input.handle(&key(RemoteKey::Enter));
    until("the key", || s.sent().len() == 2).await;
    // Locking ends the session, and nothing is opened while it lasts.
    *s.locked.lock().unwrap() = true;
    s.end_session().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    input.handle(&key(RemoteKey::Enter));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(s.count("start"), 1);
    *s.locked.lock().unwrap() = false;
    tokio::time::sleep(Duration::from_millis(150)).await;
    input.handle(&key(RemoteKey::Escape));
    until("the key again", || {
        s.sent().len() == 2 && s.count("start") == 2
    })
    .await;
    assert_eq!(s.sent(), ["key ff1b 1", "key ff1b 0"]);
    // The user presses "stop" in the panel of the desktop.
    s.end_session().await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    input.handle(&key(RemoteKey::Enter));
    let ended = || deps.notices.list().iter().any(|n| n.text.contains("ended"));
    until("the notice", ended).await;
    assert_eq!(s.count("start"), 2);
}

#[tokio::test(flavor = "local")]
async fn a_desktop_without_the_portal_is_tried_again_later_without_asking_anybody() {
    let s = Setup::new(Some(0)).await;
    let server = s.services.object_server();
    server.remove::<Desktop, _>(PORTAL_PATH).await.unwrap();
    let (input, deps) = s.input();
    input.handle(&key(RemoteKey::Enter));
    tokio::time::sleep(Duration::from_millis(150)).await;
    input.handle(&key(RemoteKey::Enter));
    until("the notice", || deps.notices.list().len() == 1).await;
    assert!(deps.notices.list()[0].text.contains("does not let"));
    let desktop = Desktop {
        calls: s.calls.clone(),
        code: s.code.clone(),
        session: s.session.clone(),
    };
    server.at(PORTAL_PATH, desktop).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    input.handle(&key(RemoteKey::Escape));
    until("the key", || s.sent().len() == 2).await;
    drop(input.close());
}
