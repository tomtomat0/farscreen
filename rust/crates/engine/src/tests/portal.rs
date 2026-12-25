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
    ANSWER_LIMIT, EngineClient, EngineInput, EventStream, Opened, Pipeline, PipelineChange,
    PipelineEvent, PipelineOutput, PipelineSpec, Result, RtcLink, SourcesService,
};
use farscreen_model::{ErrorCode, PortalSource, SourceSpec};
use farscreen_video::portal::Choice;
use futures_util::StreamExt;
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
    /// Who has asked, and the sessions, the last one at the end.
    sessions: Arc<Mutex<Vec<(String, String)>>>,
    /// Who has asked last, and the request for that.
    question: Arc<Mutex<Option<(String, String)>>>,
    /// What was shared last, for who shows the token for it: a screen or window, and the extra screen.
    last: Mutex<[Option<u32>; 2]>,
    has_token: AtomicBool,
    /// Who asks wants the extra screen.
    extra: Arc<AtomicBool>,
}

/// The type of source that the desktop makes for this.
const VIRTUAL: u32 = 4;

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

/// The path of a request that both sides know.
fn request(header: &Header<'_>, options: &Options) -> String {
    let own = header.sender().unwrap().trim_start_matches(':');
    let own = own.replace('.', "_");
    format!("{ROOT}/request/{own}/{}", text(options, "handle_token"))
}

/// Answers a request.
async fn respond(
    bus: &Connection,
    header: &Header<'_>,
    options: &Options,
    answer: Option<(u32, HashMap<&str, Value<'_>>)>,
) -> OwnedObjectPath {
    let sender = header.sender().unwrap();
    let path = request(header, options);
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
        self.sessions.lock().push((sender, session.clone()));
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
        let types = u32::try_from(options["types"].clone()).unwrap();
        self.extra.store(types == VIRTUAL, Ordering::Relaxed);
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
        let kind = usize::from(self.extra.load(Ordering::Relaxed));
        let last = self.last.lock()[kind].filter(|_| self.has_token.load(Ordering::Relaxed));
        let what = if last.is_some() {
            "shared again"
        } else {
            "dialog"
        };
        let sender = header.sender().unwrap().to_string();
        *self.question.lock() = Some((sender, request(&header, &options)));
        let _ = self.tell.send(what);
        let given = last.map_or(*self.answer.lock(), Answer::Yes);
        let answer = match given {
            Answer::None => None,
            Answer::Refused => Some((1, HashMap::new())),
            Answer::Yes(node) => {
                let about = HashMap::from([("source_type", Value::from(1u32))]);
                let streams = Value::from(vec![(node, about)]);
                self.last.lock()[kind] = Some(node);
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
    sessions: Arc<Mutex<Vec<(String, String)>>>,
    question: Arc<Mutex<Option<(String, String)>>>,
    extra: Arc<AtomicBool>,
    heard: UnboundedReceiver<&'static str>,
    bus: Connection,
}

impl Desktop {
    async fn start() -> Self {
        let (tell, heard) = unbounded_channel();
        let (answer, sessions, question) = Default::default();
        let extra = Arc::<AtomicBool>::default();
        let screencast = Screencast {
            answer: Arc::clone(&answer),
            sessions: Arc::clone(&sessions),
            question: Arc::clone(&question),
            tell,
            last: Mutex::default(),
            has_token: AtomicBool::default(),
            extra: Arc::clone(&extra),
        };
        let bus = connection::Builder::session().unwrap();
        let bus = bus.serve_at(ROOT, screencast).unwrap();
        let bus = bus.name("org.freedesktop.portal.Desktop").unwrap();
        Self {
            answer,
            sessions,
            question,
            extra,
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

    /// The user says no in the dialog that is open.
    async fn refuses(&self) {
        let (owner, path) = self.question.lock().clone().unwrap();
        let name = "org.freedesktop.portal.Request";
        let answer = (1u32, HashMap::<&str, Value<'_>>::new());
        (self.bus)
            .emit_signal(
                Some(owner.as_str()),
                path.as_str(),
                name,
                "Response",
                &answer,
            )
            .await
            .unwrap();
    }

    /// "Stop sharing" in the desktop's panel.
    async fn stops_sharing(&self) {
        let last = self.sessions.lock().last().cloned();
        self.closes(last.unwrap()).await;
    }

    /// At the end of a test. Memory of a program that is killed goes away under who still reads it, unlike
    /// what a real desktop shares.
    async fn ends(&self) {
        let sessions = std::mem::take(&mut *self.sessions.lock());
        for session in sessions {
            self.closes(session).await;
        }
        let shares = || {
            let threads = std::fs::read_dir("/proc/self/task").unwrap().flatten();
            let names = threads.filter_map(|t| std::fs::read_to_string(t.path().join("comm")).ok());
            // Longer names are cut off.
            names
                .into_iter()
                .any(|name| name.starts_with("farscreen-porta"))
        };
        let limit = Instant::now() + Duration::from_secs(5);
        while shares() {
            assert!(Instant::now() < limit, "it still shares");
            sleep(20).await;
        }
    }

    async fn closes(&self, (owner, session): (String, String)) {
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

/// Nothing is missing then, and nobody has said no.
#[tokio::test(flavor = "local")]
async fn a_portal_that_stands_still_is_named_as_that() {
    if !inside("a_portal_that_stands_still_is_named_as_that") {
        return;
    }
    let bus = connection::Builder::session().unwrap();
    let bus = bus.name("org.freedesktop.portal.Desktop").unwrap();
    let bus = bus.build().await.unwrap();
    let mut calls = zbus::MessageStream::from(&bus);
    tokio::task::spawn_local(async move {
        while let Some(Ok(call)) = calls.next().await {
            if call.message_type() == zbus::message::Type::MethodCall {
                let (call, late) = (call.header(), "org.freedesktop.DBus.Error.NoReply");
                bus.reply_error(&call, late, &"too late").await.unwrap();
            }
        }
    });
    let engine = engine();
    for _ in 0..2 {
        for which in PortalSource::ALL {
            let (code, text) = error_of(begin(&engine, *which)).await;
            assert_eq!(code, ErrorCode::Unsupported);
            assert!(text.contains("does not answer right now"), "{text}");
        }
    }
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
        Self::of("farscreen-share", 640, 360).await
    }

    async fn of(name: &str, width: u32, height: u32) -> (Self, u32) {
        let about = format!("stream-properties=p,node.name={name},media.class=Video/Source");
        let size = format!("width={width},height={height}");
        let child = Command::new("gst-launch-1.0")
            .args(["-q", "videotestsrc", "is-live=true", "pattern=ball", "!"])
            .arg(format!("video/x-raw,format=RGBx,{size},framerate=30/1"))
            .args(["!", "pipewiresink", "mode=provide", "sync=false"])
            .arg(about)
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
                } else if line == format!("node.name = \"{name}\"") {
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

fn to(which: PortalSource) -> PipelineChange {
    PipelineChange {
        input: Some(EngineInput::Desktop {
            source_id: which.id().into(),
            audio: false,
        }),
        ..PipelineChange::default()
    }
}

/// The user chooses something else for a pipeline that runs.
fn change(engine: &Rc<Engine>, pipeline: &Rc<dyn Pipeline>, which: PortalSource) {
    engine.source_chosen(&source(which));
    pipeline.update(to(which));
}

/// What the pipeline says next about its source.
async fn shown(events: &mut EventStream<PipelineEvent>) -> (String, Option<String>) {
    let next = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match events.recv().await {
                Some(PipelineEvent::Shows(shown)) => return (shown.source_id, shown.instead_of),
                Some(PipelineEvent::Stopped(error)) => panic!("it stopped: {error:?}"),
                None => panic!("it is gone"),
                _ => {}
            }
        }
    });
    next.await.expect("what is shown now")
}

fn shows(now: PortalSource, declined: Option<PortalSource>) -> (String, Option<String>) {
    (now.id().into(), declined.map(|which| which.id().into()))
}

/// As if the user had left the dialog alone for too long.
async fn nobody_answers(engine: &Rc<Engine>) {
    for seconds in [Duration::ZERO, ANSWER_LIMIT + Duration::from_secs(1)] {
        let tick = move |backend: &mut crate::RealBackend| backend.tick(Instant::now() + seconds);
        engine.client.inspect(tick).await.unwrap();
    }
}

/// From the extra screen to a real one and back again, with every answer. Sessions name what is said here.
#[tokio::test(flavor = "local")]
#[ignore = "needs PipeWire, see tests/desktop.sh"]
async fn a_pipeline_tells_what_it_shows_after_each_answer() {
    if !inside("a_pipeline_tells_what_it_shows_after_each_answer") {
        return;
    }
    use PortalSource::{Chosen, New, Virtual};
    let mut desktop = Desktop::start().await;
    let (_shared, node) = Shared::start().await;
    let engine = engine();
    for start in [begin, begin_rtc] {
        desktop.answers(Answer::Yes(node));
        let opened = start(&engine, Virtual).await.unwrap().expect("a pipeline");
        let (pipeline, mut events) = (opened.handle, opened.events);

        desktop.answers(Answer::Refused);
        change(&engine, &pipeline, New);
        assert_eq!(shown(&mut events).await, shows(Virtual, Some(New)));
        assert_eq!(shown(&mut events).await, shows(Virtual, None));

        // A second wish while the desktop asks about the first. Neither was ever shown.
        desktop.answers(Answer::None);
        while desktop.heard.try_recv().is_ok() {}
        change(&engine, &pipeline, New);
        while desktop.heard.recv().await != Some("dialog") {}
        engine.source_chosen(&source(New));
        while desktop.heard.recv().await != Some("dialog") {}
        nobody_answers(&engine).await;
        assert_eq!(shown(&mut events).await, shows(Virtual, Some(New)));
        assert_eq!(shown(&mut events).await, shows(Virtual, None));

        desktop.answers(Answer::Yes(node));
        change(&engine, &pipeline, New);
        assert_eq!(shown(&mut events).await, shows(New, None));
        // What was new is what was chosen last from then on.
        desktop.answers(Answer::Refused);
        engine.source_chosen(&source(New));
        assert_eq!(shown(&mut events).await, shows(Chosen, Some(New)));
        assert_eq!(shown(&mut events).await, shows(Chosen, None));
        pipeline.stop().await;
    }
    engine.stop_all().await;
    desktop.ends().await;
}

/// The user makes a wish while the dialog is still open for another one, and answers neither.
#[tokio::test(flavor = "local")]
#[ignore = "needs PipeWire, see tests/desktop.sh"]
async fn two_open_wishes_lead_back_to_what_was_shown() {
    if !inside("two_open_wishes_lead_back_to_what_was_shown") {
        return;
    }
    use PortalSource::{Chosen, New, Virtual};
    let mut desktop = Desktop::start().await;
    let (_shared, node) = Shared::start().await;
    desktop.answers(Answer::Yes(node));
    let engine = engine();
    let opened = begin(&engine, Virtual).await.unwrap().expect("a pipeline");
    let (pipeline, mut events) = (opened.handle, opened.events);
    desktop.hears("dialog").await;
    assert!(desktop.extra.load(Ordering::Relaxed));
    desktop.answers(Answer::None);
    for wish in [New, Chosen] {
        change(&engine, &pipeline, wish);
        while desktop.heard.recv().await != Some("dialog") {}
    }
    nobody_answers(&engine).await;
    assert_eq!(shown(&mut events).await, shows(Virtual, Some(Chosen)));
    assert_eq!(shown(&mut events).await, shows(Virtual, None));
    engine.stop_all().await;
    desktop.ends().await;
}

/// Two receivers in one unit wait for the same dialog. Only one of them has shown something before, which is
/// not for the other.
#[tokio::test(flavor = "local")]
#[ignore = "needs PipeWire, see tests/desktop.sh"]
async fn who_joins_an_open_dialog_never_gets_the_picture_before_it() {
    if !inside("who_joins_an_open_dialog_never_gets_the_picture_before_it") {
        return;
    }
    use PortalSource::{Chosen, Virtual};
    let mut desktop = Desktop::start().await;
    let (_shared, node) = Shared::start().await;
    desktop.answers(Answer::Yes(node));
    let engine = engine();
    let opened = begin(&engine, Chosen).await.unwrap().expect("a pipeline");
    let (pipeline, mut events) = (opened.handle, opened.events);
    desktop.hears("dialog").await;
    desktop.answers(Answer::None);
    change(&engine, &pipeline, Virtual);
    desktop.hears("dialog").await;
    let joined = begin(&engine, Virtual);
    sleep(500).await;
    let units = engine.client.inspect(|backend| backend.units()).await;
    assert_eq!(units.unwrap().len(), 1, "they share a unit");
    nobody_answers(&engine).await;
    let (code, text) = error_of(joined).await;
    assert_eq!(code, ErrorCode::SourceGone);
    assert!(text.contains("Nobody chose"), "{text}");
    assert_eq!(shown(&mut events).await, shows(Chosen, Some(Virtual)));
    engine.stop_all().await;
    desktop.ends().await;
}

/// The same where the unit runs on and repeats its last picture meanwhile.
#[tokio::test(flavor = "local")]
#[ignore = "needs PipeWire, see tests/desktop.sh"]
async fn a_start_waits_while_the_desktop_asks_once_more() {
    if !inside("a_start_waits_while_the_desktop_asks_once_more") {
        return;
    }
    use PortalSource::{Chosen, New};
    let mut desktop = Desktop::start().await;
    let (_shared, node) = Shared::start().await;
    desktop.answers(Answer::Yes(node));
    let engine = engine();
    let opened = begin(&engine, New).await.unwrap().expect("a pipeline");
    let (_pipeline, mut events) = (opened.handle, opened.events);
    desktop.hears("dialog").await;
    desktop.answers(Answer::None);
    engine.source_chosen(&source(New));
    while desktop.heard.recv().await != Some("dialog") {}
    let joined = begin_again(&engine, New);
    sleep(1000).await;
    assert!(!joined.is_finished(), "it got what was shown before");
    nobody_answers(&engine).await;
    let (code, _) = error_of(joined).await;
    assert_eq!(code, ErrorCode::SourceGone);
    assert_eq!(shown(&mut events).await, shows(Chosen, Some(New)));
    engine.stop_all().await;
    desktop.ends().await;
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
    let Opened {
        handle: pipeline,
        mut events,
    } = begin(&engine, new).await.unwrap().expect("a pipeline");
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
        assert!(!drain(&mut events).iter().any(stopped));
    };
    desktop.answers(Answer::Refused);
    engine.source_chosen(&source(new));
    while desktop.heard.recv().await != Some("dialog") {}
    // The desktop shares it all the time, so it is not even asked for it.
    desktop.hears("session closed").await;
    shows().await;
    desktop.hears_nothing(500).await;

    // Nobody answers. The pipeline goes by the name of what it shows, so the sessions change it once
    // more.
    desktop.answers(Answer::None);
    engine.source_chosen(&source(new));
    pipeline.update(to(new));
    while desktop.heard.recv().await != Some("dialog") {}
    for seconds in [Duration::ZERO, ANSWER_LIMIT + Duration::from_secs(1)] {
        let tick = move |backend: &mut crate::RealBackend| backend.tick(Instant::now() + seconds);
        engine.client.inspect(tick).await.unwrap();
    }
    shows().await;
    engine.stop_all().await;
    desktop.ends().await;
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
    desktop.ends().await;
}

/// The user ends sharing in the desktop's panel while the dialog for something else is open. No picture may
/// stay on the screens then, and nothing may be shared again: neither with the permission that is kept, nor
/// because of a click on "what was chosen last" that nothing has started for.
#[tokio::test(flavor = "local")]
#[ignore = "needs PipeWire, see tests/desktop.sh"]
async fn what_ends_while_the_desktop_asks_is_over() {
    if !inside("what_ends_while_the_desktop_asks_is_over") {
        return;
    }
    use PortalSource::{Chosen, New, Virtual};
    let mut desktop = Desktop::start().await;
    let (_shared, node) = Shared::start().await;
    let engine = engine();
    for (start, wish, answered) in [
        (
            begin as fn(&Rc<Engine>, PortalSource) -> Begun,
            Virtual,
            false,
        ),
        (begin_rtc, New, false),
        (begin, Virtual, true),
        (begin_rtc, New, true),
    ] {
        engine.source_chosen(&source(Chosen));
        engine.source_chosen(&source(New));
        desktop.answers(Answer::Yes(node));
        let opened = start(&engine, New).await.unwrap().expect("a pipeline");
        let (pipeline, mut events) = (opened.handle, opened.events);
        desktop.hears("dialog").await;
        let first = desktop.sessions.lock().last().cloned().unwrap();
        desktop.answers(Answer::None);
        change(&engine, &pipeline, wish);
        desktop.hears("dialog").await;
        engine.source_chosen(&source(Chosen));
        // Longer than the pipeline needs to repeat what it showed.
        sleep(700).await;
        assert!(
            drain(&mut events)
                .iter()
                .all(|e| !matches!(e, PipelineEvent::Stopped(_)))
        );
        desktop.closes(first).await;
        if answered {
            // As soon as a person can be, so that this may be the first that the engine hears.
            sleep(350).await;
            desktop.refuses().await;
        }
        let ended = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match events.recv().await {
                    Some(PipelineEvent::Stopped(error)) => return error.unwrap(),
                    Some(PipelineEvent::Shows(shown)) => panic!("it is back: {shown:?}"),
                    None => panic!("no reason was told"),
                    _ => {}
                }
            }
        });
        let error = ended.await.expect("it still runs");
        assert_eq!(error.code, ErrorCode::SourceGone);
        assert!(
            error.message.contains("stopped sharing"),
            "{}",
            error.message
        );
        // Nor does a receiver get it that comes back later.
        let (code, _) = error_of(begin_again(&engine, Chosen)).await;
        assert_eq!(code, ErrorCode::SourceGone);
        sleep(500).await;
        while let Ok(heard) = desktop.heard.try_recv() {
            assert!(heard.ends_with("closed"), "{heard}");
        }
    }
    engine.stop_all().await;
    desktop.ends().await;
}

/// Two receivers share an encoder, also after a dialog that led back. The one that is paused gets its own
/// for the same share: nobody is asked, and each hears of it when that has ended.
#[tokio::test(flavor = "local")]
#[ignore = "needs PipeWire, see tests/desktop.sh"]
async fn who_pauses_beside_others_stays_with_what_is_shared() {
    if !inside("who_pauses_beside_others_stays_with_what_is_shared") {
        return;
    }
    use PortalSource::{Chosen, Virtual};
    let mut desktop = Desktop::start().await;
    let (_shared, node) = Shared::start().await;
    desktop.answers(Answer::Yes(node));
    let engine = engine();
    let mut one = begin(&engine, Chosen).await.unwrap().expect("a pipeline");
    let mut two = begin(&engine, Chosen).await.unwrap().expect("a pipeline");
    desktop.answers(Answer::Refused);
    for opened in [&one, &two] {
        change(&engine, &opened.handle, Virtual);
    }
    for opened in [&mut one, &mut two] {
        assert_eq!(
            shown(&mut opened.events).await,
            shows(Chosen, Some(Virtual))
        );
    }
    sleep(500).await;
    while desktop.heard.try_recv().is_ok() {}
    desktop.answers(Answer::None);
    let units = async || {
        let units = engine.client.inspect(|backend| backend.units()).await;
        let units = units.unwrap().into_iter();
        units
            .map(|(_, ids, stats, paused)| (ids.len(), paused, stats.frames > 0))
            .collect::<Vec<_>>()
    };
    assert_eq!(units().await, [(2, false, true)]);
    one.handle.set_paused(true);
    desktop.hears_nothing(1000).await;
    assert_eq!(units().await, [(1, false, true), (1, true, true)]);
    desktop.ends().await;
    for opened in [&mut one, &mut two] {
        let end = async {
            loop {
                match opened.events.recv().await {
                    Some(PipelineEvent::Stopped(error)) => return error.map(|e| e.code),
                    Some(_) => {}
                    None => panic!("it is gone"),
                }
            }
        };
        let end = tokio::time::timeout(Duration::from_secs(10), end).await;
        assert_eq!(end.unwrap(), Some(ErrorCode::SourceGone));
    }
    engine.stop_all().await;
}

/// A click on another kind of source takes the place of the one before, for which the desktop would ask.
#[tokio::test(flavor = "local")]
async fn only_the_last_click_opens_a_dialog() {
    if !inside("only_the_last_click_opens_a_dialog") {
        return;
    }
    let mut desktop = Desktop::start().await;
    let engine = engine();
    for which in PortalSource::ALL {
        engine.source_chosen(&source(*which));
        engine.source_chosen(&SourceSpec::Audio);
        let (code, _) = error_of(begin_again(&engine, *which)).await;
        assert_eq!(code, ErrorCode::SourceGone);
        desktop.hears_nothing(200).await;
    }
    engine.stop_all().await;
}

/// Two devices, of which each shows something else that was chosen in the dialog, by the same name.
/// The dialog opens for both, for one of `wishes` after the other, and the last one stays open for `wait`.
/// Then nobody has chosen anything.
async fn each_goes_back_to_its_own(rtc: bool, wishes: &[PortalSource], wait: Duration) {
    use PortalSource::{Chosen, New};
    let mut desktop = Desktop::start().await;
    let (_one, large) = Shared::of("farscreen-large", 640, 360).await;
    let (_two, small) = Shared::of("farscreen-small", 320, 240).await;
    let engine = engine();
    let start = if rtc { begin_rtc } else { begin };
    // That is how sessions take up "something new" after a failure.
    desktop.answers(Answer::Yes(large));
    engine.source_chosen(&source(Chosen));
    let one = start(&engine, Chosen).await.unwrap().expect("a pipeline");
    desktop.answers(Answer::Yes(small));
    engine.source_chosen(&source(New));
    let two = start(&engine, New).await.unwrap().expect("a pipeline");

    let mut devices = [(one, None, (640, 360)), (two, None, (320, 240))];
    let mut look = |step: &str| {
        for (opened, size, wanted) in &mut devices {
            for event in drain(&mut opened.events) {
                match event {
                    PipelineEvent::Running { width, height, .. } => *size = Some((width, height)),
                    PipelineEvent::Stopped(error) => panic!("it stopped: {error:?}"),
                    _ => {}
                }
            }
            assert_eq!(size.as_ref(), Some(&*wanted), "{step}");
        }
        [0, 1].map(|n| Rc::clone(&devices[n].0.handle))
    };
    sleep(3000).await;
    let pipelines = look("before");

    desktop.answers(Answer::None);
    for wish in wishes {
        engine.source_chosen(&source(*wish));
        for pipeline in &pipelines {
            pipeline.update(to(*wish));
        }
        sleep(1000).await;
    }
    tokio::time::sleep(wait).await;
    while desktop.heard.try_recv().is_ok() {}
    nobody_answers(&engine).await;
    sleep(4000).await;
    look("after");
    while let Ok(heard) = desktop.heard.try_recv() {
        assert!(heard.ends_with("closed"), "{heard}");
    }

    // A change of the settings names the source once more, and is no reason to look for it anew.
    for pipeline in &pipelines {
        let input = EngineInput::Desktop {
            source_id: Chosen.id().into(),
            audio: true,
        };
        pipeline.update(PipelineChange {
            input: Some(input),
            ..PipelineChange::default()
        });
    }
    sleep(3000).await;
    look("after a change of the settings");
    engine.stop_all().await;
    desktop.ends().await;
}

#[tokio::test(flavor = "local")]
#[ignore = "needs PipeWire, see tests/desktop.sh"]
async fn devices_that_share_an_encoder_go_back_to_what_each_showed() {
    if !inside("devices_that_share_an_encoder_go_back_to_what_each_showed") {
        return;
    }
    each_goes_back_to_its_own(false, &[PortalSource::Virtual], Duration::ZERO).await;
}

/// Longer than what nobody uses is kept.
#[tokio::test(flavor = "local")]
#[ignore = "needs PipeWire, see tests/desktop.sh"]
async fn devices_go_back_to_what_each_showed_after_a_long_dialog() {
    if !inside("devices_go_back_to_what_each_showed_after_a_long_dialog") {
        return;
    }
    each_goes_back_to_its_own(true, &[PortalSource::Virtual], Duration::from_secs(12)).await;
}

/// The dialog for something new makes what was new before outdated for everybody else.
#[tokio::test(flavor = "local")]
#[ignore = "needs PipeWire, see tests/desktop.sh"]
async fn devices_go_back_to_what_each_showed_after_another_new_choice() {
    if !inside("devices_go_back_to_what_each_showed_after_another_new_choice") {
        return;
    }
    let wishes = [PortalSource::New, PortalSource::Virtual, PortalSource::New];
    each_goes_back_to_its_own(true, &wishes, Duration::ZERO).await;
}
