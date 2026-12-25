//! Remote input through a RemoteDesktop portal of our own.

use super::bus::{
    Calls, Options, PORTAL, PORTAL_PATH, answer, calls, emit_closed, frozen_portal, request_path,
};
use super::*;
use crate::input::linux::caps::CapsLock;
use crate::input::linux::chars::char_key;
use crate::input::linux::kwin;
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

/// Instead of an answer, the desktop ends the session.
const CLOSES: u32 = 99;

type Sources = Vec<(&'static str, &'static str)>;

/// The settings of GNOME about keyboard layouts.
#[derive(Default)]
struct Layouts {
    sources: Sources,
    /// Those that were used last, as GNOME last wrote them down.
    used: Sources,
    /// The same as GNOME knows it. The first one is active.
    order: Sources,
    per_window: bool,
    options: Vec<&'static str>,
    hangs: bool,
}

struct Settings(Arc<Mutex<Layouts>>);

#[interface(name = "org.freedesktop.portal.Settings")]
impl Settings {
    async fn read_all(
        &self,
        _names: Vec<String>,
    ) -> HashMap<String, HashMap<String, Value<'static>>> {
        if self.0.lock().unwrap().hangs {
            std::future::pending().await
        }
        let layouts = self.0.lock().unwrap();
        let sources = HashMap::from([
            ("sources".to_owned(), Value::from(layouts.sources.clone())),
            ("mru-sources".to_owned(), Value::from(layouts.used.clone())),
            ("per-window".to_owned(), Value::from(layouts.per_window)),
            (
                "xkb-options".to_owned(),
                Value::from(layouts.options.clone()),
            ),
        ]);
        HashMap::from([("org.gnome.desktop.input-sources".to_owned(), sources)])
    }
}

/// GNOME 50 with its layouts, whose user changes them.
struct Gnome {
    layouts: Arc<Mutex<Layouts>>,
    bus: Connection,
}

impl Gnome {
    fn lock(&self) -> std::sync::MutexGuard<'_, Layouts> {
        self.layouts.lock().unwrap()
    }

    /// In the settings of GNOME. It keeps the order of those that stay, unless there was only one.
    async fn set(&self, names: &[&'static str]) {
        let sources: Sources = names.iter().map(|name| ("xkb", *name)).collect();
        {
            let mut layouts = self.lock();
            let mut stay = std::mem::take(&mut layouts.order);
            if stay.len() < 2 {
                stay.clear();
            }
            stay.retain(|s| sources.contains(s));
            let new = sources.iter().filter(|s| !stay.contains(s)).copied();
            layouts.order = stay.iter().copied().chain(new).collect();
            layouts.sources = sources.clone();
        }
        self.tell("sources", sources).await;
    }

    /// With Super+Space. Without IBus nothing is written, and what stays the same is not told.
    async fn switch(&self, name: &'static str, ibus: bool) {
        let order = {
            let mut layouts = self.lock();
            layouts.order.retain(|s| s.1 != name);
            layouts.order.insert(0, ("xkb", name));
            if !ibus || layouts.used == layouts.order {
                return;
            }
            layouts.used = layouts.order.clone();
            layouts.used.clone()
        };
        self.tell("mru-sources", order).await;
    }

    /// Whether each window has a layout of its own.
    async fn per_window(&self, on: bool) {
        self.lock().per_window = on;
        self.tell("per-window", on).await;
    }

    /// Both parts of the portal say it.
    async fn tell(&self, key: &str, value: impl Into<Value<'static>>) {
        let settings = "org.freedesktop.portal.Settings";
        let body = ("org.gnome.desktop.input-sources", key, value.into());
        for _ in 0..2 {
            let name = "SettingChanged";
            let told = self
                .bus
                .emit_signal(None::<&str>, PORTAL_PATH, settings, name, &body);
            told.await.unwrap();
        }
        // Until Farscreen has heard it.
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

const IBUS: &str = "org.freedesktop.IBus";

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
            // As GNOME 50 does after Cancel.
            Some(CLOSES) => {
                let session = self.session.lock().unwrap().clone();
                emit_closed(bus, &session).await;
            }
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
    gnome: bool,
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
            gnome: false,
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

    /// Makes this desktop GNOME, with these layouts.
    async fn gnome(&mut self, sources: &[&'static str]) -> Gnome {
        self.gnome = true;
        let sources: Sources = sources.iter().map(|name| ("xkb", *name)).collect();
        let layouts = Layouts {
            order: sources.clone(),
            sources,
            ..Layouts::default()
        };
        let layouts = Arc::new(Mutex::new(layouts));
        let settings = Settings(layouts.clone());
        let server = self.services.object_server();
        server.at(PORTAL_PATH, settings).await.unwrap();
        self.services.request_name(IBUS).await.unwrap();
        let bus = self.services.clone();
        Gnome { layouts, bus }
    }

    fn token(&self) -> PathBuf {
        self.folder.path().join("input-portal.token")
    }

    fn lights(&self) -> PathBuf {
        self.folder.path().join("leds")
    }

    fn kxkbrc(&self) -> PathBuf {
        self.folder.path().join("kxkbrc")
    }

    /// Somebody presses Caps Lock at the computer.
    fn caps_lock(&self, on: bool) {
        let light = self.lights().join("input3::capslock");
        std::fs::create_dir_all(&light).unwrap();
        std::fs::write(light.join("brightness"), if on { "1\n" } else { "0\n" }).unwrap();
    }

    /// Remote input that sends to this desktop, as the service has it.
    fn input(&self) -> (Rc<Input>, farscreen_core::BaseDeps) {
        let timing = PortalTiming {
            fresh: Duration::from_secs(5),
            retry: Duration::from_millis(300),
            locked: Duration::from_millis(100),
            lock: Duration::from_millis(300),
            focus: Duration::from_millis(50),
            ..PortalTiming::default()
        };
        self.input_with(timing)
    }

    fn input_with(&self, timing: PortalTiming) -> (Rc<Input>, farscreen_core::BaseDeps) {
        let (session, system) = (self.bus.bus(), self.bus.bus());
        let caps_lock = CapsLock {
            lights: self.lights(),
            kde: kwin::Settings {
                files: vec![self.kxkbrc()],
                ..kwin::Settings::default()
            },
        };
        let (token, caps_lock) = (Some(self.token()), Some(caps_lock));
        let sink = PortalSink::new(session, system, token, self.gnome, caps_lock, timing);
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
    switch_off(&input).await;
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

/// The input thread closes the session when it ends, which comes a moment later.
async fn switch_off(input: &Input) {
    input.stop();
    tokio::time::sleep(Duration::from_millis(100)).await;
}

/// Only the user can switch it, which is as good as a wish to be asked.
#[tokio::test(flavor = "local")]
async fn cancel_in_gnome_is_a_refusal_and_switching_off_and_on_asks_again() {
    let s = Setup::new(Some(CLOSES)).await;
    let (input, deps) = s.input();
    let said = || {
        deps.notices
            .list()
            .iter()
            .any(|n| n.text.contains("not allowed"))
    };
    input.handle(&key(RemoteKey::Enter));
    // Without another input.
    until("the notice", said).await;
    for notice in deps.notices.list() {
        deps.notices.dismiss(&notice.id);
    }
    switch_off(&input).await;
    input.handle(&key(RemoteKey::Enter));
    until("the second question", || s.count("start") == 2).await;
    until("the notice again", said).await;
    *s.code.lock().unwrap() = Some(0);
    switch_off(&input).await;
    input.handle(&key(RemoteKey::Enter));
    until("the key", || s.sent().len() == 2).await;
    drop(input.close());
}

/// What pressing and letting go of these keys looks like.
fn pressed(keys: &[&str]) -> Vec<String> {
    let press = |key: &&str| [format!("key {key} 1"), format!("key {key} 0")];
    keys.iter().flat_map(press).collect()
}

/// Types on this desktop, waits for the last of these keys, and expects no others since the last
/// time.
async fn type_and_expect(s: &Setup, input: &Input, text: &str, keys: &[&str]) {
    let before = s.sent().len();
    input.handle(&Command::InputText { text: text.into() });
    let keys = pressed(keys);
    until(text, || s.sent().len() >= before + keys.len()).await;
    assert_eq!(s.sent()[before..], keys, "{text}");
}

#[tokio::test(flavor = "local")]
async fn characters_that_gnome_cannot_type_are_left_out_and_named() {
    let mut s = Setup::new(Some(0)).await;
    let layouts = s.gnome(&["us"]).await;
    let (input, deps) = s.input();
    let said = |text: &str| {
        let notices = deps.notices.list();
        notices.iter().any(|n| n.text.ends_with(text))
    };
    type_and_expect(
        &s,
        &input,
        "a{é ß éb\n",
        &["61", "7b", "20", "20", "62", "ff0d"],
    )
    .await;
    until("the notice", || said("computer: é ß")).await;
    layouts.lock().sources = vec![("xkb", "de")];
    type_and_expect(&s, &input, "ß é.", &["df", "20", "2e"]).await;
    until("the other notice", || said("computer: é")).await;
    type_and_expect(&s, &input, "ß €", &["df", "20", "20ac"]).await;
    assert_eq!(deps.notices.list().len(), 2);
    // GNOME would type an l and a z.
    layouts.lock().sources = vec![("xkb", "pl")];
    type_and_expect(&s, &input, "ŁódźŻ!", &["f3", "64", "1bc", "21"]).await;
    until("the third notice", || said("computer: Ł Ż")).await;
    drop(input.close());
}

/// The user reads it each time, also when the last one has just gone.
#[tokio::test(flavor = "local")]
async fn the_same_character_is_named_again_when_it_is_lost_again() {
    let mut s = Setup::new(Some(0)).await;
    s.gnome(&["us"]).await;
    let (input, deps) = s.input();
    let mut last = 0;
    for _ in 0..2 {
        type_and_expect(&s, &input, "aé", &["61"]).await;
        until("the notice", || deps.notices.list().len() == 1).await;
        // Its time is counted from the last one that was lost.
        tokio::time::sleep(Duration::from_millis(1100)).await;
        type_and_expect(&s, &input, "aé", &["61"]).await;
        let at = || deps.notices.list().first().map_or(0, |n| n.at);
        until("a newer notice", || at() > last).await;
        last = at();
        deps.notices.dismiss(&deps.notices.list()[0].id);
        tokio::time::sleep(Duration::from_millis(1100)).await;
    }
    drop(input.close());
}

/// KDE as its versions type what comes through the portal.
struct Plasma {
    /// What the layouts have besides ASCII.
    layouts: &'static [(&'static str, &'static str)],
    active: usize,
    version: &'static str,
}

struct KeyboardLayouts(Plasma);

#[interface(name = "org.kde.KeyboardLayouts")]
impl KeyboardLayouts {
    #[zbus(name = "getLayout")]
    fn layout(&self) -> u32 {
        self.0.active as u32
    }

    #[zbus(name = "getLayoutsList")]
    fn list(&self) -> Vec<(String, String, String)> {
        let name = |(name, _): &(&str, _)| (name.to_string(), String::new(), "A long name".into());
        self.0.layouts.iter().map(name).collect()
    }
}

struct Information(&'static str);

#[interface(name = "org.kde.KWin")]
impl Information {
    #[zbus(name = "supportInformation")]
    fn information(&self) -> String {
        format!(
            "Version\n=======\nKWin version: {}\nQt Version: 6.10.2\n",
            self.0
        )
    }
}

impl Plasma {
    async fn start(self, s: &Setup) {
        let server = s.services.object_server();
        server.at("/KWin", Information(self.version)).await.unwrap();
        // Plasma 5.27 does not tell the only one.
        if !self.is_old() || self.layouts.len() > 1 {
            server.at("/Layouts", KeyboardLayouts(self)).await.unwrap();
        }
        for name in ["org.kde.KWin", "org.kde.keyboard"] {
            s.services.request_name(name).await.unwrap();
        }
    }

    fn is_old(&self) -> bool {
        self.version.starts_with("5.") || self.version.starts_with("6.3.")
    }

    /// What a window makes of these calls while Caps Lock is on, as it was seen.
    fn arrives(&self, calls: &[String]) -> String {
        const CHARACTERS: &str = "ëäöüßÄÖÜéÉçÇжЖ日";
        let mut active = self.active;
        // Whether the window knows of Caps Lock.
        let mut knows = self.version != "6.6.4";
        let applies = knows;
        let mut text = String::new();
        for call in calls {
            let Some(key) = call.strip_prefix("key ").and_then(|c| c.strip_suffix(" 1")) else {
                continue;
            };
            let key = u32::from_str_radix(key, 16).unwrap();
            // Enter.
            if key == 0xff0d {
                continue;
            }
            // AltGr alone changes a modifier.
            if key == 0xfe03 {
                knows = applies;
                continue;
            }
            let c = char::from_u32(key).filter(char::is_ascii);
            let c = c.or_else(|| CHARACTERS.chars().find(|c| char_key(*c) == key));
            let c = c.unwrap_or_else(|| panic!("{key:x}"));
            if c.is_ascii() || self.layouts[active].1.contains(c) {
                // Shift is a modifier as well.
                knows |= applies && (c.is_uppercase() || "!?".contains(c));
                match c.is_lowercase() {
                    true if knows => text.extend(c.to_uppercase()),
                    false if knows => text.extend(c.to_lowercase()),
                    _ => text.push(c),
                }
                continue;
            }
            // By its code. Not seen on a desktop.
            if self.is_old() {
                continue;
            }
            // A keymap for this one alone. After it, the first layout is active.
            match active {
                0 => text.push(c),
                _ => text.extend(c.to_uppercase()),
            }
            (active, knows) = (0, false);
        }
        text
    }
}

/// KDE applies Caps Lock only to what the active layout has.
#[tokio::test(flavor = "local")]
async fn on_kde_letters_arrive_as_they_are_whether_the_layout_has_them_or_not() {
    const US: (&str, &str) = ("us", "");
    const DE: (&str, &str) = ("de", "äöüßÄÖÜ");
    // The layouts and the active one, the version, what the files say, the text, and what is named.
    type Case = (
        &'static [(&'static str, &'static str)],
        usize,
        &'static str,
        &'static str,
        &'static str,
        &'static str,
    );
    let cases: [Case; 11] = [
        (
            &[US],
            0,
            "6.6.7",
            "LayoutList=us",
            "Hello, Zoë! ÄÖÜ äöüß éa Éa çB 日a!",
            "",
        ),
        (&[("", "")], 0, "6.6.7", "Use=false", "École éa", ""),
        (
            &[DE],
            0,
            "6.6.7",
            "LayoutList=de",
            "Grüße aus Köln, ÄÖÜ äöü Çç éÉa жЖ!",
            "ß",
        ),
        (&[US, DE], 1, "6.6.7", "LayoutList=us,de", "Äöa 日äa éB", ""),
        (&[US, DE], 1, "6.6.7", "LayoutList=us,de", "Äöa éB", "é"),
        // This version types as if Caps Lock was off.
        (&[US], 0, "6.6.4", "LayoutList=us", "Hello äß Éa", ""),
        (&[DE], 0, "5.27.12", "LayoutList=de", "Grün Öl", ""),
        (&[US, DE], 1, "6.3.6", "LayoutList=us,de", "ö日Öa", ""),
        // No file, as before the first change of the settings.
        (&[DE], 0, "6.6.7", "", "Schöne Käse, Zoë é ß", "ß"),
        (&[US, DE], 1, "6.6.7", "", "Äöa 日", ""),
        // Nobody knows the variant.
        (&[DE], 0, "6.6.7", "LayoutList=fr", "Aa1 äß", "äß"),
    ];
    for (layouts, active, version, file, text, lost) in cases {
        let s = Setup::new(Some(0)).await;
        s.caps_lock(true);
        if !file.is_empty() {
            std::fs::write(s.kxkbrc(), format!("[Layout]\n{file}\n")).unwrap();
        }
        let plasma = || Plasma {
            layouts,
            active,
            version,
        };
        plasma().start(&s).await;
        let (input, deps) = s.input();
        input.handle(&Command::InputText {
            text: format!("{text}\n"),
        });
        until("the last key", || {
            s.sent().last().is_some_and(|c| c == "key ff0d 0")
        })
        .await;
        let is_there = |c: &char| !lost.contains(*c) && !(plasma().is_old() && *c == '日');
        let expected: String = text.chars().filter(is_there).collect();
        assert_eq!(plasma().arrives(&s.sent()), expected, "{version} {file}");
        let said = deps.notices.list();
        let said: Vec<_> = said.iter().map(|n| n.text.as_str()).collect();
        if lost.is_empty() {
            assert!(said.is_empty(), "{said:?}");
        } else {
            let lost: Vec<String> = lost.chars().map(String::from).collect();
            let text = "Not typed, because Caps Lock is on at this computer";
            assert_eq!(said, [format!("{text}: {}", lost.join(" "))]);
        }
        drop(input.close());
    }
}

/// GNOME applies Caps Lock to what it types for others.
#[tokio::test(flavor = "local")]
async fn caps_lock_at_the_computer_does_not_turn_the_letters_around() {
    let text = "Aä1!ß\n";
    let mut s = Setup::new(Some(0)).await;
    s.caps_lock(true);
    let layouts = s.gnome(&["de"]).await;
    let (input, deps) = s.input();
    let said = |text: &str| deps.notices.list().iter().any(|n| n.text.ends_with(text));
    type_and_expect(&s, &input, text, &["61", "c4", "31", "21", "ff0d"]).await;
    until("the notice", || said("Caps Lock is on at this computer: ß")).await;
    // The small one is on a key with AltGr, the capital one needs Shift as well.
    layouts.lock().sources = vec![("xkb", "pl")];
    type_and_expect(&s, &input, "Łłé.", &["1b3", "2e"]).await;
    until("the other notice", || {
        said("Caps Lock is on at this computer: ł")
    })
    .await;
    until("the third notice", || said("layout of this computer: é")).await;
    // The capital letters of these two would arrive as an i and an s.
    layouts.lock().sources = vec![("xkb", "us")];
    type_and_expect(&s, &input, "ıſi.", &["49", "2e"]).await;
    until("the fourth notice", || said("layout of this computer: ı ſ")).await;
    layouts.lock().sources = vec![("xkb", "pl")];
    s.caps_lock(false);
    type_and_expect(&s, &input, "Lł.", &["4c", "1b3", "2e"]).await;
    drop(input.close());
}

/// The user has set that the light shows the second keyboard layout.
#[tokio::test(flavor = "local")]
async fn a_light_that_tells_the_layout_turns_nothing_around() {
    let kde = Setup::new(Some(0)).await;
    let settings = "[Layout]\nResetOldOptions=true\nOptions=grp_led:caps\n";
    std::fs::write(kde.kxkbrc(), settings).unwrap();
    let mut gnome = Setup::new(Some(0)).await;
    let layouts = gnome.gnome(&["us", "de"]).await;
    {
        let mut layouts = layouts.lock();
        layouts.options = vec!["grp_led:caps"];
        layouts.used = vec![("xkb", "de"), ("xkb", "us")];
    }
    for s in [kde, gnome] {
        s.caps_lock(true);
        let (input, deps) = s.input();
        type_and_expect(&s, &input, "Abß.", &["41", "62", "df", "2e"]).await;
        assert!(deps.notices.list().is_empty());
        drop(input.close());
    }
}

/// GNOME writes down which layout is active only when the user switches.
#[tokio::test(flavor = "local")]
async fn a_character_that_could_become_another_one_is_not_typed() {
    let mut s = Setup::new(Some(0)).await;
    let layouts = s.gnome(&["pl", "us+intl"]).await;
    let (input, deps) = s.input();
    let said = |start: &str, end: &str| {
        let notices = deps.notices.list();
        let is_it = |text: &str| text.starts_with(start) && text.ends_with(end);
        notices.iter().any(|n| is_it(&n.text))
    };
    let expect = async |text, keys: &[&str]| type_and_expect(&s, &input, text, keys).await;
    // With us+intl, GNOME types a 6 for the first one and nothing for the last.
    expect("^@Ał.", &["40", "41", "1b3", "2e"]).await;
    until("the first", || said("Not typed", "helps): ^")).await;
    until("the second", || said("Perhaps not typed", "helps): ł")).await;
    let set = |used: &[&'static str]| {
        layouts.lock().used = used.iter().map(|name| ("xkb", *name)).collect();
    };
    // From before one of the layouts was there.
    set(&["pl", "de"]);
    expect("^.", &["2e"]).await;
    set(&["pl", "us+intl"]);
    expect("^ł.", &["5e", "1b3", "2e"]).await;
    set(&["us+intl", "de", "pl"]);
    expect("^é.", &["e9", "2e"]).await;
    until("the third", || said("Not typed", "of this computer: ^")).await;
    drop(input.close());
}

#[tokio::test(flavor = "local")]
async fn the_layout_is_one_that_the_user_still_has() {
    let mut s = Setup::new(Some(0)).await;
    let layouts = s.gnome(&["us"]).await;
    let (input, deps) = s.input();
    let (us, de) = (("xkb", "us"), ("xkb", "de"));
    let japanese = ("ibus", "anthy");
    let (both, y) = (vec![us, de], "79");
    for (text, sources, used, per_window, keys) in [
        ("yä", both.clone(), vec![de, us], false, &[y, "e4"][..]),
        ("yä", both.clone(), vec![us, de], false, &[y]),
        // German was removed.
        ("yä", vec![us], vec![de, us], false, &[y]),
        ("yä", vec![de], vec![us, de], false, &[y, "e4"]),
        (
            "yä",
            vec![us, japanese],
            vec![japanese, us],
            false,
            &[y, "e4"],
        ),
        ("yä", vec![us], vec![japanese, us], false, &[y]),
        // Added since the last switch, so nobody knows. GNOME types it or nothing.
        ("yä", both.clone(), vec![us], false, &[y, "e4"]),
        // Each window has its own.
        ("yä", both, vec![us, de], true, &[y, "e4"]),
        ("yä", vec![us], vec![us], true, &[y]),
    ] {
        *layouts.lock() = Layouts {
            sources,
            used,
            per_window,
            ..Layouts::default()
        };
        type_and_expect(&s, &input, text, keys).await;
        // The next one asks anew, and what should not come would come before it.
        type_and_expect(&s, &input, "y", &[y]).await;
    }
    let notices = deps.notices.list();
    let mut said: Vec<_> = notices.iter().map(|n| n.text.as_str()).collect();
    said.sort_unstable();
    assert_eq!(
        said,
        [
            "Not typed, because GNOME cannot type it with the keyboard layout of this computer: ä",
            "Perhaps not typed, because Farscreen cannot see which keyboard layout is active \
             (switching to another one and back usually helps): ä",
            "Perhaps not typed, because Farscreen cannot see which keyboard layout is active: ä",
        ]
    );
    drop(input.close());
}

/// Another one is active after that, and GNOME writes it down only later.
#[tokio::test(flavor = "local")]
async fn a_layout_that_was_removed_and_added_again_is_not_taken_for_the_active_one() {
    let mut s = Setup::new(Some(0)).await;
    let gnome = s.gnome(&["us+intl", "pl"]).await;
    let (input, deps) = s.input();
    // Until the layouts are watched.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let expect = async |text, keys: &[&str]| {
        for notice in deps.notices.list() {
            deps.notices.dismiss(&notice.id);
        }
        type_and_expect(&s, &input, text, keys).await;
        // The next one asks anew, and what should not come would come before it.
        type_and_expect(&s, &input, "y", &["79"]).await;
        let mut said: Vec<_> = deps.notices.list().into_iter().map(|n| n.text).collect();
        said.sort_unstable();
        // So that the same can be said again.
        tokio::time::sleep(Duration::from_millis(1100)).await;
        said
    };
    gnome.switch("pl", true).await;
    assert!(expect("x^ł", &["78", "5e", "1b3"]).await.is_empty());
    gnome.set(&["us+intl"]).await;
    gnome.set(&["us+intl", "pl"]).await;
    assert_eq!(gnome.lock().order[0].1, "us+intl");
    let doubt = async |text, keys: &[&str]| {
        let said = expect(text, keys).await;
        assert_eq!(said.len(), 2, "{said:?}");
        assert!(
            said[0].starts_with("Not typed, because Farscreen cannot see")
                && said[0].ends_with("helps): ^")
        );
        assert!(said[1].starts_with("Perhaps not typed") && said[1].ends_with("helps): ł"));
    };
    doubt("x^ł", &["78", "1b3"]).await;
    // GNOME writes the same list, of which nobody hears.
    gnome.switch("pl", true).await;
    doubt("x^ł", &["78", "1b3"]).await;
    gnome.switch("us+intl", true).await;
    let said = expect("x^é", &["78", "e9"]).await;
    assert_eq!(said.len(), 1);
    assert!(said[0].ends_with("layout of this computer: ^"));
    gnome.switch("pl", true).await;
    assert!(expect("x^ł", &["78", "5e", "1b3"]).await.is_empty());

    // The one that is not active, and another order, change nothing. Neither does a new one that goes again.
    gnome.set(&["pl"]).await;
    assert!(expect("x^ł", &["78", "5e", "1b3"]).await.is_empty());
    gnome.set(&["us", "pl"]).await;
    gnome.switch("us", true).await;
    gnome.set(&["pl", "us"]).await;
    gnome.set(&["pl", "us", "de"]).await;
    gnome.set(&["pl", "us"]).await;
    assert!(expect("x^", &["78", "5e"]).await.is_empty());
    drop(input.close());
}

/// The layout of the window with the focus stays active then. GNOME has written down the one that was switched
/// to last, in another window.
#[tokio::test(flavor = "local")]
async fn after_one_layout_per_window_nobody_knows_the_active_one() {
    let mut s = Setup::new(Some(0)).await;
    let gnome = s.gnome(&["us+intl", "pl"]).await;
    let (input, deps) = s.input();
    // Until the layouts are watched.
    tokio::time::sleep(Duration::from_millis(300)).await;
    gnome.per_window(true).await;
    gnome.switch("pl", true).await;
    gnome.per_window(false).await;
    type_and_expect(&s, &input, "x^ł", &["78", "1b3"]).await;
    until("the notices", || deps.notices.list().len() == 2).await;
    let said = deps.notices.list();
    assert!(said.iter().all(|n| n.text.contains("helps): ")), "{said:?}");
    gnome.switch("us+intl", true).await;
    type_and_expect(&s, &input, "xé", &["78", "e9"]).await;
    gnome.switch("pl", true).await;
    type_and_expect(&s, &input, "x^ł", &["78", "5e", "1b3"]).await;
    assert_eq!(deps.notices.list().len(), 2);
    drop(input.close());
}

/// Then GNOME never writes down which layout is active.
#[tokio::test(flavor = "local")]
async fn without_ibus_nobody_is_told_to_switch_the_layout() {
    let mut s = Setup::new(Some(0)).await;
    let gnome = s.gnome(&["us", "de"]).await;
    s.services.release_name(IBUS).await.unwrap();
    let (input, deps) = s.input();
    // From a time with IBus.
    gnome.lock().used = vec![("xkb", "us"), ("xkb", "de")];
    gnome.switch("de", false).await;
    type_and_expect(&s, &input, "yä", &["79", "e4"]).await;
    until("the notice", || deps.notices.list().len() == 1).await;
    let text = "Perhaps not typed, because Farscreen cannot see which keyboard layout is active: ä";
    assert_eq!(deps.notices.list()[0].text, text);
    drop(input.close());
}

#[tokio::test(flavor = "local")]
async fn a_desktop_that_does_not_name_its_layout_delays_input_once_and_briefly() {
    let mut s = Setup::new(Some(0)).await;
    let layouts = s.gnome(&["us"]).await;
    let (input, _deps) = s.input();
    type_and_expect(&s, &input, "aß.", &["61", "2e"]).await;
    layouts.lock().hangs = true;
    let started = std::time::Instant::now();
    for _ in 0..4 {
        // The last layout still counts.
        type_and_expect(&s, &input, "aß.", &["61", "2e"]).await;
    }
    let took = started.elapsed();
    assert!(took < Duration::from_secs(3), "{took:?}");
    drop(input.close());
}

/// Nobody was asked, or nobody answered.
#[tokio::test(flavor = "local")]
async fn a_portal_that_goes_away_while_it_opens_is_no_refusal() {
    let s = Setup::new(None).await;
    std::fs::write(s.token(), "kept").unwrap();
    let (input, deps) = s.input();
    input.handle(&key(RemoteKey::Enter));
    until("the start", || s.count("start") == 1).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let name = "org.freedesktop.portal.Desktop";
    s.services.release_name(name).await.unwrap();
    until("the notice", || !deps.notices.list().is_empty()).await;
    let notices = deps.notices.list();
    assert!(notices[0].text.contains("ended"), "{}", notices[0].text);
    assert_eq!(std::fs::read_to_string(s.token()).unwrap(), "kept");
    drop(input.close());
}

#[tokio::test(flavor = "local")]
async fn a_desktop_without_the_portal_is_told_when_it_is_switched_on() {
    let s = Setup::new(Some(0)).await;
    let (input, deps) = s.input();
    input.switched_on();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(deps.notices.list().is_empty() && calls(&s.calls).is_empty());
    let server = s.services.object_server();
    server.remove::<Desktop, _>(PORTAL_PATH).await.unwrap();
    input.switched_on();
    until("the notice", || deps.notices.list().len() == 1).await;
    assert!(deps.notices.list()[0].text.contains("does not let"));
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

/// The user had to walk to the computer first.
#[tokio::test(flavor = "local")]
async fn the_text_that_opened_the_question_is_typed_and_the_loss_of_others_is_told() {
    let late = |deps: &farscreen_core::BaseDeps| {
        let notices = deps.notices.list();
        notices
            .iter()
            .any(|n| n.text.contains("Send what is missing"))
    };
    let type_ = |input: &Input, text: &str| {
        input.handle(&Command::InputText { text: text.into() });
    };
    let timing = PortalTiming {
        fresh: Duration::ZERO,
        focus: Duration::from_millis(50),
        ..PortalTiming::default()
    };
    // In two parts. The clicks after it are too old by then.
    let s = Setup::new(Some(0)).await;
    let (input, deps) = s.input_with(timing);
    type_(&input, "a");
    type_(&input, "b");
    for _ in 0..90 {
        input.handle(&button(PointerAction::Click));
    }
    until("the text", || s.sent().len() == 4).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(s.sent(), pressed(&["61", "62"]));
    assert!(!late(&deps));
    drop(input.close());

    // The click may have been into the field for the text.
    let s = Setup::new(Some(0)).await;
    let (input, deps) = s.input_with(timing);
    input.handle(&button(PointerAction::Click));
    type_(&input, "a");
    until("the notice", || late(&deps)).await;
    assert!(s.sent().is_empty());
    drop(input.close());

    let s = Setup::new(Some(0)).await;
    let (input, deps) = s.input_with(PortalTiming {
        fresh_text: Duration::ZERO,
        ..timing
    });
    type_(&input, "a");
    until("the notice", || late(&deps)).await;
    type_and_expect(&s, &input, "b", &["62"]).await;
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

#[tokio::test(flavor = "local")]
async fn a_portal_that_stands_still_is_not_called_missing() {
    let s = Setup::new(Some(0)).await;
    s.services.release_name(PORTAL).await.unwrap();
    let portal = frozen_portal(&s.bus).await;
    let (input, deps) = s.input();
    input.handle(&key(RemoteKey::Enter));
    until("the notice", || !deps.notices.list().is_empty()).await;
    let notices = deps.notices.list();
    assert!(notices[0].text.contains("does not answer"), "{notices:?}");
    // It is tried again as before.
    portal.abort();
    let _ = portal.await;
    s.services.request_name(PORTAL).await.unwrap();
    tokio::time::sleep(Duration::from_millis(400)).await;
    input.handle(&key(RemoteKey::Enter));
    until("the key", || s.sent().len() == 2).await;
    drop(input.close());
}

struct Closes(Calls);

#[interface(name = "org.freedesktop.portal.Session")]
impl Closes {
    fn close(&self) {
        self.0.lock().unwrap().push("session closed".into());
    }
}

#[tokio::test(flavor = "local")]
async fn switching_off_closes_the_session_of_the_portal() {
    let s = Setup::new(Some(0)).await;
    let (input, _deps) = s.input();
    input.handle(&key(RemoteKey::Enter));
    until("the key", || s.sent().len() == 2).await;
    let path = s.session.lock().unwrap().clone();
    let server = s.services.object_server();
    server
        .at(path.as_str(), Closes(s.calls.clone()))
        .await
        .unwrap();
    switch_off(&input).await;
    until("the end", || s.count("session closed") == 1).await;
    drop(input.close());
}
