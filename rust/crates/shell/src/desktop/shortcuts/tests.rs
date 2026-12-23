//! Against a portal of our own, on a bus that only the test knows.

use super::*;
use std::{
    collections::HashSet,
    io::{BufRead, BufReader},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
};
use zbus::{interface, message::Header, zvariant::OwnedObjectPath, zvariant::Value};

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
    let (keys, chosen) = (keys(text), chosen.to_vec());
    Wish { keys, chosen }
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
            <busconfig><type>session</type><listen>unix:tmpdir={}</listen><auth>EXTERNAL</auth>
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
        Some(Self(daemon, address.trim().to_owned()))
    }

    async fn connect(&self) -> Connection {
        let bus = zbus::connection::Builder::address(self.1.as_str());
        bus.unwrap().build().await.unwrap()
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
}

/// Remembers shortcuts by their names, as GNOME and Plasma do.
#[derive(Default)]
struct Known {
    /// The keys by name; empty for one that was refused.
    keys: HashMap<String, String>,
    /// Plasma remembers a refusal, GNOME does not.
    notes_refusals: bool,
    /// Never opens a dialog and never has keys, as Hyprland.
    never_asks: bool,
    /// Gives the wished keys without a dialog.
    trusts: bool,
    /// Fails for shortcuts that it knows.
    fails: bool,
    next: Option<User>,
    asked: u32,
    dialogs: u32,
    /// The names in each session.
    open: HashMap<String, Vec<String>>,
}

#[derive(Clone, Default)]
struct Mock(Arc<Mutex<Known>>);

struct MockSession(Mock, String);

#[interface(name = "org.freedesktop.portal.Session")]
impl MockSession {
    fn close(&self) {
        self.0.0.lock().unwrap().open.remove(&self.1);
    }
}

/// Longer than an answer without a dialog takes.
const DIALOG: Duration = Duration::from_millis(900);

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
    ) -> OwnedObjectPath {
        let path = request(&header, &options, "request", "handle_token");
        let session = request(&header, &options, "session", "session_handle_token");
        let name = session.to_string();
        let served = MockSession(self.clone(), name.clone());
        bus.object_server().at(session, served).await.unwrap();
        (self.0.lock().unwrap().open).insert(name.clone(), Vec::new());
        let results = HashMap::from([("session_handle", Value::from(name))]);
        answer(bus, &path, Duration::from_millis(20), 0, results);
        path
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
        let mut known = self.0.lock().unwrap();
        known.asked += 1;
        let asks = !known.never_asks && !known.trusts;
        let is_new = |name: &String| asks && !known.keys.contains_key(name);
        let new = shortcuts.iter().any(|(name, _)| is_new(name));
        let user = known.next.take_if(|_| new);
        let user = user.or((!new && known.fails).then_some(User::Cancels(2)));
        let after = if new {
            DIALOG
        } else {
            Duration::from_millis(20)
        };
        known.dialogs += u32::from(new);
        let wished = |options: &Options| {
            let keys = <&str>::try_from(&options["preferred_trigger"]).unwrap();
            keys.replace("CTRL", "Ctrl").replace("SHIFT", "Shift")
        };
        if let Some(User::Cancels(response)) = user {
            if known.notes_refusals {
                for (name, _) in shortcuts {
                    known.keys.entry(name).or_default();
                }
            }
            drop(known);
            answer(bus, &path, after, response, HashMap::new());
            return path;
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
        let taken: Vec<_> = (shortcuts.iter())
            .map(|(name, _)| {
                let keys = Value::from(now[name].clone());
                let about = [
                    ("description", Value::from("")),
                    ("trigger_description", keys),
                ];
                (name.clone(), HashMap::from(about))
            })
            .collect();
        known
            .open
            .insert(session.to_string(), now.keys().cloned().collect());
        known.keys = now;
        drop(known);
        answer(
            bus,
            &path,
            after,
            0,
            HashMap::from([("shortcuts", Value::from(taken))]),
        );
        path
    }

    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        1
    }
}

impl Mock {
    /// The portal starts; it ends when the connection is dropped.
    async fn start(&self, bus: &Bus) -> Connection {
        let connection = bus.connect().await;
        let server = connection.object_server();
        server.at(PORTAL_PATH, self.clone()).await.unwrap();
        connection.request_name(PORTAL).await.unwrap();
        connection
    }

    async fn asked(&self, times: u32) {
        for _ in 0..500 {
            if self.0.lock().unwrap().asked == times {
                return;
            }
            sleep(Duration::from_millis(10)).await;
        }
        panic!("asked {} times, not {times}", self.0.lock().unwrap().asked);
    }

    /// Somebody presses these keys. Every session that has them hears of it.
    async fn press(&self, bus: &Connection, keys: &str) {
        let hear: Vec<_> = {
            let known = self.0.lock().unwrap();
            let has = |name: &&String| known.keys.get(*name).is_some_and(|k| k == keys);
            let hears = |(session, names): (&String, &Vec<String>)| {
                Some((session.clone(), names.iter().find(has)?.clone()))
            };
            known.open.iter().filter_map(hears).collect()
        };
        for (session, name) in hear {
            let session = OwnedObjectPath::try_from(session).unwrap();
            let pressed = (session, name, 1u64, Options::new());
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
    let ours = bus.connect().await;
    let work = tokio::spawn(run(shell.clone(), Some(ours), file.clone(), wanted));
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
    let ours = bus.connect().await;
    let work = tokio::spawn(run(shell.clone(), Some(ours), file.clone(), wanted));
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

/// A program with a mock of the desktop.
struct Scene {
    shell: ShellHandle,
    wants: mpsc::UnboundedSender<Wish>,
    mock: Mock,
    portal: Connection,
    file: PathBuf,
    _work: tokio::task::JoinHandle<()>,
    bus: Bus,
    _folder: Folder,
}

impl Scene {
    async fn start(test: &str, known: Known, notes: &str, at_start: &[&str]) -> Option<Self> {
        let folder = Folder::new(test);
        let bus = Bus::start(&folder)?;
        let file = folder.0.join("known");
        std::fs::write(&file, notes).unwrap();
        let mock = Mock(Arc::new(Mutex::new(known)));
        let portal = mock.start(&bus).await;
        let shell = ShellHandle::default();
        let (wants, wanted) = mpsc::unbounded_channel();
        let ours = bus.connect().await;
        let work = tokio::spawn(run(shell.clone(), Some(ours), file.clone(), wanted));
        wants.send(wish(at_start, &[])).unwrap();
        Some(Self {
            shell,
            wants,
            mock,
            portal,
            file,
            _work: work,
            bus,
            _folder: folder,
        })
    }

    /// What the program does in the time after this: `!1 reason`, `?1`, `1=keys`, `press 1`.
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
                        Event::HotkeyRefused { id, error } => format!("!{id} {error}"),
                        Event::HotkeyWaits(id) => format!("?{id}"),
                        Event::HotkeyWorks { id, keys } => format!("{id}={keys}"),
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
        self.portal.clone().close().await.unwrap();
        self.mock.0.lock().unwrap().open.clear();
    }

    /// The ids in the only session, without the numbers behind them, or none without a session.
    fn bound(&self) -> Vec<u16> {
        let known = self.mock.0.lock().unwrap();
        assert!(known.open.len() < 2, "{:?}", known.open);
        let names = known.open.values().flatten();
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
    let Some(s) = Scene::start("greet", Known::default(), "", &["Ctrl+Shift+F"]).await else {
        return;
    };
    assert_eq!(s.hears().await, ["?1"]);
    assert_eq!(s.dialogs(), 0);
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

    let (session, name) = {
        let known = s.mock.0.lock().unwrap();
        let (session, names) = known.open.iter().next().unwrap();
        (session.clone(), names[0].clone())
    };
    let changes = async |keys: &'static str| {
        let session = OwnedObjectPath::try_from(session.clone()).unwrap();
        let about = [("description", ""), ("trigger_description", keys)];
        let about = HashMap::from(about.map(|(what, text)| (what, Value::from(text))));
        let news = (session, vec![(name.clone(), about)]);
        let signal = "ShortcutsChanged";
        let sent = (s.portal).emit_signal(None::<&str>, PORTAL_PATH, SHORTCUTS, signal, &news);
        sent.await.unwrap();
        s.hears().await
    };
    assert_eq!(changes("Press <Super>k").await, ["1=Super+K"]);
    assert_eq!(taken(&s.file, &keys(&["Super+K"])).len(), 1);
    let gone = changes("").await;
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
    let Some(s) = Scene::start("never", known, "", &[]).await else {
        return;
    };
    let heard = s.choose(&["Ctrl+Shift+F"], &[1], None).await;
    assert!(
        matches!(&heard[..], [one] if one.contains("settings of the desktop")),
        "{heard:?}"
    );
    let names = || -> Vec<_> {
        let known = s.mock.0.lock().unwrap();
        known
            .open
            .values()
            .cloned()
            .map(HashSet::from_iter)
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
    assert_eq!(s.choose(&now, &[2], None).await, [works(1, F), works(2, P)]);
    assert_eq!((s.bound(), s.noted(&now)), (vec![1, 2], 2));
    assert_eq!(s.dialogs(), 1);

    // The portal ends during the dialog, which then comes up anew.
    let asked = s.mock.0.lock().unwrap().asked;
    let now = [F, J];
    s.wants.send(wish(&now, &[2])).unwrap();
    s.mock.asked(asked + 1).await;
    assert_eq!(s.dialogs(), 2);
    s.end_portal().await;
    let _portal = s.mock.start(&s.bus).await;
    s.mock.asked(asked + 2).await;
    assert_eq!(s.hears().await, [works(1, F), works(2, J)]);
    assert_eq!((s.bound(), s.noted(&now)), (vec![1, 2], 2));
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
