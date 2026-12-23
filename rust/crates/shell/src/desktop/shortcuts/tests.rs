//! Against a portal of our own, on a bus that only the test knows.

use super::*;
use std::{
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

fn keys(text: &[&str]) -> Keys {
    (1..).zip(text.iter().map(|t| t.parse().unwrap())).collect()
}

#[test]
fn notes_are_about_exactly_these_shortcuts_and_leave_each_other_alone() {
    let folder = Folder::new("notes");
    let file = folder.0.join("new").join("known");
    let both = keys(&["Ctrl+Shift+F", "F9"]);
    assert!(!is_known(&file, TAKEN, &both));
    remember(&file, TAKEN, &both);
    assert!(is_known(&file, TAKEN, &both) && !is_known(&file, TOLD, &both));
    assert!(!is_known(&file, TAKEN, &keys(&["Ctrl+Shift+F"])));
    assert!(!is_known(&file, TAKEN, &keys(&["Ctrl+Shift+F", "F8"])));
    remember(&file, TOLD, &both);
    assert!(is_known(&file, TAKEN, &both) && is_known(&file, TOLD, &both));
    remember(&file, TAKEN, &keys(&["F8"]));
    assert!(is_known(&file, TAKEN, &keys(&["F8"])) && is_known(&file, TOLD, &both));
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

/// Takes every shortcut, and notes how often it was asked.
#[derive(Clone, Default)]
struct Mock(Arc<Mutex<u32>>);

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
    results: HashMap<&'static str, Value<'static>>,
) {
    let (bus, path) = (bus.clone(), path.clone());
    tokio::spawn(async move {
        sleep(Duration::from_millis(20)).await;
        let interface = "org.freedesktop.portal.Request";
        let answer = (0u32, results);
        let sent = bus.emit_signal(None::<&str>, path, interface, "Response", &answer);
        sent.await.unwrap();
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
        let session = Value::from(session.as_str().to_owned());
        answer(bus, &path, HashMap::from([("session_handle", session)]));
        path
    }

    async fn bind_shortcuts(
        &self,
        _session: OwnedObjectPath,
        shortcuts: Vec<(String, Options)>,
        _parent: &str,
        options: Options,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] bus: &Connection,
    ) -> OwnedObjectPath {
        *self.0.lock().unwrap() += 1;
        let path = request(&header, &options, "request", "handle_token");
        let taken: Vec<_> = (shortcuts.into_iter())
            .map(|(id, _)| {
                let about = HashMap::from([
                    ("description", Value::from("")),
                    ("trigger_description", Value::from("")),
                ]);
                (id, about)
            })
            .collect();
        answer(
            bus,
            &path,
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
            if *self.0.lock().unwrap() == times {
                return;
            }
            sleep(Duration::from_millis(10)).await;
        }
        panic!("asked {} times, not {times}", self.0.lock().unwrap());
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
    wants.send(keys(&["Ctrl+Shift+F"])).unwrap();
    sleep(Duration::from_millis(500)).await;
    assert_eq!(std::fs::read_to_string(&file).unwrap(), known);

    let mock = Mock::default();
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
    wants.send(keys(&["F9"])).unwrap();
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
    wants.send(keys(&["F9"])).unwrap();
    mock.asked(1).await;
    sleep(Duration::from_millis(200)).await;
    assert!(is_known(&file, TAKEN, &keys(&["F9"])));
    assert!(told(&shell).is_empty());
    drop(wants);
    work.await.unwrap();
}
