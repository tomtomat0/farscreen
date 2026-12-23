//! Pipelines whose picture the user chooses in the desktop's own dialog, with a portal that this
//! file plays on a bus of its own: the dialog opens for a start and for nothing else.
//!
//! Each test runs itself once more under `dbus-run-session` (package dbus), so that nothing asks
//! the real desktop. The one with pictures also needs `tests/desktop.sh`.

use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use farscreen_core::testing::drain;
use farscreen_core::{
    ANSWER_LIMIT, EngineClient, Opened, Pipeline, PipelineEvent, PipelineOutput, PipelineSpec,
    Result, RtcLink, SourcesService,
};
use farscreen_model::{ErrorCode, PortalSource, SourceSpec};
use farscreen_video::portal::Choice;
use parking_lot::Mutex;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use zbus::message::Header;
use zbus::object_server::ObjectServer;
use zbus::zvariant::{Fd, OwnedObjectPath, OwnedValue, Value};
use zbus::{Connection, connection, interface};

use super::real::{engine, packets, sleep};
use crate::control::Backend;
use crate::{Engine, Sources};

const ROOT: &str = "/org/freedesktop/portal/desktop";
/// Set in the process that has the bus.
const INSIDE: &str = "FARSCREEN_TEST_PORTAL";

/// Runs the test `name` in a process of its own that captures through a portal. True in there.
fn inside(name: &str) -> bool {
    if std::env::var_os(INSIDE).is_some() {
        return true;
    }
    let out = Command::new("dbus-run-session")
        .arg("--")
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", &format!("tests::portal::{name}")])
        .args(["--include-ignored", "--nocapture"])
        .env(INSIDE, "1")
        .env("FARSCREEN_CAPTURE", "portal")
        .output()
        .expect("dbus-run-session is installed (package dbus)");
    let text = String::from_utf8_lossy(&out.stdout);
    println!("{text}{}", String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success(), "{name} failed in its own process");
    assert!(text.contains("1 passed"), "{name} did not run");
    false
}

#[derive(Clone, Copy, Default)]
enum Answer {
    /// The dialog stays open.
    #[default]
    None,
    Refused,
    /// This node of PipeWire.
    Yes(u32),
}

type Options = HashMap<String, OwnedValue>;

fn text(options: &Options, name: &str) -> String {
    String::try_from(options[name].clone()).unwrap()
}

/// What the desktop does, and what it was asked.
struct Screencast {
    answer: Arc<Mutex<Answer>>,
    tell: UnboundedSender<&'static str>,
    /// Who shares now, and the session.
    session: Arc<Mutex<(String, String)>>,
    /// What was shared last, for who shows the token for it.
    last: Mutex<Option<u32>>,
    has_token: AtomicBool,
}

/// The open dialog.
struct Request(UnboundedSender<&'static str>);
struct Session(UnboundedSender<&'static str>);

#[interface(name = "org.freedesktop.portal.Request")]
impl Request {
    fn close(&self) {
        let _ = self.0.send("dialog closed");
    }
}

#[interface(name = "org.freedesktop.portal.Session")]
impl Session {
    fn close(&self) {
        let _ = self.0.send("session closed");
    }
}

/// Answers a request at the path that both sides know.
async fn respond(
    bus: &Connection,
    header: &Header<'_>,
    options: &Options,
    answer: Option<(u32, HashMap<&str, Value<'_>>)>,
) -> OwnedObjectPath {
    let sender = header.sender().unwrap();
    let own = sender.trim_start_matches(':').replace('.', "_");
    let path = format!("{ROOT}/request/{own}/{}", text(options, "handle_token"));
    if let Some(answer) = answer {
        let name = "org.freedesktop.portal.Request";
        bus.emit_signal(
            Some(sender.as_str()),
            path.as_str(),
            name,
            "Response",
            &answer,
        )
        .await
        .unwrap();
    }
    OwnedObjectPath::try_from(path).unwrap()
}

#[interface(name = "org.freedesktop.portal.ScreenCast")]
impl Screencast {
    async fn create_session(
        &self,
        options: Options,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] bus: &Connection,
        #[zbus(object_server)] server: &ObjectServer,
    ) -> OwnedObjectPath {
        let sender = header.sender().unwrap().to_string();
        let own = sender.trim_start_matches(':').replace('.', "_");
        let session = text(&options, "session_handle_token");
        let session = format!("{ROOT}/session/{own}/{session}");
        *self.session.lock() = (sender, session.clone());
        let ends = Session(self.tell.clone());
        server.at(session.as_str(), ends).await.unwrap();
        let results = HashMap::from([("session_handle", Value::from(session))]);
        respond(bus, &header, &options, Some((0, results))).await
    }

    async fn select_sources(
        &self,
        _session: OwnedObjectPath,
        options: Options,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] bus: &Connection,
    ) -> OwnedObjectPath {
        let token = options.contains_key("restore_token");
        self.has_token.store(token, Ordering::Relaxed);
        respond(bus, &header, &options, Some((0, HashMap::new()))).await
    }

    async fn start(
        &self,
        _session: OwnedObjectPath,
        _parent: &str,
        options: Options,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] bus: &Connection,
        #[zbus(object_server)] server: &ObjectServer,
    ) -> OwnedObjectPath {
        let last = (self.last.lock()).filter(|_| self.has_token.load(Ordering::Relaxed));
        let what = if last.is_some() {
            "shared again"
        } else {
            "dialog"
        };
        let _ = self.tell.send(what);
        let given = last.map_or(*self.answer.lock(), Answer::Yes);
        let answer = match given {
            Answer::None => None,
            Answer::Refused => Some((1, HashMap::new())),
            Answer::Yes(node) => {
                let about = HashMap::from([("source_type", Value::from(1u32))]);
                let streams = Value::from(vec![(node, about)]);
                *self.last.lock() = Some(node);
                let token = Value::from("the same");
                Some((
                    0,
                    HashMap::from([("streams", streams), ("restore_token", token)]),
                ))
            }
        };
        let path = respond(bus, &header, &options, answer).await;
        let closing = Request(self.tell.clone());
        server.at(&path, closing).await.unwrap();
        path
    }

    fn open_pipe_wire_remote(&self, _session: OwnedObjectPath, _options: Options) -> Fd<'static> {
        let folder = std::env::var_os("XDG_RUNTIME_DIR").unwrap();
        let socket = UnixStream::connect(Path::new(&folder).join("pipewire-0"));
        Fd::from(OwnedFd::from(socket.unwrap()))
    }

    #[zbus(property)]
    fn available_source_types(&self) -> u32 {
        7
    }

    #[zbus(property)]
    fn available_cursor_modes(&self) -> u32 {
        7
    }

    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        5
    }
}

struct Desktop {
    answer: Arc<Mutex<Answer>>,
    session: Arc<Mutex<(String, String)>>,
    heard: UnboundedReceiver<&'static str>,
    bus: Connection,
}

impl Desktop {
    async fn start() -> Self {
        let (tell, heard) = unbounded_channel();
        let (answer, session) = Default::default();
        let screencast = Screencast {
            answer: Arc::clone(&answer),
            session: Arc::clone(&session),
            tell,
            last: Mutex::default(),
            has_token: AtomicBool::default(),
        };
        let bus = connection::Builder::session().unwrap();
        let bus = bus.serve_at(ROOT, screencast).unwrap();
        let bus = bus.name("org.freedesktop.portal.Desktop").unwrap();
        Self {
            answer,
            session,
            heard,
            bus: bus.build().await.unwrap(),
        }
    }

    fn answers(&self, answer: Answer) {
        *self.answer.lock() = answer;
    }

    /// Waits for what happens to dialog and session next.
    async fn hears(&mut self, what: &str) {
        let heard = tokio::time::timeout(Duration::from_secs(10), self.heard.recv());
        assert_eq!(heard.await.expect(what), Some(what));
    }

    async fn hears_nothing(&mut self, ms: u64) {
        let heard = tokio::time::timeout(Duration::from_millis(ms), self.heard.recv());
        assert!(heard.await.is_err(), "the desktop was asked");
    }

    /// "Stop sharing" in the desktop's panel.
    async fn stops_sharing(&self) {
        let (owner, session) = self.session.lock().clone();
        let name = "org.freedesktop.portal.Session";
        let about = (HashMap::<&str, Value<'_>>::new(),);
        (self.bus)
            .emit_signal(
                Some(owner.as_str()),
                session.as_str(),
                name,
                "Closed",
                &about,
            )
            .await
            .unwrap();
    }
}

type Begun = tokio::task::JoinHandle<Result<Opened<dyn Pipeline, PipelineEvent>>>;

/// Starts a pipeline with `which`, as the user wants it, and does not wait for it. Its packets go
/// nowhere.
fn begin(engine: &Rc<Engine>, which: PortalSource) -> Begun {
    farscreen_video::portal::may_ask(match which {
        PortalSource::Chosen => Choice::Last,
        PortalSource::New => Choice::New,
        PortalSource::Virtual => Choice::Virtual,
    });
    begin_again(engine, which)
}

/// The same after a failure.
fn begin_again(engine: &Rc<Engine>, which: PortalSource) -> Begun {
    let (spec, mut from) = packets(which.id());
    tokio::task::spawn_local(async move { while from.recv().await.is_some() {} });
    tokio::task::spawn_local(engine.start(spec))
}

/// The same with a connection to a browser that nobody answers.
fn begin_rtc(engine: &Rc<Engine>, which: PortalSource) -> Begun {
    let (spec, _) = packets(which.id());
    let output = PipelineOutput::Rtc;
    tokio::task::spawn_local(engine.start(PipelineSpec { output, ..spec }))
}

async fn error_of(begun: Begun) -> (ErrorCode, String) {
    let error = begun.await.unwrap().err().expect("nothing is shared");
    assert!(!error.message.contains("Windows"), "{}", error.message);
    (error.code, error.message.clone())
}

fn source(which: PortalSource) -> SourceSpec {
    SourceSpec::Display {
        source_id: which.id().into(),
        display_id: None,
    }
}

#[tokio::test(flavor = "local")]
async fn a_refusal_ends_the_start_at_once_and_nobody_is_asked_again() {
    if !inside("a_refusal_ends_the_start_at_once_and_nobody_is_asked_again") {
        return;
    }
    let mut desktop = Desktop::start().await;
    desktop.answers(Answer::Refused);
    let engine = engine();
    for which in PortalSource::ALL {
        let began = Instant::now();
        let (code, text) = error_of(begin(&engine, *which)).await;
        assert_eq!(code, ErrorCode::SourceGone);
        assert!(text.contains("declined"), "{text}");
        assert!(began.elapsed() < Duration::from_secs(5));
        desktop.hears("dialog").await;
        desktop.hears("session closed").await;
        desktop.hears_nothing(1500).await;
    }
    // Nor may a start open the dialog that the user has nothing to do with.
    for which in PortalSource::ALL {
        let (code, text) = error_of(begin_again(&engine, *which)).await;
        assert_eq!(code, ErrorCode::SourceGone);
        assert!(text.contains("ask you again"), "{text}");
        desktop.hears_nothing(200).await;
    }
    let units = engine.client.inspect(|backend| backend.units()).await;
    assert!(units.unwrap().is_empty());
    engine.stop_all().await;
}

/// The limit for a start is 30 s, and the one for the user's answer 62 s.
#[tokio::test(flavor = "local")]
async fn a_dialog_may_stay_open_for_a_minute() {
    if !inside("a_dialog_may_stay_open_for_a_minute") {
        return;
    }
    let mut desktop = Desktop::start().await;
    let engine = engine();
    let begun = begin(&engine, PortalSource::Chosen);
    desktop.hears("dialog").await;
    let after = async |seconds: Duration| {
        let tick = move |backend: &mut crate::RealBackend| backend.tick(Instant::now() + seconds);
        engine.client.inspect(tick).await.unwrap();
        sleep(300).await;
    };
    after(Duration::ZERO).await;
    after(ANSWER_LIMIT - Duration::from_secs(2)).await;
    assert!(!begun.is_finished());
    desktop.hears_nothing(100).await;
    after(ANSWER_LIMIT + Duration::from_secs(1)).await;
    let (code, text) = error_of(begun).await;
    assert_eq!(code, ErrorCode::SourceGone);
    assert!(text.contains("Nobody chose"), "{text}");
    desktop.hears("dialog closed").await;
    desktop.hears("session closed").await;

    // Who does not want it any more takes the dialog away.
    let begun = begin(&engine, PortalSource::Chosen);
    desktop.hears("dialog").await;
    begun.abort();
    desktop.hears("dialog closed").await;
    engine.stop_all().await;
}

/// Lists, thumbnails and previews are made all the time, also while nobody shares anything.
#[tokio::test(flavor = "local")]
async fn only_a_start_opens_the_dialog() {
    if !inside("only_a_start_opens_the_dialog") {
        return;
    }
    let mut desktop = Desktop::start().await;
    let engine = engine();
    let ids = PortalSource::ALL.iter().map(|which| which.id().to_owned());
    let ids: Vec<_> = ids.collect();
    engine.set_preview_sources(&ids, Duration::from_millis(100), 320);
    let list = Arc::new(farscreen_video::sources::sources);
    let sources = Sources::with(None, list, Arc::new(crate::grab));
    // The first list may be made before the portal has said what it offers.
    let limit = Instant::now() + Duration::from_secs(5);
    let listed = loop {
        let listed = sources.refresh().await;
        if !listed.is_empty() {
            break listed;
        }
        assert!(Instant::now() < limit, "the portal is not listed");
        sleep(50).await;
    };
    let listed: Vec<_> = (listed.iter())
        .map(|s| (s.source_id.as_str(), s.thumb_version))
        .collect();
    // Nothing was chosen before, so there is no "another".
    assert_eq!(listed, [("screen:portal", 0), ("screen:portal-virtual", 0)]);
    engine.source_chosen(&source(PortalSource::New));
    desktop.hears_nothing(1000).await;
    engine.stop_all().await;
}

#[tokio::test(flavor = "local")]
async fn choosing_something_new_again_asks_again() {
    if !inside("choosing_something_new_again_asks_again") {
        return;
    }
    let mut desktop = Desktop::start().await;
    let engine = engine();
    let begun = begin(&engine, PortalSource::New);
    desktop.hears("dialog").await;
    engine.source_chosen(&source(PortalSource::Chosen));
    desktop.hears_nothing(500).await;
    // A fresh dialog in place of the one that is open.
    engine.source_chosen(&source(PortalSource::New));
    let mut heard = Vec::new();
    for _ in 0..3 {
        let next = tokio::time::timeout(Duration::from_secs(10), desktop.heard.recv());
        heard.push(next.await.expect("a second dialog").unwrap());
    }
    heard.sort_unstable();
    assert_eq!(heard, ["dialog", "dialog closed", "session closed"]);
    assert!(!begun.is_finished());
    begun.abort();
    desktop.hears("dialog closed").await;
    engine.stop_all().await;
}

/// A picture of PipeWire, as the desktop would make it.
struct Shared(Child);

impl Shared {
    async fn start() -> (Self, u32) {
        let child = Command::new("gst-launch-1.0")
            .args(["-q", "videotestsrc", "is-live=true", "pattern=ball", "!"])
            .arg("video/x-raw,format=RGBx,width=640,height=360,framerate=30/1")
            .args(["!", "pipewiresink", "mode=provide", "sync=false"])
            .arg("stream-properties=p,node.name=farscreen-share,media.class=Video/Source")
            .stdout(Stdio::null())
            .spawn()
            .expect("gst-launch-1.0 is installed (package gstreamer1.0-tools)");
        let shared = Self(child);
        let limit = Instant::now() + Duration::from_secs(10);
        loop {
            let list = Command::new("pw-cli").args(["ls", "Node"]).output();
            let list = String::from_utf8(list.expect("pw-cli").stdout).unwrap();
            let mut node = None;
            for line in list.lines().map(str::trim) {
                if let Some(line) = line.strip_prefix("id ") {
                    node = line.split(',').next().and_then(|id| id.parse().ok());
                } else if line == "node.name = \"farscreen-share\"" {
                    return (shared, node.unwrap());
                }
            }
            assert!(Instant::now() < limit, "nothing is shared");
            sleep(100).await;
        }
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Somebody wants to choose something else while it runs, and then does not.
#[tokio::test(flavor = "local")]
#[ignore = "needs PipeWire, see tests/desktop.sh"]
async fn whoever_chooses_nothing_else_keeps_what_was_shown() {
    if !inside("whoever_chooses_nothing_else_keeps_what_was_shown") {
        return;
    }
    let mut desktop = Desktop::start().await;
    let (_shared, node) = Shared::start().await;
    desktop.answers(Answer::Yes(node));
    let engine = engine();
    let new = PortalSource::New;
    let mut opened = begin(&engine, new).await.unwrap().expect("a pipeline");
    desktop.hears("dialog").await;
    engine.set_preview_sources(&[new.id().into()], Duration::from_millis(100), 320);

    let mut shows = async || {
        let picture = || engine.preview(new.id()).map(|(_, version)| version);
        let (before, limit) = (picture(), Instant::now() + Duration::from_secs(5));
        while picture() == before {
            assert!(Instant::now() < limit, "the picture stands still");
            sleep(50).await;
        }
        let stopped = |event: &PipelineEvent| matches!(event, PipelineEvent::Stopped(_));
        assert!(!drain(&mut opened.events).iter().any(stopped));
    };
    let asked = async |desktop: &mut Desktop| {
        engine.source_chosen(&source(new));
        while desktop.heard.recv().await != Some("dialog") {}
    };
    desktop.answers(Answer::Refused);
    asked(&mut desktop).await;
    let again = tokio::time::timeout(Duration::from_secs(10), async {
        while desktop.heard.recv().await != Some("shared again") {}
    });
    again.await.expect("what was shown before");
    shows().await;

    // Nobody answers. This time the desktop still shares it.
    desktop.answers(Answer::None);
    asked(&mut desktop).await;
    for seconds in [Duration::ZERO, ANSWER_LIMIT + Duration::from_secs(1)] {
        let tick = move |backend: &mut crate::RealBackend| backend.tick(Instant::now() + seconds);
        engine.client.inspect(tick).await.unwrap();
    }
    shows().await;
    engine.stop_all().await;
}

/// From the user's yes to the end that the desktop makes.
#[tokio::test(flavor = "local")]
#[ignore = "needs PipeWire, see tests/desktop.sh"]
async fn what_the_desktop_shares_is_sent_until_it_stops() {
    if !inside("what_the_desktop_shares_is_sent_until_it_stops") {
        return;
    }
    let mut desktop = Desktop::start().await;
    let (_shared, node) = Shared::start().await;
    desktop.answers(Answer::Yes(node));
    let engine = engine();
    let new = PortalSource::New;
    let mut first = begin(&engine, new).await.unwrap().expect("a pipeline");
    desktop.hears("dialog").await;
    // Another receiver shares what was chosen.
    let second = begin(&engine, new).await.unwrap().expect("a pipeline");
    desktop.hears_nothing(1000).await;
    // For the one who had chosen, the preview is that of what is shown.
    engine.set_preview_sources(&[new.id().into()], Duration::from_millis(100), 320);
    let limit = Instant::now() + Duration::from_secs(5);
    while engine.preview(new.id()).is_none() {
        assert!(Instant::now() < limit, "no preview");
        sleep(50).await;
    }
    drop(second);
    assert!(
        !drain(&mut first.events)
            .iter()
            .any(|event| matches!(event, PipelineEvent::Stopped(_)))
    );

    let mut browser = begin_rtc(&engine, new).await;
    let browser = browser.as_mut().unwrap().as_mut().expect("a pipeline");

    // Something else while it runs: the same pipeline shows it.
    engine.source_chosen(&source(new));
    let heard = tokio::time::timeout(Duration::from_secs(10), async {
        while desktop.heard.recv().await != Some("dialog") {}
    });
    heard.await.expect("a second dialog");
    sleep(1000).await;
    while desktop.heard.try_recv().is_ok() {}
    desktop.stops_sharing().await;
    let limit = Instant::now() + Duration::from_secs(5);
    let error = loop {
        let ended = (drain(&mut first.events).into_iter()).find_map(|event| match event {
            PipelineEvent::Stopped(error) => Some(error.unwrap()),
            _ => None,
        });
        if let Some(error) = ended {
            break error;
        }
        assert!(Instant::now() < limit, "still running");
        sleep(20).await;
    };
    println!("{}", error.message);
    assert_eq!(error.code, ErrorCode::SourceGone);
    assert!(error.message.contains("stopped sharing"));
    // A closed connection alone would be a lost receiver, for which sessions share once more.
    let ended = (drain(&mut browser.events).into_iter()).find(|event| {
        matches!(
            event,
            PipelineEvent::Stopped(_) | PipelineEvent::Link(RtcLink::Closed)
        )
    });
    assert!(
        matches!(&ended, Some(PipelineEvent::Stopped(Some(_)))),
        "{ended:?}"
    );
    // It is over, and the desktop is left alone.
    let limit = Instant::now() + Duration::from_secs(3);
    while Instant::now() < limit {
        assert_ne!(desktop.heard.try_recv().ok(), Some("dialog"));
        sleep(50).await;
    }
    engine.stop_all().await;
}
