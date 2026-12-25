//! Against a portal of our own, on a bus that only the test knows.

use super::{
    plasma::{PATH as KDE_PATH, SERVICE as KDE},
    portal::{BACK_ENDS, BACK_SHORTCUTS, PORTAL, PORTAL_PATH, SHORTCUTS},
    *,
};
use std::{
    collections::HashSet,
    io::{BufRead, BufReader},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
};
use tokio::time::sleep;
use zbus::{
    Connection, Proxy, fdo, interface,
    message::Header,
    zvariant::{OwnedObjectPath, Value},
};

type Options = HashMap<String, OwnedValue>;

struct Folder(PathBuf);

impl Folder {
    fn new(test: &str) -> Self {
        let name = format!("farscreen-keys-{}-{test}", std::process::id());
        let folder = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&folder).unwrap();
        Self(folder)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The first is the panel's; an empty one is not set.
fn keys(text: &[&str]) -> Keys {
    let set = (1..).zip(text).filter(|(_, text)| !text.is_empty());
    set.map(|(id, text)| (id, text.parse().unwrap())).collect()
}

fn wish(text: &[&str], chosen: &[u16]) -> Wish {
    Wish {
        keys: keys(text),
        chosen: chosen.to_vec(),
        shifted: Vec::new(),
    }
}

#[test]
fn notes_are_about_each_shortcut_and_leave_each_other_alone() {
    let folder = Folder::new("notes");
    let file = folder.0.join("new").join("known");
    let both = keys(&["Ctrl+Shift+F", "F9"]);
    assert!(taken(&file, &both).is_empty() && !is_told(&file, &both));
    let open = Entry::fresh(1, both[0].1);
    note_taken(&file, std::slice::from_ref(&open));
    assert_eq!(taken(&file, &both), std::slice::from_ref(&open));
    assert!(taken(&file, &keys(&["Ctrl+Shift+G"])).is_empty());
    note_told(&file, &keys(&["F8", "F9"]));
    assert!(is_told(&file, &keys(&["F8", "F9"])) && !is_told(&file, &both));
    note_told(&file, &keys(&["Ctrl+Shift+F"]));
    assert!(is_told(&file, &both));
    assert_eq!(taken(&file, &both), [open]);
    // As an earlier version wrote it.
    std::fs::write(&file, "taken\n1 CTRL+SHIFT+f\n2 F9\n").unwrap();
    assert_eq!(
        taken(&file, &both),
        [Entry::plain(1, both[0].1), Entry::plain(2, both[1].1)]
    );
}

struct Bus(Child, String);

impl Bus {
    fn start(folder: &Folder) -> Option<Self> {
        let config = folder.0.join("bus.conf");
        let text = format!(
            r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
             "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
            <busconfig><type>session</type><listen>unix:tmpdir={0}</listen>
            <servicedir>{0}</servicedir><auth>EXTERNAL</auth>
            <policy context="default"><allow send_destination="*" eavesdrop="true"/>
            <allow eavesdrop="true"/><allow own="*"/></policy></busconfig>"#,
            folder.0.display()
        );
        std::fs::write(&config, text).unwrap();
        let mut command = Command::new("dbus-daemon");
        command.args([
            "--nofork",
            "--nosyslog",
            "--print-address=1",
            "--config-file",
        ]);
        let started = command.arg(config).stdout(Stdio::piped());
        let Ok(mut daemon) = started.stderr(Stdio::null()).spawn() else {
            eprintln!("not tested: there is no dbus-daemon");
            return None;
        };
        let mut address = String::new();
        let said = daemon.stdout.take().unwrap();
        BufReader::new(said).read_line(&mut address).unwrap();
        ADDRESS.set(address.trim().to_owned());
        Some(Self(daemon, address.trim().to_owned()))
    }

    async fn connect(&self) -> Connection {
        let bus = zbus::connection::Builder::address(self.1.as_str());
        bus.unwrap().build().await.unwrap()
    }

    async fn link(&self) -> Link {
        Link {
            bus: self.connect().await,
            address: self.1.parse().unwrap(),
        }
    }
}

impl Drop for Bus {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// What the user does in the next dialog; after that they accept.
#[derive(Clone, Copy, PartialEq)]
enum User {
    /// With the response that the desktop then gives.
    Cancels(u32),
    /// Accepts, after giving these keys to the new shortcut.
    Edits(&'static str),
    /// Does nothing until [`Mock::decide`].
    Waits,
}

impl User {
    fn name(self) -> &'static str {
        match self {
            Self::Cancels(_) => "no",
            Self::Edits(_) => "other",
            Self::Waits => "open",
        }
    }
}

/// A dialog that is open: the session, what was asked for, and the request to answer.
type Dialog = (String, Vec<(String, Options)>, OwnedObjectPath);

/// Remembers shortcuts by their names, as GNOME and Plasma do.
#[derive(Default)]
struct Known {
    /// The keys by name; empty for one that was refused or cleared.
    keys: HashMap<String, String>,
    /// The last part of the name of the back end: "gnome", "kde", or empty where it has none.
    back: &'static str,
    /// Plasma remembers a refusal, GNOME does not.
    notes_refusals: bool,
    /// Never opens a dialog and never has keys, as Hyprland.
    never_asks: bool,
    /// Gives the wished keys without a dialog.
    trusts: bool,
    /// Fails for shortcuts that it knows.
    fails: bool,
    /// Answers only programs that have given their name.
    needs_name: bool,
    /// Says yes and has nothing.
    takes_none: bool,
    /// Farscreen cannot see what GNOME remembers.
    hides: bool,
    /// Names the keys in German, as Plasma does then.
    is_german: bool,
    /// GNOME writes the keys as GTK does, and into this sentence, where it says `%s`.
    sentence: &'static str,
    /// The back end cannot start.
    broken: bool,
    /// Never answers, as something ends first.
    is_mute: bool,
    next: Option<User>,
    waits: Vec<Dialog>,
    /// A dialog was answered whose session was closed.
    crashed: bool,
    asked: u32,
    dialogs: u32,
    /// The names in each session of the back end, the oldest first.
    open: Vec<(String, Vec<String>)>,
    /// The sessions that the front end knows.
    front: HashSet<String>,
    /// Programs that have called the front end, and whether they gave their name.
    callers: HashMap<String, bool>,
}

#[derive(Clone, Default)]
struct Mock(Arc<Mutex<Known>>, Arc<Mutex<Option<Connection>>>);

struct MockSession(Mock, String);

#[interface(name = "org.freedesktop.portal.Session")]
impl MockSession {
    fn close(&self) {
        self.0.end(&self.1);
    }
}

/// The same in the back end.
struct BackSession(Mock, String);

#[interface(name = "org.freedesktop.impl.portal.Session")]
impl BackSession {
    fn close(&self) {
        self.0.end(&self.1);
    }
}

struct Back;

#[interface(name = "org.freedesktop.impl.portal.GlobalShortcuts")]
impl Back {
    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        2
    }
}

/// The numbers of Qt that Plasma has for the keys. Only for Ctrl, Shift and a character.
struct KGlobalAccel(Mock);

#[interface(name = "org.kde.KGlobalAccel")]
impl KGlobalAccel {
    #[zbus(name = "shortcut")]
    fn shortcut(&self, action: Vec<String>) -> Vec<i32> {
        assert_eq!((action.len(), &*action[0]), (4, crate::desktop::APP_ID));
        let known = self.0.0.lock().unwrap();
        let Some(keys) = known.keys.get(&action[1]).filter(|keys| !keys.is_empty()) else {
            return Vec::new();
        };
        let held = [("Ctrl+", 0x0400_0000), ("Shift+", 0x0200_0000)];
        let held = held.iter().filter(|(name, _)| keys.contains(name));
        let key = keys.to_uppercase().bytes().last().unwrap();
        vec![held.map(|(_, bit)| bit).sum::<i32>() + i32::from(key)]
    }
}

struct Registry(Mock);

#[interface(name = "org.freedesktop.host.portal.Registry")]
impl Registry {
    fn register(
        &self,
        name: &str,
        _options: Options,
        #[zbus(header)] header: Header<'_>,
    ) -> fdo::Result<()> {
        assert_eq!(name, crate::desktop::APP_ID);
        let sender = header.sender().unwrap().to_string();
        match (self.0.0.lock().unwrap().callers).insert(sender, true) {
            None => Ok(()),
            Some(_) => Err(fdo::Error::Failed("Connection already associated".into())),
        }
    }

    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        1
    }
}

/// Longer than an answer without a dialog takes.
const DIALOG: Duration = Duration::from_millis(900);

thread_local! {
    /// Of the bus of the test, which has this thread for itself.
    static ADDRESS: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

fn read(keys: &str) -> Option<Hotkey> {
    read_trigger(keys)
}

fn request(header: &Header<'_>, options: &Options, kind: &str, key: &str) -> OwnedObjectPath {
    let sender = header.sender().unwrap().trim_start_matches(':');
    let sender = sender.replace('.', "_");
    let token = <&str>::try_from(&options[key]).unwrap();
    let path = format!("{PORTAL_PATH}/{kind}/{sender}/{token}");
    path.try_into().unwrap()
}

fn answer(
    bus: &Connection,
    path: &OwnedObjectPath,
    after: Duration,
    response: u32,
    results: HashMap<&'static str, Value<'static>>,
) {
    let (bus, path) = (bus.clone(), path.clone());
    tokio::spawn(async move {
        sleep(after).await;
        let interface = "org.freedesktop.portal.Request";
        let answer = (response, results);
        let sent = bus.emit_signal(None::<&str>, path, interface, "Response", &answer);
        // The portal may have ended by then.
        let _ = sent.await;
    });
}

#[interface(name = "org.freedesktop.portal.GlobalShortcuts")]
impl Mock {
    async fn create_session(
        &self,
        options: Options,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] bus: &Connection,
    ) -> fdo::Result<OwnedObjectPath> {
        let sender = header.sender().unwrap().to_string();
        {
            let mut known = self.0.lock().unwrap();
            let is_named = *known.callers.entry(sender).or_default();
            if known.needs_name && !is_named {
                return Err(fdo::Error::AccessDenied("An app id is required".into()));
            }
        }
        let path = request(&header, &options, "request", "handle_token");
        let session = request(&header, &options, "session", "session_handle_token");
        let name = session.to_string();
        // The first call starts the back end.
        if self.start_back().await.is_err() {
            answer(bus, &path, Duration::from_millis(20), 2, HashMap::new());
            return Ok(path);
        }
        let served = MockSession(self.clone(), name.clone());
        bus.object_server()
            .at(session.clone(), served)
            .await
            .unwrap();
        let back = self.1.lock().unwrap().clone();
        if let Some(back) = back {
            let served = BackSession(self.clone(), name.clone());
            back.object_server().at(session, served).await.unwrap();
        }
        {
            let mut known = self.0.lock().unwrap();
            // A session of Plasma has from the start what the desktop knows.
            let has = match known.back {
                "kde" => known.keys.keys().cloned().collect(),
                _ => Vec::new(),
            };
            known.open.push((name.clone(), has));
            known.front.insert(name.clone());
        }
        let results = HashMap::from([("session_handle", Value::from(name))]);
        answer(bus, &path, Duration::from_millis(20), 0, results);
        Ok(path)
    }

    async fn bind_shortcuts(
        &self,
        session: OwnedObjectPath,
        shortcuts: Vec<(String, Options)>,
        _parent: &str,
        options: Options,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] bus: &Connection,
    ) -> OwnedObjectPath {
        let path = request(&header, &options, "request", "handle_token");
        let dialog = (session.to_string(), shortcuts, path.clone());
        let (user, new) = {
            let mut known = self.0.lock().unwrap();
            known.asked += 1;
            if known.is_mute {
                return path;
            }
            let asks = !known.never_asks && !known.trusts && !known.takes_none;
            let is_new = |name: &String| asks && !known.keys.contains_key(name);
            let new = dialog.1.iter().any(|(name, _)| is_new(name));
            let user = known.next.take_if(|_| new);
            let user = user.or((!new && known.fails).then_some(User::Cancels(2)));
            known.dialogs += u32::from(new);
            if user == Some(User::Waits) {
                known.waits.push(dialog);
                return path;
            }
            (user, new)
        };
        let after = match new {
            true => DIALOG,
            false => Duration::from_millis(20),
        };
        self.answered(bus, dialog, after, user);
        path
    }

    fn list_shortcuts(
        &self,
        session: OwnedObjectPath,
        options: Options,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] bus: &Connection,
    ) -> OwnedObjectPath {
        let path = request(&header, &options, "request", "handle_token");
        let known = self.0.lock().unwrap();
        let mut open = known.open.iter();
        let (_, names) = open.find(|(path, _)| *path == session.as_str()).unwrap();
        let shown = known.shown(names);
        let results = HashMap::from([("shortcuts", Value::from(shown))]);
        answer(bus, &path, Duration::from_millis(20), 0, results);
        path
    }

    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        1
    }
}

type About = Vec<(String, HashMap<&'static str, Value<'static>>)>;

/// Such as `<Control><Shift>f`.
fn as_gtk(keys: &str) -> String {
    keys.replace("Ctrl+", "<Control>")
        .replace("Shift+", "<Shift>")
}

impl Known {
    /// As the desktop tells it. GNOME leaves out those without keys.
    fn shown(&self, names: &[String]) -> About {
        let keys = |name: &String| {
            let keys = self.keys.get(name).cloned().unwrap_or_default();
            match self.is_german {
                _ if !keys.is_empty() && !self.sentence.is_empty() => {
                    self.sentence.replace("%s", &as_gtk(&keys))
                }
                true => keys.replace("Ctrl", "Strg").replace("Shift", "Umschalt"),
                false => keys,
            }
        };
        let told = |name: &&String| self.back != "gnome" || !keys(name).is_empty();
        let about = |name: &String| {
            let about = [
                ("description", Value::from("")),
                ("trigger_description", Value::from(keys(name))),
            ];
            (name.clone(), HashMap::from(about))
        };
        names.iter().filter(told).map(about).collect()
    }
}

impl Mock {
    /// The front end starts; it ends when the connection is dropped.
    async fn start(&self, bus: &Bus) -> Connection {
        let connection = bus.connect().await;
        let server = connection.object_server();
        server.at(PORTAL_PATH, self.clone()).await.unwrap();
        (server.at(PORTAL_PATH, Registry(self.clone())).await).unwrap();
        connection.request_name(PORTAL).await.unwrap();
        connection
    }

    /// Unless it runs, or has none.
    async fn start_back(&self) -> Result<(), ()> {
        let (back, broken) = {
            let known = self.0.lock().unwrap();
            (known.back, known.broken)
        };
        if back.is_empty() || self.1.lock().unwrap().is_some() {
            return Ok(());
        }
        if broken {
            return Err(());
        }
        let connection = {
            let address = ADDRESS.with_borrow(Clone::clone);
            let bus = zbus::connection::Builder::address(address.as_str());
            bus.unwrap().build().await.unwrap()
        };
        let server = connection.object_server();
        server.at(PORTAL_PATH, Back).await.unwrap();
        let name = format!("{BACK_ENDS}.{back}");
        *self.1.lock().unwrap() = Some(connection.clone());
        connection.request_name(name).await.unwrap();
        if back == "kde" {
            let service = KGlobalAccel(self.clone());
            server.at(KDE_PATH, service).await.unwrap();
            connection.request_name(KDE).await.unwrap();
        }
        Ok(())
    }

    /// With its sessions. A dialog stays where it is, but nobody hears of the answer.
    async fn end_back(&self) {
        let back = self.1.lock().unwrap().take();
        back.unwrap().close().await.unwrap();
        let mut known = self.0.lock().unwrap();
        known.open.clear();
        known.waits.clear();
    }

    fn end(&self, session: &str) {
        let mut known = self.0.lock().unwrap();
        known.open.retain(|(path, _)| path != session);
        known.front.remove(session);
        known.crashed |= known.waits.iter().any(|(waits, ..)| waits == session);
    }

    /// The user answers the dialog that waits.
    fn decide(&self, bus: &Connection, user: Option<User>) {
        let mut waits = std::mem::take(&mut self.0.lock().unwrap().waits);
        assert_eq!(waits.len(), 1);
        self.answered(bus, waits.remove(0), Duration::from_millis(20), user);
    }

    fn answered(
        &self,
        bus: &Connection,
        (session, shortcuts, path): Dialog,
        after: Duration,
        user: Option<User>,
    ) {
        let mut known = self.0.lock().unwrap();
        let wished = |options: &Options| {
            let keys = <&str>::try_from(&options["preferred_trigger"]).unwrap();
            keys.replace("CTRL", "Ctrl").replace("SHIFT", "Shift")
        };
        if let Some(User::Cancels(response)) = user {
            if !known.notes_refusals {
                return answer(bus, &path, after, response, HashMap::new());
            }
            // Plasma forgets the names that are not in the request, and says yes when it knew one.
            let names: Vec<_> = shortcuts.into_iter().map(|(name, _)| name).collect();
            let knew = names.iter().any(|name| known.keys.contains_key(name));
            known.keys.retain(|name, _| names.contains(name));
            for name in &names {
                known.keys.entry(name.clone()).or_default();
            }
            if !knew {
                return answer(bus, &path, after, response, HashMap::new());
            }
            let results = HashMap::from([("shortcuts", Value::from(known.shown(&names)))]);
            return answer(bus, &path, after, 0, results);
        }
        if known.takes_none {
            let nothing = HashMap::from([("shortcuts", Value::from(About::new()))]);
            return answer(bus, &path, after, 0, nothing);
        }
        let mut now = HashMap::new();
        for (name, options) in &shortcuts {
            let keys = match (known.keys.get(name), user) {
                _ if known.never_asks => String::new(),
                (Some(keys), _) => keys.clone(),
                (None, Some(User::Edits(keys))) => keys.to_owned(),
                _ => wished(options),
            };
            now.insert(name.clone(), keys);
        }
        let names: Vec<_> = shortcuts.into_iter().map(|(name, _)| name).collect();
        known.keys = now;
        let shown = known.shown(&names);
        if let Some((_, has)) = known.open.iter_mut().find(|(path, _)| *path == session) {
            *has = names;
        }
        let results = HashMap::from([("shortcuts", Value::from(shown))]);
        answer(bus, &path, after, 0, results);
    }

    /// The user gives these keys to the shortcut in the settings of the desktop, or none.
    async fn set(&self, bus: &Connection, id: u16, keys: &str) {
        let news: Vec<_> = {
            let mut known = self.0.lock().unwrap();
            let is_it = |name: &&String| Entry::id_of(name) == Some(id);
            let name = known.keys.keys().find(is_it).unwrap().clone();
            known.keys.insert(name, keys.to_owned());
            let open = known.open.iter();
            open.map(|(session, names)| (session.clone(), known.shown(names)))
                .collect()
        };
        self.tell_changes(bus, news).await;
    }

    /// The user removes all shortcuts there. GNOME then names them without a word about keys.
    async fn remove_all(&self, bus: &Connection) {
        let news: Vec<_> = {
            let mut known = self.0.lock().unwrap();
            known.keys.clear();
            let bare = |name: &String| (name.clone(), HashMap::from([("description", "".into())]));
            let open = known.open.iter();
            open.map(|(session, names)| (session.clone(), names.iter().map(bare).collect()))
                .collect()
        };
        self.tell_changes(bus, news).await;
    }

    /// The keys of this shortcut in the open session.
    fn has(&self, id: u16) -> Option<String> {
        let known = self.0.lock().unwrap();
        let mut names = known.open.iter().flat_map(|(_, names)| names);
        let name = names.find(|name| Entry::id_of(name) == Some(id))?;
        known.keys.get(name).filter(|k| !k.is_empty()).cloned()
    }

    async fn tell_changes(&self, bus: &Connection, news: Vec<(String, About)>) {
        for (session, about) in news {
            let news = (OwnedObjectPath::try_from(session).unwrap(), about);
            let signal = "ShortcutsChanged";
            let sent = bus.emit_signal(None::<&str>, PORTAL_PATH, SHORTCUTS, signal, &news);
            sent.await.unwrap();
        }
    }

    async fn asked(&self, times: u32) {
        for _ in 0..1500 {
            if self.0.lock().unwrap().asked == times {
                return;
            }
            sleep(Duration::from_millis(10)).await;
        }
        panic!("asked {} times, not {times}", self.0.lock().unwrap().asked);
    }

    /// Somebody presses these keys. Every session that has them hears of it, in GNOME only the oldest,
    /// and only through a front end that knows it.
    async fn press(&self, bus: &Connection, keys: &str) {
        let hear: Vec<_> = {
            let known = self.0.lock().unwrap();
            let has =
                |name: &&String| (known.keys.get(*name)).is_some_and(|k| read(k) == read(keys));
            let hears = |(session, names): &(String, Vec<String>)| {
                Some((session.clone(), names.iter().find(has)?.clone()))
            };
            let hear = known.open.iter().filter_map(hears);
            let most = if known.back == "gnome" { 1 } else { usize::MAX };
            hear.take(most).collect()
        };
        let back = self.1.lock().unwrap().clone();
        for (session, name) in hear {
            let is_known = self.0.lock().unwrap().front.contains(&session);
            let session = OwnedObjectPath::try_from(session).unwrap();
            let pressed = (session, name, 1u64, Options::new());
            if let Some(back) = &back {
                let (signal, to) = ("Activated", None::<&str>);
                let sent = back.emit_signal(to, PORTAL_PATH, BACK_SHORTCUTS, signal, &pressed);
                sent.await.unwrap();
            }
            if !is_known {
                continue;
            }
            let sent = bus.emit_signal(None::<&str>, PORTAL_PATH, SHORTCUTS, "Activated", &pressed);
            sent.await.unwrap();
        }
    }
}

/// The reasons that were told since the last look.
fn told(shell: &ShellHandle) -> Vec<String> {
    let requests = std::iter::from_fn(|| shell.0.next());
    let refused = requests.filter_map(|request| match request {
        crate::handle::Request::Desktop(Event::HotkeyRefused { error, .. }) => {
            Some(error.to_string())
        }
        _ => None,
    });
    refused.collect()
}

/// One sign-in at which the portal is late used to be the end of the shortcuts for good.
#[tokio::test(flavor = "current_thread")]
async fn a_portal_that_comes_late_or_starts_again_gets_the_shortcuts_it_had_taken() {
    let folder = Folder::new("late");
    let Some(bus) = Bus::start(&folder) else {
        return;
    };
    let file = folder.0.join("known");
    let known = "taken\n1 CTRL+SHIFT+f\n";
    std::fs::write(&file, known).unwrap();
    let shell = ShellHandle::default();
    let (wants, wanted) = mpsc::unbounded_channel();
    let work = serve_all(
        shell.clone(),
        Some(bus.link().await),
        file.clone(),
        Arc::new(|| None),
        wanted,
    );
    let work = tokio::spawn(work);
    wants.send(wish(&["Ctrl+Shift+F"], &[])).unwrap();
    sleep(Duration::from_millis(500)).await;
    assert_eq!(std::fs::read_to_string(&file).unwrap(), known);

    let mock = Mock::default();
    let taken = ("1".to_owned(), "Ctrl+Shift+f".to_owned());
    mock.0.lock().unwrap().keys = HashMap::from([taken]);
    let portal = mock.start(&bus).await;
    mock.asked(1).await;
    portal.close().await.unwrap();
    let again = mock.start(&bus).await;
    mock.asked(2).await;
    assert!(told(&shell).is_empty(), "nothing was wrong for long");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), known);
    drop(again);
    drop(wants);
    work.await.unwrap();
}

/// No dialog comes up by itself: the desktop is asked when the user chooses a shortcut.
#[tokio::test(flavor = "current_thread")]
async fn without_a_note_nobody_is_asked_until_the_user_chooses() {
    let folder = Folder::new("first");
    let Some(bus) = Bus::start(&folder) else {
        return;
    };
    let file = folder.0.join("known");
    let shell = ShellHandle::default();
    let (wants, wanted) = mpsc::unbounded_channel();
    let work = serve_all(
        shell.clone(),
        Some(bus.link().await),
        file.clone(),
        Arc::new(|| None),
        wanted,
    );
    let work = tokio::spawn(work);
    wants.send(wish(&["F9"], &[])).unwrap();
    sleep(Duration::from_millis(500)).await;
    let reasons = told(&shell);
    assert!(
        matches!(&reasons[..], [one] if one.contains("no shortcuts")),
        "{reasons:?}"
    );

    let mock = Mock::default();
    let _portal = mock.start(&bus).await;
    sleep(Duration::from_millis(500)).await;
    mock.asked(0).await;
    assert!(told(&shell).is_empty(), "the user knows");
    wants.send(wish(&["F9"], &[1])).unwrap();
    mock.asked(1).await;
    sleep(DIALOG + Duration::from_millis(200)).await;
    assert_eq!(taken(&file, &keys(&["F9"])).len(), 1);
    assert!(told(&shell).is_empty());
    drop(wants);
    work.await.unwrap();
}

/// What the notes say and the desktop has, before and after each step of the program.
type Steps = Arc<Mutex<Vec<(String, HashMap<String, String>)>>>;

/// A program with a mock of the desktop.
struct Scene {
    shell: ShellHandle,
    wants: mpsc::UnboundedSender<Wish>,
    mock: Mock,
    portal: Connection,
    file: PathBuf,
    work: tokio::task::JoinHandle<()>,
    steps: Steps,
    /// Settings say of these that they do not work.
    off: Mutex<HashSet<u16>>,
    bus: Bus,
    _folder: Folder,
}

impl Scene {
    async fn start(test: &str, known: Known, notes: &str, at_start: &[&str]) -> Option<Self> {
        let folder = Folder::new(test);
        let bus = Bus::start(&folder)?;
        let file = folder.0.join("known");
        std::fs::write(&file, notes).unwrap();
        let mock = Mock(Arc::new(Mutex::new(known)), Arc::default());
        let portal = mock.start(&bus).await;
        let shell = ShellHandle::default();
        let steps = Steps::default();
        let (wants, work) = Self::program(&shell, &mock, &bus, &file, &steps).await;
        wants.send(wish(at_start, &[])).unwrap();
        Some(Self {
            shell,
            wants,
            mock,
            portal,
            file,
            work,
            steps,
            off: Mutex::default(),
            bus,
            _folder: folder,
        })
    }

    async fn program(
        shell: &ShellHandle,
        mock: &Mock,
        bus: &Bus,
        file: &std::path::Path,
        steps: &Steps,
    ) -> (mpsc::UnboundedSender<Wish>, tokio::task::JoinHandle<()>) {
        let (wants, wanted) = mpsc::unbounded_channel();
        let desktop = mock.0.clone();
        let gnome = move || {
            let known = desktop.lock().unwrap();
            let keys = known.keys.iter();
            let written = |keys: &String| match known.sentence {
                "" => keys.clone(),
                _ => as_gtk(keys),
            };
            (known.back == "gnome" && !known.hides).then(|| {
                keys.map(|(name, keys)| (name.clone(), written(keys)))
                    .collect()
            })
        };
        let (link, file) = (Some(bus.link().await), file.to_owned());
        let work = serve_all(shell.clone(), link, file.clone(), Arc::new(gnome), wanted);
        let (mut work, desktop, steps) = (Box::pin(work), mock.0.clone(), steps.clone());
        let note = move || {
            let notes = std::fs::read_to_string(&file).unwrap_or_default();
            let now = (notes, desktop.lock().unwrap().keys.clone());
            let mut steps = steps.lock().unwrap();
            if steps.last() != Some(&now) {
                steps.push(now);
            }
        };
        let work = std::future::poll_fn(move |context| {
            note();
            let polled = work.as_mut().poll(context);
            note();
            polled
        });
        (wants, tokio::spawn(work))
    }

    /// The program ends and starts again with these in its settings.
    async fn restart(&mut self, at_start: &[&str]) {
        let (shell, mock, steps) = (&self.shell, &self.mock, &self.steps);
        let (wants, work) = Self::program(shell, mock, &self.bus, &self.file, steps).await;
        self.wants = wants;
        std::mem::replace(&mut self.work, work).await.unwrap();
        self.off.lock().unwrap().clear();
        {
            let mut known = self.mock.0.lock().unwrap();
            known.open.clear();
            known.front.clear();
        }
        self.wants.send(wish(at_start, &[])).unwrap();
    }

    /// Nothing can be written after this.
    async fn kill(&mut self) {
        let work = std::mem::replace(&mut self.work, tokio::spawn(async {}));
        work.abort();
        assert!(work.await.unwrap_err().is_cancelled());
    }

    /// What the program does in the time after this: `!1 reason`, `?1`, `1=keys`, `1 keeps keys`,
    /// `press 1`. What does not work for a reason that was told before is only in `off`.
    async fn hears(&self) -> Vec<String> {
        let mut heard = Vec::new();
        // Until nothing has come for longer than a dialog takes.
        let mut quiet = 0;
        while quiet < 13 {
            sleep(Duration::from_millis(100)).await;
            quiet += 1;
            for request in std::iter::from_fn(|| self.shell.0.next()) {
                quiet = 0;
                heard.push(match request {
                    crate::handle::Request::Desktop(event) => match event {
                        Event::HotkeyRefused { id, error } => {
                            self.off.lock().unwrap().insert(id);
                            format!("!{id} {error}")
                        }
                        Event::HotkeyWaits(id) => {
                            self.off.lock().unwrap().insert(id);
                            format!("?{id}")
                        }
                        Event::HotkeyOff(id) => {
                            self.off.lock().unwrap().insert(id);
                            continue;
                        }
                        Event::HotkeyWorks { id, keys } => {
                            self.off.lock().unwrap().remove(&id);
                            format!("{id}={keys}")
                        }
                        Event::HotkeyKept { id, keys } => {
                            self.off.lock().unwrap().remove(&id);
                            format!("{id} keeps {keys}")
                        }
                        Event::Hotkey { id, .. } => format!("press {id}"),
                        _ => continue,
                    },
                    _ => continue,
                });
            }
        }
        heard
    }

    /// The user chooses those with these ids in Settings, and does this in the dialog.
    async fn choose(&self, now: &[&str], chosen: &[u16], user: Option<User>) -> Vec<String> {
        self.mock.0.lock().unwrap().next = user;
        self.wants.send(wish(now, chosen)).unwrap();
        self.hears().await
    }

    /// The settings are like this now, and the user has chosen none.
    async fn follow(&self, now: &[&str]) -> Vec<String> {
        self.choose(now, &[], None).await
    }

    /// The portal ends, and with it every session.
    async fn end_portal(&self) {
        self.end_front().await;
        self.mock.0.lock().unwrap().open.clear();
    }

    /// The back end keeps the sessions, and dialogs stay open.
    async fn end_front(&self) {
        self.portal.clone().close().await.unwrap();
        let mut known = self.mock.0.lock().unwrap();
        known.front.clear();
        known.callers.clear();
    }

    /// The user answers the dialog that waits.
    fn decide(&self, user: Option<User>) {
        self.mock.decide(&self.portal, user);
    }

    async fn set(&self, id: u16, keys: &str) -> Vec<String> {
        self.mock.set(&self.portal, id, keys).await;
        self.hears().await
    }

    /// The ids in the only session, without the numbers behind them, or none without a session.
    fn bound(&self) -> Vec<u16> {
        let known = self.mock.0.lock().unwrap();
        assert!(known.open.len() < 2, "{:?}", known.open);
        let names = known.open.iter().flat_map(|(_, names)| names);
        let mut ids: Vec<u16> = names.filter_map(|name| Entry::id_of(name)).collect();
        ids.sort_unstable();
        ids
    }

    /// Those that the desktop has taken, by the notes.
    fn noted(&self, now: &[&str]) -> usize {
        taken(&self.file, &keys(now)).len()
    }

    async fn press(&self, keys: &str) -> Vec<String> {
        self.mock.press(&self.portal, keys).await;
        self.hears().await
    }

    fn dialogs(&self) -> u32 {
        self.mock.0.lock().unwrap().dialogs
    }

    fn off(&self) -> Vec<u16> {
        let mut off: Vec<u16> = self.off.lock().unwrap().iter().copied().collect();
        off.sort_unstable();
        off
    }
}

const F: &str = "Ctrl+Shift+F";
const H: &str = "Ctrl+Shift+H";
const J: &str = "Ctrl+Shift+J";
const K: &str = "Ctrl+Shift+K";
const P: &str = "Ctrl+Shift+P";

/// `1=` and the keys as the settings write them.
fn works(id: u16, keys: &str) -> String {
    format!("{id}={}", accelerator(&keys.parse().unwrap()))
}

/// The settings go back to these keys.
fn keeps(id: u16, keys: &str) -> String {
    format!("{id} keeps {}", accelerator(&keys.parse().unwrap()))
}

/// Remembers the shortcuts 1 and 2 with these keys.
fn knows(one: &str, two: &str) -> Known {
    let names = [("1", one), ("2", two)].map(|(name, keys)| (name.to_owned(), keys.to_owned()));
    Known {
        keys: names.into(),
        ..Known::default()
    }
}

/// The desktop has taken F and H.
const BOTH: &str = "taken\n1 CTRL+SHIFT+f\n2 CTRL+SHIFT+h\n";

fn plasma() -> Known {
    Known {
        notes_refusals: true,
        ..Known::default()
    }
}

#[tokio::test(flavor = "current_thread")]
async fn the_first_start_does_not_ask_and_does_not_complain() {
    let Some(mut s) = Scene::start("greet", Known::default(), "", &["Ctrl+Shift+F"]).await else {
        return;
    };
    assert_eq!(s.hears().await, ["?1"]);
    // It is said once. Settings show at every start that it does not work.
    s.restart(&["Ctrl+Shift+F"]).await;
    assert!(s.hears().await.is_empty());
    assert_eq!((s.dialogs(), s.off()), (0, vec![1]));
    s.choose(&["Ctrl+Shift+F"], &[1], None).await;
    assert!(s.off().is_empty());
}

/// Plasma notes a refusal and then says yes without keys, at once and for ever.
#[tokio::test(flavor = "current_thread")]
async fn a_refused_shortcut_is_asked_for_again_and_works_once() {
    let Some(s) = Scene::start("refused", plasma(), "", &[]).await else {
        return;
    };
    let heard = s
        .choose(&["Ctrl+Shift+F"], &[1], Some(User::Cancels(1)))
        .await;
    assert!(matches!(&heard[..], [one] if one.starts_with("!1") && one.contains("not allowed")));
    assert_eq!(s.dialogs(), 1);
    let heard = s.choose(&["Ctrl+Shift+F"], &[1], None).await;
    assert_eq!(heard, ["1=CommandOrControl+Shift+F"]);
    assert_eq!(s.dialogs(), 2);
    assert_eq!(s.press("Ctrl+Shift+f").await, ["press 1"]);
}

/// Both desktops keep the old keys under a name that they know, without a word.
#[tokio::test(flavor = "current_thread")]
async fn other_keys_for_a_shortcut_are_asked_for() {
    let notes = "taken\n1 CTRL+SHIFT+f\n";
    let known = Known {
        keys: HashMap::from([("1".into(), "Ctrl+Shift+f".into())]),
        ..plasma()
    };
    let Some(s) = Scene::start("other", known, notes, &["Ctrl+Shift+F"]).await else {
        return;
    };
    assert_eq!(s.hears().await, ["1=CommandOrControl+Shift+F"]);
    assert_eq!(s.dialogs(), 0);
    let heard = s.choose(&["Ctrl+Shift+P"], &[1], None).await;
    assert_eq!(heard, ["1=CommandOrControl+Shift+P"]);
    assert_eq!(s.dialogs(), 1);
    assert_eq!(s.press("Ctrl+Shift+p").await, ["press 1"]);
    assert!(s.press("Ctrl+Shift+f").await.is_empty());
    assert_eq!(taken(&s.file, &keys(&["Ctrl+Shift+P"])).len(), 1);
}

/// GNOME 50 answers Cancel with 2, which means any failure.
#[tokio::test(flavor = "current_thread")]
async fn cancel_for_one_shortcut_leaves_the_other_working() {
    let Some(s) = Scene::start("second", Known::default(), "", &[]).await else {
        return;
    };
    let heard = s.choose(&["Ctrl+Shift+F"], &[1], None).await;
    assert_eq!(heard, ["1=CommandOrControl+Shift+F"]);
    let both = ["Ctrl+Shift+F", "Ctrl+Shift+H"];
    let heard = s.choose(&both, &[2], Some(User::Cancels(2))).await;
    let [refused, works] = &heard[..] else {
        panic!("{heard:?}");
    };
    assert!(
        refused.starts_with("!2") && refused.contains("not allowed"),
        "{refused}"
    );
    assert_eq!(works, "1=CommandOrControl+Shift+F");
    assert_eq!(s.dialogs(), 2);
    assert_eq!(s.press("Ctrl+Shift+f").await, ["press 1"]);
    // The user knows about the other one, and is not asked again until they choose it.
    assert!(is_told(&s.file, &vec![keys(&both)[1]]));
    assert!(s.follow(&["", H]).await.is_empty());
    assert_eq!((s.dialogs(), s.bound()), (2, vec![]));
}

#[tokio::test(flavor = "current_thread")]
async fn a_known_shortcut_that_is_lost_with_a_refused_one_is_told_and_tried_again() {
    let known = knows("Ctrl+Shift+f", "Ctrl+Shift+h");
    let Some(s) = Scene::start("lost", known, BOTH, &[F, H]).await else {
        return;
    };
    assert_eq!(s.hears().await, [works(1, F), works(2, H)]);
    s.mock.0.lock().unwrap().fails = true;
    let heard = s.choose(&[F, P], &[2], Some(User::Cancels(1))).await;
    let [refused, lost] = &heard[..] else {
        panic!("{heard:?}");
    };
    assert!(refused.starts_with("!2") && refused.contains("not allowed"));
    assert!(lost.starts_with("!1") && lost.contains("refused it"));
    assert_eq!((s.bound(), s.noted(&[F])), (vec![], 1));
    s.mock.0.lock().unwrap().fails = false;
    let heard = s.choose(&[F, P], &[2], None).await;
    assert_eq!(heard, [works(1, F), works(2, P)]);
}

#[tokio::test(flavor = "current_thread")]
async fn keys_that_the_user_changes_in_the_desktop_are_followed() {
    let Some(s) = Scene::start("edited", Known::default(), "", &[]).await else {
        return;
    };
    let edited = User::Edits("Press <Control><Shift>j");
    let heard = s.choose(&["Ctrl+Shift+H"], &[1], Some(edited)).await;
    assert_eq!(heard, ["1=CommandOrControl+Shift+J"]);
    // The settings follow, which is no choice.
    assert!(s.follow(&["Ctrl+Shift+J"]).await.is_empty());
    assert_eq!((s.dialogs(), s.mock.0.lock().unwrap().asked), (1, 1));

    assert_eq!(s.set(1, "Press <Super>k").await, ["1=Super+K"]);
    assert_eq!(taken(&s.file, &keys(&["Super+K"])).len(), 1);
    let gone = s.set(1, "").await;
    assert!(
        matches!(&gone[..], [one] if one.contains("taken away")),
        "{gone:?}"
    );
}

/// Hyprland shows no dialog; the user binds keys to the name there, so the name must stay.
#[tokio::test(flavor = "current_thread")]
async fn a_desktop_that_never_asks_keeps_the_plain_name() {
    let known = Known {
        never_asks: true,
        ..Known::default()
    };
    let Some(mut s) = Scene::start("never", known, "", &[]).await else {
        return;
    };
    let heard = s.choose(&["Ctrl+Shift+F"], &[1], None).await;
    assert!(
        matches!(&heard[..], [one] if one.contains("settings of the desktop")),
        "{heard:?}"
    );
    let names = || -> Vec<HashSet<String>> {
        let known = s.mock.0.lock().unwrap();
        let open = known.open.iter();
        open.map(|(_, names)| names.iter().cloned().collect())
            .collect()
    };
    assert_eq!(names(), [HashSet::from(["1".to_owned()])]);
    // Other keys, and one more.
    for (now, chosen, heard) in [(&[P, ""], 1, 1), (&[P, H], 2, 1), (&[P, J], 2, 1)] {
        let told = s.choose(now, &[chosen], None).await;
        assert_eq!(told.len(), heard, "{told:?}");
        assert!(told[0].starts_with(&format!("!{chosen}")), "{told:?}");
    }
    let both = HashSet::from(["1".to_owned(), "2".to_owned()]);
    assert_eq!((names(), s.noted(&[P, J])), (vec![both], 2));

    // It does not say whether they have keys, so at a start nobody says that they do not work.
    s.restart(&[P, J]).await;
    assert!(s.hears().await.is_empty());
    assert_eq!((s.bound(), s.off()), (vec![1, 2], vec![]));
    // Neither does anybody after a choice of the other one.
    let keys = ("1".to_owned(), P.to_owned());
    s.mock.0.lock().unwrap().keys.extend([keys]);
    assert_eq!(s.press(P).await, ["press 1"]);
    s.choose(&[P, H], &[2], None).await;
    assert_eq!(s.off(), [2]);
}

/// The panel's shortcut waits, as at first. Whatever happens to the other one, it is not asked for.
#[tokio::test(flavor = "current_thread")]
async fn one_that_waits_is_asked_for_only_when_it_is_chosen() {
    let notes = "taken\n2 CTRL+SHIFT+h\ntold\n1 CTRL+SHIFT+f\n";
    let mut known = knows("", "Ctrl+Shift+j");
    known.keys.remove("1");
    let Some(s) = Scene::start("waits", known, notes, &[F, H]).await else {
        return;
    };
    // It has other keys in the desktop since the last time, and the settings follow.
    assert_eq!(s.hears().await, [works(2, J)]);
    assert!(s.follow(&[F, J]).await.is_empty());
    assert_eq!((s.dialogs(), s.bound()), (0, vec![2]));
    // The same with a dialog.
    let edited = User::Edits("Press <Control><Shift>k");
    let heard = s.choose(&[F, P], &[2], Some(edited)).await;
    assert_eq!(heard, [works(2, K)]);
    assert!(s.follow(&[F, K]).await.is_empty());
    assert_eq!((s.dialogs(), s.bound()), (1, vec![2]));
    // It is refused, chosen again, and cleared.
    let heard = s.choose(&[F, P], &[2], Some(User::Cancels(1))).await;
    assert!(
        matches!(&heard[..], [one] if one.starts_with("!2")),
        "{heard:?}"
    );
    assert_eq!(s.choose(&[F, P], &[2], None).await, [works(2, P)]);
    assert_eq!((s.dialogs(), s.bound()), (3, vec![2]));
    assert!(s.follow(&[F]).await.is_empty());
    assert_eq!((s.dialogs(), s.bound()), (3, vec![]));
    // The keys are those of before.
    assert_eq!(s.choose(&[F], &[1], None).await, [works(1, F)]);
    assert_eq!((s.dialogs(), s.bound()), (4, vec![1]));
}

#[tokio::test(flavor = "current_thread")]
async fn one_answer_can_change_both() {
    let known = knows("Ctrl+Shift+j", "Ctrl+Shift+k");
    let Some(s) = Scene::start("both", known, BOTH, &[F, H]).await else {
        return;
    };
    assert_eq!(s.hears().await, [works(1, J), works(2, K)]);
    // The settings follow one after the other, and neither is a choice.
    assert!(s.follow(&[J, H]).await.is_empty());
    assert!(s.follow(&[J, K]).await.is_empty());
    let asked = || s.mock.0.lock().unwrap().asked;
    assert_eq!((s.dialogs(), asked(), s.noted(&[J, K])), (0, 1, 2));
    // Nor when the user chooses the other one meanwhile.
    assert_eq!(
        s.choose(&[F, P], &[2], None).await,
        [works(1, J), works(2, P)]
    );
    assert_eq!((s.dialogs(), s.bound()), (1, vec![1, 2]));
    // Clearing one keeps the other, without a question.
    assert_eq!(s.follow(&[J]).await, [works(1, J)]);
    assert_eq!((s.dialogs(), s.bound()), (1, vec![1]));
}

/// The notes tell what the desktop has when no session does.
#[tokio::test(flavor = "current_thread")]
async fn a_choice_without_a_session_keeps_the_other_shortcut() {
    let known = knows("Ctrl+Shift+f", "Ctrl+Shift+h");
    let Some(s) = Scene::start("early", known, BOTH, &[F, H]).await else {
        return;
    };
    // While the known ones are asked for.
    s.mock.asked(1).await;
    let now = [F, P];
    let heard = s.choose(&now, &[2], None).await;
    assert_eq!(heard, [works(1, F), works(1, F), works(2, P)]);
    assert_eq!((s.bound(), s.noted(&now)), (vec![1, 2], 2));
    assert_eq!(s.dialogs(), 1);

    // The portal ends during the dialog. That may still be open, so it does not come up anew.
    let asked = s.mock.0.lock().unwrap().asked;
    let now = [F, J];
    s.wants.send(wish(&now, &[2])).unwrap();
    s.mock.asked(asked + 1).await;
    assert_eq!(s.dialogs(), 2);
    s.end_portal().await;
    let _portal = s.mock.start(&s.bus).await;
    s.mock.asked(asked + 2).await;
    let heard = s.hears().await;
    assert!(
        matches!(&heard[..], [stopped, one] if stopped.starts_with("!2")
            && stopped.contains("stopped asking") && *one == works(1, F)),
        "{heard:?}"
    );
    assert_eq!((s.bound(), s.dialogs()), (vec![1], 2));
}

/// Only the one that was chosen cannot be had now; the other one comes back with the portal.
#[tokio::test(flavor = "current_thread")]
async fn a_choice_without_a_portal_is_answered_and_asks_nobody_later() {
    let known = knows("Ctrl+Shift+f", "Ctrl+Shift+h");
    let Some(s) = Scene::start("away", known, BOTH, &[F, H]).await else {
        return;
    };
    assert_eq!(s.hears().await, [works(1, F), works(2, H)]);
    s.end_portal().await;
    assert!(s.hears().await.is_empty());
    let heard = s.choose(&[F, P], &[2], None).await;
    assert!(
        matches!(&heard[..], [one] if one.starts_with("!2") && one.contains("no shortcuts")),
        "{heard:?}"
    );
    let _portal = s.mock.start(&s.bus).await;
    let mut heard = s.hears().await;
    heard.sort();
    assert_eq!(heard, [works(1, F), "?2".to_owned()]);
    assert_eq!((s.dialogs(), s.bound()), (0, vec![1]));
}

#[tokio::test(flavor = "current_thread")]
async fn without_a_portal_settings_show_what_does_not_work() {
    let Some(mut s) = Scene::start("none", Known::default(), "", &[]).await else {
        return;
    };
    s.end_portal().await;
    s.restart(&["", P]).await;
    let heard = s.hears().await;
    assert!(is_refused(&heard, &[2], "no shortcuts"), "{heard:?}");
    s.restart(&["", P]).await;
    assert!(s.hears().await.is_empty(), "told once");
    assert_eq!(s.off(), [2]);
}

/// One without keys does not make the other one look refused.
#[tokio::test(flavor = "current_thread")]
async fn a_new_name_is_enough_where_the_other_shortcut_has_no_keys() {
    let known = Known {
        trusts: true,
        ..knows("", "Ctrl+Shift+h")
    };
    // The second was cleared once, and the desktop remembers its old keys.
    let notes = "taken\n1 CTRL+SHIFT+f\ntold\n1 CTRL+SHIFT+f\n";
    let Some(s) = Scene::start("trusts", known, notes, &[F]).await else {
        return;
    };
    s.mock.asked(1).await;
    s.mock.0.lock().unwrap().keys = knows("", "Ctrl+Shift+h").keys;
    assert_eq!(s.choose(&[F, P], &[2], None).await, [works(2, P)]);
    assert_eq!(s.bound(), [1, 2]);
    assert_eq!(s.mock.0.lock().unwrap().asked, 3);
}

/// Remembers the shortcuts 1 and 2 with these keys, as GNOME 50.
fn gnome(one: &str, two: &str) -> Known {
    Known {
        back: "gnome",
        needs_name: true,
        ..knows(one, two)
    }
}

/// The same, as Plasma 6.
fn kde(one: &str, two: &str) -> Known {
    Known {
        back: "kde",
        ..Known {
            notes_refusals: true,
            ..gnome(one, two)
        }
    }
}

const ONE: &str = "Ctrl+Shift+f";
const TWO: &str = "Ctrl+Shift+h";

/// Whether this is all that was heard: about each of these ids that it does not work, with these words.
fn is_refused(heard: &[String], ids: &[u16], words: &str) -> bool {
    let is_it = |(heard, id): (&String, &u16)| {
        heard.starts_with(&format!("!{id}")) && heard.contains(words)
    };
    heard.len() == ids.len() && heard.iter().zip(ids).all(is_it)
}

/// GNOME leaves it out of every answer, and never asks about its name again.
#[tokio::test(flavor = "current_thread")]
async fn a_shortcut_that_was_cleared_in_gnome_can_be_chosen_again() {
    for hides in [false, true] {
        let known = Known {
            hides,
            ..gnome("", TWO)
        };
        let Some(s) = Scene::start(&format!("cleared-{hides}"), known, BOTH, &[F, H]).await else {
            return;
        };
        let heard = s.hears().await;
        assert!(is_refused(&heard[..1], &[1], "no keys"), "{heard:?}");
        assert_eq!(heard[1..], [works(2, H)]);
        assert_eq!(
            s.choose(&[F, H], &[1], None).await,
            [works(2, H), works(1, F)]
        );
        assert_eq!((s.dialogs(), s.bound()), (1, vec![1, 2]));
        assert_eq!(s.press(ONE).await, ["press 1"]);
    }
}

/// It stays in the session, so keys that it gets later in the desktop are heard of.
#[tokio::test(flavor = "current_thread")]
async fn a_cleared_shortcut_that_gets_keys_in_the_desktop_is_followed() {
    let Some(mut s) = Scene::start("regain", gnome(ONE, TWO), BOTH, &[F, H]).await else {
        return;
    };
    assert_eq!(s.hears().await, [works(1, F), works(2, H)]);
    let heard = s.set(1, "").await;
    assert!(is_refused(&heard, &[1], "taken away"), "{heard:?}");
    s.restart(&[F, H]).await;
    assert_eq!(s.hears().await, [works(2, H)], "the user knows about 1");
    assert_eq!(s.set(1, "Press <Control><Shift>j").await, [works(1, J)]);
    s.restart(&[J, H]).await;
    assert_eq!(s.hears().await, [works(1, J), works(2, H)]);
    assert_eq!(s.dialogs(), 0);
}

#[tokio::test(flavor = "current_thread")]
async fn a_shortcut_that_is_cleared_meanwhile_is_told_and_can_be_chosen_again() {
    for known in [gnome(ONE, TWO), kde(ONE, TWO)] {
        let test = format!("meanwhile-{}", known.back);
        let Some(s) = Scene::start(&test, known, BOTH, &[F, H]).await else {
            return;
        };
        assert_eq!(s.hears().await, [works(1, F), works(2, H)]);
        let heard = s.set(1, "").await;
        assert!(is_refused(&heard, &[1], "taken away"), "{heard:?}");
        let heard = s.choose(&[F, H], &[1], None).await;
        assert_eq!(heard, [works(2, H), works(1, F)]);
        assert_eq!((s.dialogs(), s.bound()), (1, vec![1, 2]));
        assert_eq!(s.press(ONE).await, ["press 1"]);
    }
}

/// Every start opened a dialog.
#[tokio::test(flavor = "current_thread")]
async fn shortcuts_that_were_removed_in_the_desktop_ask_nobody() {
    for back in ["gnome", "kde"] {
        let mut known = gnome("", "");
        (known.back, known.keys) = (back, HashMap::new());
        let Some(mut s) = Scene::start(&format!("removed-{back}"), known, BOTH, &[F, H]).await
        else {
            return;
        };
        let heard = s.hears().await;
        assert!(is_refused(&heard, &[1, 2], "was removed"), "{heard:?}");
        assert!(heard[0].contains("choose it once more"));
        s.restart(&[F, H]).await;
        assert!(s.hears().await.is_empty(), "told once");
        assert_eq!((s.dialogs(), s.bound()), (0, vec![]));
        // Only the chosen one is asked for.
        assert_eq!(s.choose(&[F, H], &[2], None).await, [works(2, H)]);
        assert_eq!((s.dialogs(), s.bound()), (1, vec![2]));
        s.restart(&[F, H]).await;
        assert_eq!(s.hears().await, [works(2, H)]);
        assert_eq!(s.dialogs(), 1);
    }
}

/// A desktop that does not say what it knows can ask at a start, but not at the next one.
#[tokio::test(flavor = "current_thread")]
async fn a_dialog_that_nobody_wanted_comes_only_once() {
    let known = Known {
        next: Some(User::Cancels(2)),
        ..Known::default()
    };
    let Some(mut s) = Scene::start("unasked", known, BOTH, &[F, H]).await else {
        return;
    };
    let heard = s.hears().await;
    assert!(is_refused(&heard, &[1, 2], "not allowed"), "{heard:?}");
    assert_eq!(s.dialogs(), 1);
    s.restart(&[F, H]).await;
    assert!(s.hears().await.is_empty());
    assert_eq!(s.dialogs(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn removing_all_meanwhile_is_told() {
    let Some(mut s) = Scene::start("all", gnome(ONE, TWO), BOTH, &[F, H]).await else {
        return;
    };
    assert_eq!(s.hears().await, [works(1, F), works(2, H)]);
    s.mock.remove_all(&s.portal).await;
    let heard = s.hears().await;
    assert!(is_refused(&heard, &[1, 2], "taken away"), "{heard:?}");
    s.restart(&[F, H]).await;
    assert!(s.hears().await.is_empty());
    assert_eq!(s.dialogs(), 0);
}

/// An answer to a dialog whose session is closed makes the portal of GNOME crash.
#[tokio::test(flavor = "current_thread")]
async fn a_choice_during_a_dialog_waits_for_the_answer() {
    let Some(s) = Scene::start("busy", gnome(ONE, TWO), BOTH, &[F, H]).await else {
        return;
    };
    assert_eq!(s.hears().await, [works(1, F), works(2, H)]);
    let calm = |dialogs| {
        let known = s.mock.0.lock().unwrap();
        assert_eq!((known.dialogs, known.waits.len()), (dialogs, 1));
        assert!(!known.crashed);
    };
    // Other keys for the same one.
    assert!(s.choose(&[P, H], &[1], Some(User::Waits)).await.is_empty());
    let heard = s.choose(&[K, H], &[1], None).await;
    assert!(is_refused(&heard, &[1], "still asks"), "{heard:?}");
    calm(1);
    s.mock.0.lock().unwrap().next = Some(User::Waits);
    s.decide(None);
    // Nothing about the keys that are not wished any more.
    assert_eq!(s.hears().await, [works(2, H)]);
    calm(2);
    // The same keys again are the same question, and one that is chosen for the other waits too.
    let heard = s.choose(&[K, J], &[1, 2], None).await;
    assert!(is_refused(&heard, &[1, 2], "still asks"), "{heard:?}");
    calm(2);
    s.decide(None);
    let heard = s.hears().await;
    assert_eq!(heard, [works(1, K), works(1, K), works(2, J)]);
    assert_eq!((s.dialogs(), s.bound()), (3, vec![1, 2]));
    assert_eq!(s.noted(&[K, J]), 2);

    // It is cleared while the desktop asks for it.
    assert!(s.choose(&[F, J], &[1], Some(User::Waits)).await.is_empty());
    assert!(s.choose(&["", J], &[1], None).await.is_empty());
    calm(4);
    s.decide(None);
    assert_eq!(s.hears().await, [works(2, J), works(2, J)]);
    assert_eq!((s.dialogs(), s.bound()), (4, vec![2]));
    assert!(!s.mock.0.lock().unwrap().crashed);
}

/// They used to wait for the answer, and then stopped what had begun meanwhile.
#[tokio::test(flavor = "current_thread")]
async fn a_shortcut_works_during_a_dialog() {
    let Some(s) = Scene::start("during", kde(ONE, TWO), BOTH, &[F, H]).await else {
        return;
    };
    assert_eq!(s.hears().await, [works(1, F), works(2, H)]);
    assert!(s.choose(&[P, H], &[1], Some(User::Waits)).await.is_empty());
    assert_eq!(s.press(TWO).await, ["press 2"]);
    s.decide(None);
    assert_eq!(s.hears().await, [works(2, H), works(1, P)]);
}

/// The back end has the keys, and forgets them when it ends.
#[tokio::test(flavor = "current_thread")]
async fn a_back_end_that_starts_again_gets_the_shortcuts() {
    for known in [gnome(ONE, TWO), kde(ONE, TWO)] {
        let test = format!("back-{}", known.back);
        let Some(s) = Scene::start(&test, known, BOTH, &[F, H]).await else {
            return;
        };
        let both = [works(1, F), works(2, H)];
        assert_eq!(s.hears().await, both);
        s.mock.end_back().await;
        assert_eq!(s.hears().await, both);
        assert_eq!(s.press(ONE).await, ["press 1"]);
        assert_eq!(s.mock.0.lock().unwrap().asked, 2);

        // It cannot start for a while.
        s.mock.0.lock().unwrap().broken = true;
        s.mock.end_back().await;
        let heard = s.hears().await;
        assert!(is_refused(&heard, &[1, 2], "refused it"), "{heard:?}");
        s.mock.0.lock().unwrap().broken = false;
        s.mock.start_back().await.unwrap();
        assert_eq!(s.hears().await, both);
        assert_eq!(s.press(TWO).await, ["press 2"]);
        assert_eq!(s.dialogs(), 0);
    }
}

/// The next front end knows the program only by the name that it is given, and the back end still has
/// the session of the last one, which GNOME goes on naming.
#[tokio::test(flavor = "current_thread")]
async fn a_front_end_that_starts_again_alone_gets_the_shortcuts() {
    for known in [gnome(ONE, TWO), kde(ONE, TWO)] {
        let test = format!("front-{}", known.back);
        let Some(mut s) = Scene::start(&test, known, BOTH, &[F, H]).await else {
            return;
        };
        let both = [works(1, F), works(2, H)];
        assert_eq!(s.hears().await, both);
        for _ in 0..2 {
            s.end_front().await;
            s.portal = s.mock.start(&s.bus).await;
            assert_eq!(s.hears().await, both);
            assert_eq!(s.press(ONE).await, ["press 1"]);
            assert_eq!((s.dialogs(), s.bound()), (0, vec![1, 2]));
        }
    }
}

/// Nobody knows then whether the dialog is still there.
#[tokio::test(flavor = "current_thread")]
async fn a_dialog_whose_portal_ends_does_not_come_again() {
    for ends_back in [false, true] {
        let test = format!("cut-{ends_back}");
        let Some(mut s) = Scene::start(&test, gnome(ONE, TWO), BOTH, &[F, H]).await else {
            return;
        };
        assert_eq!(s.hears().await, [works(1, F), works(2, H)]);
        assert!(s.choose(&[P, H], &[1], Some(User::Waits)).await.is_empty());
        let heard = s.choose(&[P, J], &[2], None).await;
        assert!(is_refused(&heard, &[2], "still asks"), "{heard:?}");
        if ends_back {
            s.mock.end_back().await;
        } else {
            s.end_front().await;
            s.portal = s.mock.start(&s.bus).await;
        }
        let heard = s.hears().await;
        let words = "stopped asking";
        assert!(is_refused(&heard[..3], &[1, 2, 2], words), "{heard:?}");
        // The desktop was not asked about the second yet.
        assert!(heard[2].ends_with("goes on working"), "{heard:?}");
        assert_eq!(heard[3..], [keeps(2, H)]);
        assert_eq!((s.dialogs(), s.off()), (1, vec![1]));
        assert!(!s.mock.0.lock().unwrap().crashed);
        let heard = s.choose(&[P, H], &[1], None).await;
        assert_eq!(heard, [works(2, H), works(1, P)]);
        assert_eq!(s.dialogs(), 2);
    }
}

/// Not by itself, and not at the next start.
#[tokio::test(flavor = "current_thread")]
async fn a_dialog_that_nobody_wanted_does_not_come_again_when_its_portal_ends() {
    for ends_back in [false, true] {
        let mut known = gnome("", "");
        (known.keys, known.hides) = (HashMap::new(), true);
        known.next = Some(User::Waits);
        let test = format!("cut-unasked-{ends_back}");
        let Some(mut s) = Scene::start(&test, known, BOTH, &[F, H]).await else {
            return;
        };
        assert!(s.hears().await.is_empty());
        assert_eq!(s.dialogs(), 1);
        if ends_back {
            s.mock.end_back().await;
        } else {
            s.end_front().await;
            s.portal = s.mock.start(&s.bus).await;
        }
        let heard = s.hears().await;
        assert!(is_refused(&heard, &[1, 2], "stopped asking"), "{heard:?}");
        s.mock.0.lock().unwrap().waits.clear();
        s.restart(&[F, H]).await;
        assert!(s.hears().await.is_empty());
        assert_eq!(s.dialogs(), 1);
        assert_eq!(s.choose(&[F, H], &[1], None).await, [works(1, F)]);
    }
}

/// When the dialog is answered, GNOME gives the keys to the old session, which it names first.
#[tokio::test(flavor = "current_thread")]
async fn a_dialog_that_outlives_its_portal_takes_no_shortcut_away() {
    for desktop in [gnome, kde] {
        for chooses_first in [false, true] {
            let known = desktop(ONE, TWO);
            let test = format!("outlives-{}-{chooses_first}", known.back);
            let Some(mut s) = Scene::start(&test, known, BOTH, &[F, H]).await else {
                return;
            };
            assert_eq!(s.hears().await, [works(1, F), works(2, H)]);
            assert!(s.choose(&[P, H], &[1], Some(User::Waits)).await.is_empty());
            s.end_front().await;
            s.portal = s.mock.start(&s.bus).await;
            let heard = s.hears().await;
            assert!(is_refused(&heard[..1], &[1], "stopped asking"), "{heard:?}");
            if s.mock.0.lock().unwrap().back == "gnome" {
                assert_eq!(heard[1..], [works(2, H)]);
            } else {
                assert!(heard[1].ends_with("goes on working"), "{heard:?}");
                assert_eq!(heard[2..], [works(2, H), keeps(1, F)]);
            }
            // The dialog is still there, so its session must be.
            assert_eq!(s.mock.0.lock().unwrap().open.len(), 2);
            s.decide(None);
            let mut expected = vec![works(2, H)];
            if chooses_first {
                expected.push(works(1, P));
                assert_eq!(s.choose(&[P, H], &[1], None).await, expected);
            }
            // The first press does what it should, and GNOME is asked anew without the old session.
            let is_gnome = s.mock.0.lock().unwrap().back == "gnome";
            if !is_gnome {
                expected.clear();
            }
            // In the order of the settings now.
            expected.push("press 2".into());
            expected.reverse();
            if is_gnome && !chooses_first {
                // The answer counts after all.
                expected.push(works(1, P));
            }
            assert_eq!(s.press(TWO).await, expected);
            assert_eq!(s.press(TWO).await, ["press 2"]);
            if !is_gnome && !chooses_first {
                let heard = s.choose(&[P, H], &[1], None).await;
                assert_eq!(heard, [works(2, H), works(1, P)]);
            }
            assert_eq!(s.press("Ctrl+Shift+p").await, ["press 1"]);
            if is_gnome {
                assert_eq!(s.bound(), [1, 2]);
            }
            assert!(!s.mock.0.lock().unwrap().crashed);
        }
    }
}

/// It would crash and start for ever, and nobody would know why nothing works.
async fn a_portal_that_ends_at_every_request(ends_back: bool) {
    let known = Known {
        is_mute: true,
        ..gnome(ONE, TWO)
    };
    let test = format!("dies-{ends_back}");
    let Some(mut s) = Scene::start(&test, known, BOTH, &[F, H]).await else {
        return;
    };
    for times in 1..=TRIES {
        s.mock.asked(times).await;
        if ends_back {
            s.mock.end_back().await;
        } else {
            s.end_front().await;
            s.portal = s.mock.start(&s.bus).await;
        }
    }
    let heard = s.hears().await;
    assert!(is_refused(&heard, &[1, 2], "keeps ending"), "{heard:?}");
    // Another program starts it.
    let _ = s.mock.start_back().await;
    assert!(s.follow(&[F, H]).await.is_empty());
    assert_eq!(s.mock.0.lock().unwrap().asked, TRIES);
    // The next choice is one more try.
    s.wants.send(wish(&[F, H], &[1])).unwrap();
    s.mock.asked(TRIES + 1).await;
    s.mock.end_back().await;
    let heard = s.hears().await;
    assert!(is_refused(&heard, &[1], "stopped asking"), "{heard:?}");
    s.mock.0.lock().unwrap().is_mute = false;
    let heard = s.choose(&[F, H], &[1], None).await;
    assert_eq!(heard, [works(2, H), works(1, F)]);
    assert_eq!(s.dialogs(), 0);
    assert_eq!(s.press(TWO).await, ["press 2"]);
}

#[tokio::test(flavor = "current_thread")]
async fn a_back_end_that_ends_at_every_request_is_left_alone() {
    a_portal_that_ends_at_every_request(true).await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_front_end_that_ends_at_every_request_is_left_alone() {
    a_portal_that_ends_at_every_request(false).await;
}

/// The description of the signal allows it, though GNOME and Plasma name all.
#[tokio::test(flavor = "current_thread")]
async fn a_desktop_can_name_only_the_shortcut_that_changed() {
    let Some(s) = Scene::start("only", knows(ONE, TWO), BOTH, &[F, H]).await else {
        return;
    };
    assert_eq!(s.hears().await, [works(1, F), works(2, H)]);
    let news = {
        let mut known = s.mock.0.lock().unwrap();
        known.keys.insert("1".into(), "Ctrl+Shift+j".into());
        vec![(known.open[0].0.clone(), known.shown(&["1".into()]))]
    };
    s.mock.tell_changes(&s.portal, news).await;
    assert_eq!(s.hears().await, [works(1, J)]);
    assert_eq!(s.press(TWO).await, ["press 2"]);
}

/// What was told once about the same keys does not hide it.
#[tokio::test(flavor = "current_thread")]
async fn a_shortcut_that_worked_meanwhile_is_told_again() {
    let notes = format!("{BOTH}told\n1 CTRL+SHIFT+f\n2 CTRL+SHIFT+h\n");
    let Some(mut s) = Scene::start("again", kde(ONE, TWO), &notes, &[F, H]).await else {
        return;
    };
    assert_eq!(s.hears().await, [works(1, F), works(2, H)]);
    (s.mock.0.lock().unwrap().keys).insert("1".into(), String::new());
    for heard in [1, 0] {
        s.restart(&[F, H]).await;
        let all = s.hears().await;
        assert!(
            is_refused(&all[..heard], &[1][..heard], "no keys"),
            "{all:?}"
        );
        assert_eq!(all[heard..], [works(2, H)]);
    }
}

/// Plasma 5.27 takes none, says yes, and opens its settings each time.
#[tokio::test(flavor = "current_thread")]
async fn a_desktop_that_takes_none_is_asked_once() {
    let mut known = kde("", "");
    (known.keys, known.takes_none) = (HashMap::new(), true);
    let Some(s) = Scene::start("none", known, "", &[]).await else {
        return;
    };
    let heard = s.choose(&[F], &[1], None).await;
    assert!(is_refused(&heard, &[1], "did not take it"), "{heard:?}");
    assert_eq!(s.mock.0.lock().unwrap().asked, 1);
}

/// The old keys were gone after that, and the settings showed the new ones.
#[tokio::test(flavor = "current_thread")]
async fn a_change_that_is_refused_leaves_the_old_keys() {
    for known in [gnome(ONE, TWO), kde(ONE, TWO)] {
        let test = format!("change-{}", known.back);
        let Some(mut s) = Scene::start(&test, known, BOTH, &[F, H]).await else {
            return;
        };
        assert_eq!(s.hears().await, [works(1, F), works(2, H)]);
        for dialogs in 1..3 {
            let heard = s.choose(&[P, H], &[1], Some(User::Cancels(2))).await;
            assert!(is_refused(&heard[..1], &[1], "not allowed"), "{heard:?}");
            assert!(heard[0].contains("goes on working"), "{heard:?}");
            assert_eq!(heard[1..], [works(2, H), keeps(1, F)]);
            // The settings follow, and nobody is asked again.
            assert!(s.follow(&[F, H]).await.is_empty());
            assert_eq!((s.dialogs(), s.bound()), (dialogs, vec![1, 2]));
            assert_eq!((s.off(), s.noted(&[F, H])), (vec![], 2));
            assert_eq!(s.press(ONE).await, ["press 1"]);
            assert!(s.press("Ctrl+Shift+p").await.is_empty());
        }
        s.restart(&[F, H]).await;
        assert_eq!(s.hears().await, [works(1, F), works(2, H)]);
        // The next answer is yes, and the desktop forgets the old keys.
        assert_eq!(
            s.choose(&[P, H], &[1], None).await,
            [works(2, H), works(1, P)]
        );
        assert!(s.press(ONE).await.is_empty());
        assert_eq!(s.press("Ctrl+Shift+p").await, ["press 1"]);
        assert_eq!((s.dialogs(), s.bound()), (3, vec![1, 2]));
        assert_eq!(s.mock.0.lock().unwrap().keys.len(), 2);
    }
}

/// Where the desktop does not know them any more, they cannot be had without another dialog.
#[tokio::test(flavor = "current_thread")]
async fn old_keys_that_are_gone_with_a_refused_change_are_told() {
    let Some(s) = Scene::start("gone", gnome(ONE, TWO), BOTH, &[F, H]).await else {
        return;
    };
    assert_eq!(s.hears().await, [works(1, F), works(2, H)]);
    // GNOME keeps the keys, but not the name.
    s.mock.0.lock().unwrap().keys.remove("1");
    let heard = s.choose(&[P, H], &[1], Some(User::Cancels(2))).await;
    assert!(is_refused(&heard[..1], &[1], "is gone too"), "{heard:?}");
    assert_eq!(heard[1..], [works(2, H)]);
    assert_eq!((s.dialogs(), s.bound(), s.off()), (1, vec![2], vec![1]));
}

/// Settings took them for right, and choosing the same keys again did nothing.
#[tokio::test(flavor = "current_thread")]
async fn plasma_in_another_language_is_followed() {
    let known = Known {
        is_german: true,
        ..kde(ONE, TWO)
    };
    let Some(mut s) = Scene::start("german", known, BOTH, &[F, H]).await else {
        return;
    };
    assert_eq!(s.hears().await, [works(1, F), works(2, H)]);
    let edited = User::Edits("Ctrl+Shift+k");
    let heard = s.choose(&[P, H], &[1], Some(edited)).await;
    assert_eq!(heard, [works(2, H), works(1, K)]);
    assert!(s.follow(&[K, H]).await.is_empty());
    assert_eq!(s.set(1, "Ctrl+Shift+j").await, [works(1, J)]);
    assert!(s.follow(&[J, H]).await.is_empty());
    s.restart(&[J, H]).await;
    assert_eq!(s.hears().await, [works(1, J), works(2, H)]);
    assert_eq!((s.dialogs(), s.off()), (1, vec![]));
}

/// GNOME says `Press %s` in the language of the desktop: in Bulgarian, Japanese and Uzbek like this.
#[tokio::test(flavor = "current_thread")]
async fn gnome_in_another_language_is_followed() {
    let sentences = ["Натиснете „%s“", "%s を押す", "%sni bosing"];
    for (i, sentence) in sentences.into_iter().enumerate() {
        let known = Known {
            sentence,
            ..gnome(ONE, "F9")
        };
        let notes = "taken\n1 CTRL+SHIFT+f\n2 F9\n";
        let test = format!("sentence-{i}");
        let Some(mut s) = Scene::start(&test, known, notes, &[F, "F9"]).await else {
            return;
        };
        assert_eq!(s.hears().await, [works(1, F), works(2, "F9")]);
        assert!(s.off().is_empty());
        // The keys are what it remembers now, and not the ones before.
        assert_eq!(s.set(2, "F12").await, [works(2, "F12")]);
        assert!(s.follow(&[F, "F12"]).await.is_empty());
        let edited = User::Edits("F1");
        let heard = s.choose(&[F, "F8"], &[2], Some(edited)).await;
        assert_eq!(heard, [works(1, F), works(2, "F1")]);
        assert!(s.follow(&[F, "F1"]).await.is_empty());
        s.restart(&[F, "F1"]).await;
        assert_eq!(s.hears().await, [works(1, F), works(2, "F1")]);
        assert_eq!((s.dialogs(), s.off(), s.bound()), (1, vec![], vec![1, 2]));
        assert_eq!(s.press("F1").await, ["press 2"]);
        // What the settings do not take is still told.
        let heard = s.set(1, "Ctrl+at").await;
        assert!(is_refused(&heard, &[1], "shows them as <Control>at"));
    }
}

#[test]
fn keys_are_found_in_a_sentence_only_as_a_whole() {
    use super::portal::has_keys;
    for shown in ["F1 を押す", "F1ni bosing", "Натиснете „F1“"] {
        assert!(has_keys(shown, "F1"), "{shown}");
    }
    for shown in ["F12 を押す", "<Control>F1 を押す", ""] {
        assert!(!has_keys(shown, "F1"), "{shown}");
    }
    assert!(!has_keys("F1 を押す", ""));
}

/// The settings cannot show them, so they must not claim that theirs work.
#[tokio::test(flavor = "current_thread")]
async fn keys_that_cannot_be_read_are_told_and_can_be_changed() {
    for known in [gnome(ONE, TWO), kde(ONE, TWO)] {
        let test = format!("unread-{}", known.back);
        let Some(mut s) = Scene::start(&test, known, BOTH, &[F, H]).await else {
            return;
        };
        assert_eq!(s.hears().await, [works(1, F), works(2, H)]);
        let heard = s.set(1, "Ctrl+@").await;
        assert!(
            is_refused(&heard, &[1], "shows them as Ctrl+@"),
            "{heard:?}"
        );
        assert_eq!(s.off(), [1]);
        s.restart(&[F, H]).await;
        assert_eq!(s.hears().await, [works(2, H)], "told once");
        assert_eq!((s.off(), s.bound()), (vec![1], vec![1, 2]));
        // They go on after a refusal, too.
        let heard = s.choose(&[F, H], &[1], Some(User::Cancels(2))).await;
        assert!(
            is_refused(&heard[..1], &[1], "goes on working"),
            "{heard:?}"
        );
        assert_eq!(heard[1..], [works(2, H), keeps(1, F)]);
        assert_eq!((s.off(), s.bound()), (vec![1], vec![1, 2]));
        assert_eq!(
            s.choose(&[F, H], &[1], None).await,
            [works(2, H), works(1, F)]
        );
        assert_eq!((s.dialogs(), s.off()), (2, vec![]));
        assert_eq!(s.press(ONE).await, ["press 1"]);
    }
}

/// KWin takes them and never calls them.
#[tokio::test(flavor = "current_thread")]
async fn shift_with_a_digit_is_refused_on_plasma_only() {
    let digit = "Ctrl+Shift+2";
    let Some(s) = Scene::start("digit", kde(ONE, TWO), BOTH, &[F, H]).await else {
        return;
    };
    assert_eq!(s.hears().await, [works(1, F), works(2, H)]);
    let heard = s.choose(&[digit, H], &[1], None).await;
    assert!(
        is_refused(&heard[..1], &[1], "Shift with a digit"),
        "{heard:?}"
    );
    assert_eq!(heard[1..], [works(2, H), keeps(1, F)]);
    assert_eq!((s.dialogs(), s.bound(), s.off()), (0, vec![1, 2], vec![]));
    // Without keys from before.
    s.follow(&["", H]).await;
    let heard = s.choose(&["Ctrl+Shift+Plus", H], &[1], None).await;
    assert!(
        is_refused(&heard[..1], &[1], "choose other keys"),
        "{heard:?}"
    );
    assert_eq!(heard[1..], [works(2, H)]);
    assert_eq!((s.dialogs(), s.bound(), s.off()), (0, vec![2], vec![1]));

    let Some(s) = Scene::start("digit-gnome", gnome(ONE, TWO), BOTH, &[F, H]).await else {
        return;
    };
    s.hears().await;
    let heard = s.choose(&[digit, H], &[1], None).await;
    assert_eq!(heard, [works(2, H), works(1, digit)]);
}

/// An earlier version has let the desktop take them.
#[tokio::test(flavor = "current_thread")]
async fn a_dead_shortcut_from_before_is_told_at_the_start() {
    let notes = "taken\n1 CTRL+SHIFT+2\n2 CTRL+SHIFT+h\n";
    let now = ["Ctrl+Shift+2", H];
    let Some(mut s) = Scene::start("dead", kde(now[0], TWO), notes, &now).await else {
        return;
    };
    let heard = s.hears().await;
    assert!(
        is_refused(&heard[..1], &[1], "Shift with a digit"),
        "{heard:?}"
    );
    assert_eq!((&heard[1..], s.off()), (&[works(2, H)][..], vec![1]));
    s.restart(&now).await;
    assert_eq!(s.hears().await, [works(2, H)], "told once");
    assert_eq!((s.dialogs(), s.off()), (0, vec![1]));
    // Nothing goes on working after a refusal.
    let heard = s.choose(&[P, H], &[1], Some(User::Cancels(2))).await;
    assert!(is_refused(&heard[..1], &[1], ASK_AGAIN), "{heard:?}");
    assert_eq!((&heard[1..], s.off()), (&[works(2, H)][..], vec![1]));
    s.restart(&now).await;
    s.hears().await;
    let heard = s.choose(&["Ctrl+Shift+3", H], &[1], None).await;
    assert!(is_refused(&heard[..1], &[1], OTHER_KEYS), "{heard:?}");
    assert_eq!((&heard[1..], s.off()), (&[works(2, H)][..], vec![1]));
    assert_eq!((s.dialogs(), s.bound()), (1, vec![2]));
}

/// The dialog of GNOME stays when the program quits.
#[tokio::test(flavor = "current_thread")]
async fn a_dialog_that_is_answered_after_the_end_counts_at_the_next_start() {
    let mut known = gnome("", TWO);
    known.keys.remove("1");
    let notes = "taken\n2 CTRL+SHIFT+h\ntold\n1 CTRL+SHIFT+f\n";
    let Some(mut s) = Scene::start("late-yes", known, notes, &[F, H]).await else {
        return;
    };
    assert_eq!(s.hears().await, [works(2, H)]);
    assert!(s.choose(&[F, H], &[1], Some(User::Waits)).await.is_empty());
    s.restart(&[F, H]).await;
    assert_eq!(s.hears().await, [works(2, H)], "it is still open");
    assert_eq!(s.off(), [1]);
    s.decide(None);
    s.restart(&[F, H]).await;
    assert_eq!(s.hears().await, [works(2, H), works(1, F)]);
    assert_eq!((s.dialogs(), s.bound(), s.off()), (1, vec![1, 2], vec![]));
    assert_eq!(s.press(ONE).await, ["press 1"]);
}

/// Plasma forgets a shortcut that the next start does not ask for, and only the notes tell which it was.
#[tokio::test(flavor = "current_thread")]
async fn a_change_that_the_end_cut_off_leaves_the_old_keys_on_plasma() {
    let Some(mut s) = Scene::start("cut-change", kde(ONE, TWO), BOTH, &[F, H]).await else {
        return;
    };
    assert_eq!(s.hears().await, [works(1, F), works(2, H)]);
    assert!(s.choose(&[P, H], &[1], Some(User::Waits)).await.is_empty());
    s.restart(&[P, H]).await;
    let heard = s.hears().await;
    assert!(
        is_refused(&heard[..1], &[1], "goes on working"),
        "{heard:?}"
    );
    assert_eq!(heard[1..], [works(2, H), keeps(1, F)]);
    assert_eq!((s.dialogs(), s.bound(), s.off()), (1, vec![1, 2], vec![]));
    assert_eq!(s.press(ONE).await, ["press 1"]);
    // The settings may not have followed before the next end.
    s.restart(&[P, H]).await;
    assert_eq!(s.hears().await, heard);
    s.restart(&[F, H]).await;
    assert_eq!(s.hears().await, [works(1, F), works(2, H)]);
    // Now these keys are in the settings for another reason.
    s.restart(&[P, H]).await;
    assert_eq!(s.hears().await, ["?1".to_owned(), works(2, H)]);
}

/// Only the first one is asked about, and the settings have new keys for both.
#[tokio::test(flavor = "current_thread")]
async fn a_change_that_waited_behind_a_dialog_leaves_the_old_keys() {
    for desktop in [gnome, kde] {
        for quits in [false, true] {
            let known = desktop(ONE, TWO);
            let is_gnome = known.back == "gnome";
            let test = format!("behind-{}-{quits}", known.back);
            let Some(mut s) = Scene::start(&test, known, BOTH, &[F, H]).await else {
                return;
            };
            assert_eq!(s.hears().await, [works(1, F), works(2, H)]);
            assert!(s.choose(&[P, H], &[1], Some(User::Waits)).await.is_empty());
            let heard = s.choose(&[P, J], &[2], None).await;
            assert!(is_refused(&heard, &[2], "still asks"), "{heard:?}");
            let mut heard = if quits {
                s.restart(&[P, J]).await;
                s.hears().await
            } else {
                s.end_front().await;
                s.portal = s.mock.start(&s.bus).await;
                let mut heard = s.hears().await;
                let rest = heard.split_off(2);
                assert!(is_refused(&heard, &[1, 2], ASK_AGAIN), "{heard:?}");
                rest
            };
            if is_gnome && quits {
                assert_eq!(heard.remove(0), "?1");
            }
            let back: &[u16] = if is_gnome { &[2] } else { &[1, 2] };
            let rest = heard.split_off(back.len());
            assert!(is_refused(&heard, back, "goes on working"), "{heard:?}");
            let kept = [keeps(1, F), keeps(2, H)];
            assert_eq!(rest, kept[kept.len() - back.len()..]);
            assert_eq!((s.dialogs(), s.off().is_empty()), (1, !is_gnome));
            assert!(!s.mock.0.lock().unwrap().crashed);
            if !is_gnome {
                assert_eq!(s.press(ONE).await, ["press 1"]);
            } else if quits {
                // The dialog is still there.
                s.decide(None);
                s.restart(&[P, H]).await;
                let mut heard = s.hears().await;
                heard.sort();
                assert_eq!(heard, [works(1, P), works(2, H)]);
            }
            let heard = s.press(TWO).await;
            assert!(heard.contains(&"press 2".to_owned()), "{heard:?}");
        }
    }
}

/// The desktop has the new keys then. It is the program that ends before the answer comes, or the portal.
#[tokio::test(flavor = "current_thread")]
async fn a_yes_that_nobody_heard_counts_on_plasma() {
    for (one, portal_ends) in [(ONE, false), ("", false), (ONE, true)] {
        let mut known = kde(one, TWO);
        known.keys.retain(|_, keys| !keys.is_empty());
        let (notes, old) = match one {
            "" => ("taken\n2 CTRL+SHIFT+h\n", ""),
            _ => (BOTH, F),
        };
        let test = format!("unheard-{}-{portal_ends}", one.len());
        let Some(mut s) = Scene::start(&test, known, notes, &[old, H]).await else {
            return;
        };
        s.hears().await;
        assert!(s.choose(&[P, H], &[1], Some(User::Waits)).await.is_empty());
        s.decide(None);
        if portal_ends {
            s.end_front().await;
            s.portal = s.mock.start(&s.bus).await;
        } else {
            s.kill().await;
            s.restart(&[P, H]).await;
        }
        let mut heard = s.hears().await;
        if portal_ends {
            assert!(is_refused(&heard[..1], &[1], ASK_AGAIN), "{heard:?}");
            heard.remove(0);
        }
        heard.sort();
        assert_eq!(heard, [works(1, P), works(2, H)]);
        assert_eq!((s.dialogs(), s.off()), (1, vec![]));
        assert_eq!(s.press(P).await, ["press 1"]);
        assert_eq!(s.press(TWO).await, ["press 2"]);
    }
}

/// The program is killed after every step of two changes, the second behind the dialog of the first. The
/// desktop has kept its part. After the next start each shortcut works with the new keys, or with the old
/// ones and a word about that. Only where the dialog is still open the user has to choose again.
async fn it_ends_at_any_moment(desktop: fn(&str, &str) -> Known, user: Option<User>) {
    let back = desktop(ONE, TWO).back;
    let test = format!("moments-{}-{back}", user.map_or("yes", User::name));
    let Some(s) = Scene::start(&test, desktop(ONE, TWO), BOTH, &[F, H]).await else {
        return;
    };
    assert_eq!(s.hears().await, [works(1, F), works(2, H)]);
    // The first is before the program hears of the choice, long before the settings are saved.
    let steps = |s: &Scene| {
        s.steps
            .lock()
            .unwrap()
            .drain(..)
            .skip(1)
            .collect::<Vec<_>>()
    };
    steps(&s);
    s.mock.0.lock().unwrap().next = user;
    s.wants.send(wish(&[P, H], &[1])).unwrap();
    sleep(Duration::from_millis(300)).await;
    let mut moments = vec![([P, H], steps(&s))];
    s.wants.send(wish(&[P, J], &[2])).unwrap();
    s.hears().await;
    moments.push(([P, J], steps(&s)));
    // Settings that were not saved yet.
    let unsaved = moments[0].1.first().cloned();
    moments.push(([F, H], unsaved.into_iter().collect()));
    drop(s);
    for (settings, steps) in moments {
        assert!(!steps.is_empty(), "{settings:?}");
        for (at, (notes, keys)) in steps.into_iter().enumerate() {
            let known = Known {
                keys: keys.clone(),
                ..desktop("", "")
            };
            let s = Scene::start(&test, known, &notes, &settings).await.unwrap();
            let heard = s.hears().await;
            let about = format!("{settings:?} {at}: {notes}{keys:?} {heard:?}");
            assert_eq!(s.dialogs(), 0, "{about}");
            for (id, wished) in (1..).zip(settings) {
                let works = s.mock.has(id).map(|keys| read(&keys).unwrap());
                let is_told =
                    |sign: &str| heard.iter().any(|h| h.starts_with(&format!("{sign}{id}")));
                match works {
                    Some(key) if key == wished.parse().unwrap() => {
                        assert!(!s.off().contains(&id), "{about}");
                    }
                    // The user has typed these in the dialog, and Settings show them.
                    Some(key) if heard.contains(&format!("{id}={}", accelerator(&key))) => {
                        assert_eq!(key, K.parse().unwrap(), "{about}");
                    }
                    Some(key) => {
                        assert!(is_told("!"), "{about}");
                        let keeps = format!("{id} keeps {}", accelerator(&key));
                        assert!(heard.contains(&keeps), "{about}");
                    }
                    None => {
                        let (_, asked) = notes.split_once("asked").unwrap();
                        let is_asked = asked.contains(&format!("\n{id}."));
                        assert!(back == "gnome" && is_asked, "{about}");
                        assert!(is_told("?") && s.off().contains(&id), "{about}");
                    }
                }
            }
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn plasma_and_yes_at_any_moment() {
    it_ends_at_any_moment(kde, None).await;
}

#[tokio::test(flavor = "current_thread")]
async fn plasma_and_no_at_any_moment() {
    it_ends_at_any_moment(kde, Some(User::Cancels(2))).await;
}

#[tokio::test(flavor = "current_thread")]
async fn plasma_and_other_keys_at_any_moment() {
    it_ends_at_any_moment(kde, Some(User::Edits("Ctrl+Shift+k"))).await;
}

#[tokio::test(flavor = "current_thread")]
async fn plasma_and_no_answer_at_any_moment() {
    it_ends_at_any_moment(kde, Some(User::Waits)).await;
}

#[tokio::test(flavor = "current_thread")]
async fn gnome_and_yes_at_any_moment() {
    it_ends_at_any_moment(gnome, None).await;
}

#[tokio::test(flavor = "current_thread")]
async fn gnome_and_no_at_any_moment() {
    it_ends_at_any_moment(gnome, Some(User::Cancels(2))).await;
}

#[tokio::test(flavor = "current_thread")]
async fn gnome_and_other_keys_at_any_moment() {
    it_ends_at_any_moment(gnome, Some(User::Edits("Ctrl+Shift+k"))).await;
}

#[tokio::test(flavor = "current_thread")]
async fn gnome_and_no_answer_at_any_moment() {
    it_ends_at_any_moment(gnome, Some(User::Waits)).await;
}

/// The user changes the first shortcut twice, `gap` ms apart, and the program is killed after every step.
/// The shortcut then works with the keys of the settings, or with others and a word about that.
async fn it_ends_between_two_choices(user: Option<User>, gap: u64, second: &'static str) {
    let test = format!("twice-{}-{gap}", user.map_or("yes", User::name));
    let Some(s) = Scene::start(&test, kde(ONE, TWO), BOTH, &[F, H]).await else {
        return;
    };
    s.hears().await;
    s.mock.0.lock().unwrap().next = user;
    let steps = || s.steps.lock().unwrap().drain(..).collect::<Vec<_>>();
    let mut moments = Vec::new();
    for (key, wait) in [(P, gap), (second, 0)] {
        s.wants.send(wish(&[key, H], &[1])).unwrap();
        // Until the program has heard of it, the settings are those from before.
        let noted = format!("{}\n", portal_trigger(&key.parse().unwrap()));
        let has_heard = |(notes, _): &(String, _)| {
            let asked = notes.split_once("asked\n");
            asked.is_some_and(|(_, asked)| asked.contains(&noted))
        };
        let is_noted = async {
            while !s.steps.lock().unwrap().iter().any(has_heard) {
                sleep(Duration::from_millis(1)).await;
            }
        };
        timeout(Duration::from_secs(5), is_noted).await.unwrap();
        let heard = steps().into_iter().skip_while(|step| !has_heard(step));
        let mut heard: Vec<_> = heard.collect();
        match wait {
            0 => drop(s.hears().await),
            _ => sleep(Duration::from_millis(wait)).await,
        }
        heard.extend(steps());
        moments.push((key, heard));
    }
    for (key, steps) in moments {
        assert!(!steps.is_empty(), "{key}");
        for (at, (notes, keys)) in steps.into_iter().enumerate() {
            let known = Known {
                keys: keys.clone(),
                ..kde("", "")
            };
            let s = Scene::start(&test, known, &notes, &[key, H]).await.unwrap();
            let heard = s.hears().await;
            let about = format!("{key} {at}: {notes}{keys:?} {heard:?}");
            let has = s.mock.has(1).map(|keys| read(&keys).unwrap());
            let is_told = heard.iter().any(|h| h.starts_with("!1"));
            assert!(has.is_some(), "{about}");
            assert!(has == key.parse().ok() || is_told, "{about}");
            assert_eq!(s.dialogs(), 0, "{about}");
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn two_choices_before_the_dialog_is_there_at_any_moment() {
    it_ends_between_two_choices(Some(User::Waits), 15, K).await;
}

#[tokio::test(flavor = "current_thread")]
async fn another_choice_behind_the_dialog_and_yes_at_any_moment() {
    it_ends_between_two_choices(None, 400, K).await;
    // Back to the keys that worked all the time.
    it_ends_between_two_choices(None, 401, F).await;
}

#[tokio::test(flavor = "current_thread")]
async fn another_choice_behind_the_dialog_and_no_at_any_moment() {
    it_ends_between_two_choices(Some(User::Cancels(2)), 400, K).await;
}

#[tokio::test(flavor = "current_thread")]
async fn another_choice_behind_the_dialog_and_other_keys_at_any_moment() {
    it_ends_between_two_choices(Some(User::Edits("Ctrl+Shift+j")), 400, F).await;
}

/// The user has typed other keys in the dialog, and those from before do not work any more.
#[tokio::test(flavor = "current_thread")]
async fn other_keys_that_nobody_heard_of_count_where_the_old_ones_are_gone() {
    for before in ["", ONE] {
        let mut known = kde(before, TWO);
        known.keys.insert("1.5".into(), "Ctrl+Shift+j".into());
        let notes = format!("{BOTH}asked\n1.5 CTRL+SHIFT+f\n");
        let test = format!("typed-{}", before.len());
        let Some(s) = Scene::start(&test, known, &notes, &[F, H]).await else {
            return;
        };
        let heard = s.hears().await;
        let wanted = if before.is_empty() { J } else { F };
        assert!(heard.contains(&works(2, H)), "{heard:?}");
        let has = s.mock.has(1).map(|keys| read(&keys).unwrap());
        assert_eq!(has, wanted.parse().ok(), "{heard:?}");
        let is_told = heard.iter().any(|h| h.starts_with("!1"));
        assert_eq!(is_told, before.is_empty(), "{heard:?}");
        assert_eq!((s.dialogs(), s.off()), (0, vec![]));
    }
}

/// No kill, but an ordinary end while the dialog about the first of two choices is open.
#[tokio::test(flavor = "current_thread")]
async fn a_choice_that_was_corrected_at_once_leaves_the_old_keys() {
    let Some(mut s) = Scene::start("corrected", kde(ONE, TWO), BOTH, &[F, H]).await else {
        return;
    };
    s.hears().await;
    s.mock.0.lock().unwrap().next = Some(User::Waits);
    s.wants.send(wish(&[P, H], &[1])).unwrap();
    sleep(Duration::from_millis(20)).await;
    s.wants.send(wish(&[K, H], &[1])).unwrap();
    s.hears().await;
    assert_eq!(s.dialogs(), 1);
    s.restart(&[K, H]).await;
    let heard = s.hears().await;
    assert!(heard.contains(&keeps(1, F)), "{heard:?}");
    assert_eq!(s.press(ONE).await, ["press 1"]);
}

/// The first one takes its keys back when its change is refused, and the user gave them away meanwhile.
#[tokio::test(flavor = "current_thread")]
async fn two_shortcuts_never_have_the_same_keys_without_a_word() {
    for known in [gnome(ONE, TWO), kde(ONE, TWO)] {
        let test = format!("same-{}", known.back);
        let Some(mut s) = Scene::start(&test, known, BOTH, &[F, H]).await else {
            return;
        };
        assert_eq!(s.hears().await, [works(1, F), works(2, H)]);
        assert!(s.choose(&[J, H], &[1], Some(User::Waits)).await.is_empty());
        s.choose(&[J, F], &[2], None).await;
        s.decide(Some(User::Cancels(2)));
        let heard = s.hears().await;
        assert_eq!(heard[1], keeps(1, F));
        assert!(is_refused(&heard[2..3], &[2], SAME_KEYS), "{heard:?}");
        assert!(heard[2].ends_with("goes on working"), "{heard:?}");
        assert_eq!(heard[3..], [works(1, F), keeps(2, H)]);
        assert_eq!((s.dialogs(), s.bound(), s.off()), (1, vec![1, 2], vec![]));

        // An earlier version has let the desktop take both.
        {
            let mut known = s.mock.0.lock().unwrap();
            known.keys = HashMap::from([("1".into(), ONE.into()), ("2".into(), ONE.into())]);
        }
        std::fs::write(&s.file, "taken\n1 CTRL+SHIFT+f\n2 CTRL+SHIFT+f\n").unwrap();
        s.restart(&[F, F]).await;
        let heard = s.hears().await;
        assert!(is_refused(&heard[..1], &[2], SAME_KEYS), "{heard:?}");
        assert_eq!(heard[1..], [works(1, F)]);
        assert_eq!((s.bound(), s.off()), (vec![1], vec![2]));
        assert_eq!(
            s.choose(&[F, H], &[2], None).await,
            [works(1, F), works(2, H)]
        );
        // Or the user gives them away in the desktop.
        let heard = s.set(2, ONE).await;
        assert!(is_refused(&heard, &[2], SAME_KEYS), "{heard:?}");
        assert_eq!(s.off(), [2]);
        assert_eq!(s.set(1, "Ctrl+Shift+k").await, [works(1, K), works(2, F)]);
    }
}

/// French keyboards make `&` with the key that has the 1, and KWin looks for that.
#[tokio::test(flavor = "current_thread")]
async fn a_digit_that_needs_shift_is_refused_on_plasma_only() {
    for known in [gnome(ONE, TWO), kde(ONE, TWO)] {
        let back = known.back;
        let Some(s) = Scene::start(&format!("shifted-{back}"), known, BOTH, &[F, H]).await else {
            return;
        };
        s.hears().await;
        let mut digit = wish(&["Ctrl+Alt+1", H], &[1]);
        digit.shifted = vec![1];
        s.wants.send(digit).unwrap();
        let heard = s.hears().await;
        if back == "gnome" {
            assert_eq!(heard, [works(2, H), works(1, "Ctrl+Alt+1")]);
            continue;
        }
        assert!(is_refused(&heard[..1], &[1], NOT_ON_LAYOUT), "{heard:?}");
        assert_eq!(heard[1..], [works(2, H), keeps(1, F)]);
        assert_eq!(s.dialogs(), 0);
    }
}

/// GNOME then has the shortcut under the name in the old dialog.
#[tokio::test(flavor = "current_thread")]
async fn the_older_of_two_dialogs_can_be_answered_last() {
    let mut known = gnome("", TWO);
    let keys = known.keys.remove("1").map(|_| ONE.to_owned()).unwrap();
    known.keys.insert("1.17".into(), keys);
    let Some(mut s) = Scene::start("renamed", known, BOTH, &[F, H]).await else {
        return;
    };
    for _ in 0..2 {
        let mut heard = s.hears().await;
        heard.sort();
        assert_eq!(heard, [works(1, F), works(2, H)]);
        assert_eq!((s.dialogs(), s.bound()), (0, vec![1, 2]));
        s.restart(&[F, H]).await;
    }
}

/// At the end of the desktop it would start again and hold up the next one.
#[tokio::test(flavor = "current_thread")]
async fn a_portal_that_is_gone_does_not_start_for_a_farewell() {
    let folder = Folder::new("farewell");
    let started = folder.0.join("started");
    let service = format!(
        "[D-BUS Service]\nName={PORTAL}\nExec=/usr/bin/touch {}\n",
        started.display()
    );
    std::fs::write(folder.0.join("portal.service"), service).unwrap();
    let Some(bus) = Bus::start(&folder) else {
        return;
    };
    let mock = Mock::default();
    let portal = mock.start(&bus).await;
    let link = bus.link().await;
    let watch = Watch::start(&link.bus).await.unwrap();
    let gnome: Memory = Arc::new(|| None);
    let front = Front::connect(&link, &watch, &gnome).await;
    let Ok((front, _signals)) = front else {
        panic!("no portal");
    };
    assert!(front.start().await.is_ok());
    let session = front.path().unwrap();
    front.close().await;
    assert!(mock.0.lock().unwrap().open.is_empty(), "{session} stays");

    assert!(front.start().await.is_ok());
    portal.close().await.unwrap();
    front.close().await;
    sleep(Duration::from_millis(300)).await;
    assert!(!started.exists());
    // Another call does start it.
    let asked = Proxy::new(&link.bus, PORTAL, PORTAL_PATH, SHORTCUTS);
    let asked = asked.await.unwrap();
    let asked = asked.get_property::<u32>("version");
    let _ = timeout(Duration::from_secs(1), asked).await;
    assert!(started.exists());
}

/// Nor for the shortcuts, which go on with the next one as soon as it is there. Who chooses one is there, too.
#[tokio::test(flavor = "current_thread")]
async fn a_portal_that_is_gone_has_time_to_come_by_itself() {
    let Some(mut s) = Scene::start("away", gnome(ONE, TWO), BOTH, &[F, H]).await else {
        return;
    };
    s.hears().await;
    let started = s.file.with_file_name("started");
    let service = format!(
        "[D-BUS Service]\nName={PORTAL}\nExec=/usr/bin/touch {}\n",
        started.display()
    );
    std::fs::write(s.file.with_file_name("portal.service"), service).unwrap();
    let bus = s.bus.connect().await;
    let daemon = zbus::fdo::DBusProxy::new(&bus).await.unwrap();
    daemon.reload_config().await.unwrap();

    s.end_portal().await;
    sleep(4 * SETTLE).await;
    assert!(!started.exists());
    s.portal = s.mock.start(&s.bus).await;
    assert_eq!(s.hears().await, [works(1, F), works(2, H)]);
    assert_eq!(s.press(F).await.len(), 1);

    s.end_portal().await;
    sleep(4 * SETTLE).await;
    assert!(!started.exists());
    s.choose(&[K, H], &[1], None).await;
    assert!(started.exists());
}
