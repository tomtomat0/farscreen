//! The talk with a portal that this file plays, on a bus of its own. No dialog is seen anywhere.
//! What needs pictures also needs PipeWire with a session manager, and runs on request:
//! cargo test -p farscreen-video portal -- --ignored --test-threads 1

use std::io::{BufRead, BufReader};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};

use ashpd::zbus::message::Type;
use ashpd::zbus::zvariant::{Fd, ObjectPath, OwnedValue};
use ashpd::zbus::{Connection, Message, MessageStream, connection};
use crossbeam_channel::{Receiver, Sender};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use parking_lot::MutexGuard;

use super::super::outputs::tests::{SOCKET, compositor};
use super::super::pipewire::tests::{DAMAGED, Hanging, LET_GO, MARKED};
use super::*;
use crate::capture::{Capture, CaptureTarget};
use crate::device::{Device, adapter_of};
use crate::portal::{PORTAL_PATH, has_last, offer};
use crate::{
    EncoderChoice, Pacing, Pipeline, PipelineSpec, Profile, RateControl, VideoEngine, VideoEvent,
    VideoParams,
};

/// There is one portal and one set of sessions in a process.
static TURN: Mutex<()> = Mutex::new(());

const REQUEST: &str = "org.freedesktop.portal.Request";
const SESSION: &str = "org.freedesktop.portal.Session";

/// Knows no services but those that a test puts there, so that the portal of this computer is never started.
const BUS_CONFIG: &str = r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>unix:path=FOLDER/bus</listen>
  <servicedir>FOLDER/services</servicedir>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
"#;

#[derive(Clone, Default)]
enum Answer {
    /// The dialog stays open.
    #[default]
    None,
    /// 1 is the user's refusal, 2 is anything else.
    No(u32),
    /// The node, and the token for the next time.
    Yes(u32, &'static str),
}

#[derive(Default)]
struct Manners {
    answer: Answer,
    /// It asks the user in "SelectSources" already, like the one for wlroots: after so long this is the
    /// answer, 0 for yes.
    early: Option<(Duration, u32)>,
    /// Its part for the desktop has crashed and starts with the next session.
    asleep: bool,
    /// Not even then.
    broken: bool,
    /// It is there, but does not get to answering.
    busy: bool,
    /// The same, but only for what begins a session.
    frozen: bool,
    /// Before it says what it offers.
    delay: Duration,
    /// How often it cannot begin a session.
    crashed: u32,
    /// The token that it does not understand.
    bad_token: Option<&'static str>,
    /// Where PipeWire is, if anywhere.
    pipewire: Option<PathBuf>,
    /// Where on the desktop the chosen monitor is, if it says so.
    place: Option<(i32, i32)>,
}

struct Desktop {
    manners: Arc<Mutex<Manners>>,
    heard: Receiver<String>,
    bus: Connection,
    runtime: Option<tokio::runtime::Runtime>,
    children: Vec<Child>,
    folder: PathBuf,
    _turn: MutexGuard<'static, ()>,
}

impl Desktop {
    fn new() -> Self {
        let turn = TURN.lock();
        let folder = std::env::temp_dir().join(format!("farscreen-desktop-{}", next_id()));
        let folder = folder.with_extension(std::process::id().to_string());
        std::fs::create_dir_all(folder.join("services")).unwrap();
        let address = format!("unix:path={}/bus", folder.display());
        let config = folder.join("bus.conf");
        let place = folder.to_str().unwrap();
        std::fs::write(&config, BUS_CONFIG.replace("FOLDER", place)).unwrap();
        let mut daemon = Command::new("dbus-daemon")
            .args([
                "--nofork",
                "--nosyslog",
                "--print-address=1",
                "--config-file",
            ])
            .arg(&config)
            .stdout(Stdio::piped())
            .spawn()
            .expect("dbus-daemon is installed (package dbus)");
        let mut line = String::new();
        let mut out = BufReader::new(daemon.stdout.take().unwrap());
        out.read_line(&mut line).unwrap();
        crate::portal::tests::begin_with(Some(address.clone()));

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let manners = Arc::new(Mutex::new(Manners::default()));
        let (tell, heard) = crossbeam_channel::unbounded();
        let bus = runtime.block_on(async {
            let bus = connection::Builder::address(address.as_str()).unwrap();
            bus.name(PORTAL).unwrap().build().await.unwrap()
        });
        runtime.spawn(play(bus.clone(), Arc::clone(&manners), tell));
        Self {
            manners,
            heard,
            bus,
            runtime: Some(runtime),
            children: vec![daemon],
            folder,
            _turn: turn,
        }
    }

    fn answers(&self, answer: Answer) {
        self.manners.lock().answer = answer;
    }

    /// The portal ends. From then on this file appears when somebody has it started again.
    fn portal_ends(&self) -> PathBuf {
        let started = self.folder.join("started");
        let service = format!(
            "[D-BUS Service]\nName={PORTAL}\nExec=/usr/bin/touch {}\n",
            started.display()
        );
        std::fs::write(self.folder.join("services/portal.service"), service).unwrap();
        self.runtime.as_ref().unwrap().block_on(async {
            let daemon = zbus::fdo::DBusProxy::new(&self.bus).await.unwrap();
            daemon.reload_config().await.unwrap();
            self.bus.release_name(PORTAL).await.unwrap();
        });
        started
    }

    /// Waits for what the portal is told next.
    fn hears(&self, what: &str) {
        let heard = self.heard.recv_timeout(Duration::from_secs(5));
        assert_eq!(heard.as_deref(), Ok(what));
    }

    /// Waits for the end of a session that is given up somewhere between the answer and the first
    /// picture. Until the connection to PipeWire is there, the request is closed as well.
    fn hears_the_end(&self) {
        let heard = self.heard.recv_timeout(Duration::from_secs(5));
        if heard.as_deref() != Ok("request closed") {
            assert_eq!(heard.as_deref(), Ok("session closed"));
            return;
        }
        self.hears("session closed");
    }

    fn hears_nothing(&self, ms: u64) {
        let heard = self.heard.recv_timeout(Duration::from_millis(ms));
        assert!(heard.is_err(), "{heard:?}");
    }

    /// A program that lives as long as this desktop.
    fn run(&mut self, program: &str) {
        let log = std::fs::File::create(self.folder.join(format!("{program}.log"))).unwrap();
        let child = Command::new(program)
            .env("HOME", &self.folder)
            .env("XDG_CONFIG_HOME", self.folder.join(".config"))
            .env("XDG_STATE_HOME", self.folder.join(".state"))
            .env("XDG_RUNTIME_DIR", &self.folder)
            .env(
                "DBUS_SESSION_BUS_ADDRESS",
                format!("unix:path={}/bus", self.folder.display()),
            )
            .env_remove("PIPEWIRE_REMOTE")
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn();
        self.children.push(child.expect(program));
    }

    /// Starts PipeWire. Sound cards and cameras stay out of it.
    fn with_pipewire() -> Self {
        let mut desktop = Self::new();
        // For WirePlumber 0.4 and for 0.5.
        let old = desktop.folder.join(".config/wireplumber/bluetooth.lua.d");
        std::fs::create_dir_all(&old).unwrap();
        let off = "bluez_monitor.enabled = false\nbluez_midi_monitor.enabled = false\n";
        let off = format!("{off}bluez_monitor.properties[\"with-logind\"] = false\n");
        std::fs::write(old.join("80-off.lua"), off).unwrap();
        let new = desktop
            .folder
            .join(".config/wireplumber/wireplumber.conf.d");
        std::fs::create_dir_all(&new).unwrap();
        let off = "wireplumber.profiles = { main = { hardware.bluetooth = disabled, \
                   support.logind = disabled } }\n";
        std::fs::write(new.join("80-off.conf"), off).unwrap();
        desktop.start_pipewire();
        desktop
    }

    fn start_pipewire(&mut self) {
        self.run("pipewire");
        let socket = self.folder.join("pipewire-0");
        assert!(within(5000, || socket.exists()), "PipeWire does not run");
        self.run("wireplumber");
        self.manners.lock().pipewire = Some(socket);
    }

    /// PipeWire crashes. Everything but the bus goes with it.
    fn end_pipewire(&mut self) {
        for mut child in self.children.drain(1..) {
            child.kill().unwrap();
            child.wait().unwrap();
        }
        let _ = std::fs::remove_file(self.folder.join("pipewire-0"));
    }

    /// The number of a node by its name.
    fn node(&self, name: &str) -> u32 {
        let mut found = None;
        let there = within(10_000, || {
            let list = Command::new("pw-cli")
                .args(["ls", "Node"])
                .env("XDG_RUNTIME_DIR", &self.folder)
                .output()
                .expect("pw-cli is installed (package pipewire-bin)");
            let list = String::from_utf8(list.stdout).unwrap();
            let mut id = None;
            for line in list.lines().map(str::trim) {
                if let Some(line) = line.strip_prefix("id ") {
                    id = line.split(',').next().and_then(|id| id.parse().ok());
                } else if line == format!("node.name = \"{name}\"") {
                    found = id;
                }
            }
            found.is_some()
        });
        assert!(there, "no node {name}");
        found.unwrap()
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        // The sessions of this test must not end up in the next one.
        for choice in Choice::ALL {
            let_go(choice);
        }
        drop(self.runtime.take());
        for mut child in self.children.drain(..).rev() {
            let _ = child.kill();
            let _ = child.wait();
        }
        crate::portal::tests::begin_with(None);
        let _ = std::fs::remove_dir_all(&self.folder);
    }
}

fn within(ms: u64, mut done: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + Duration::from_millis(ms);
    while !done() {
        if Instant::now() > end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    true
}

type Options = HashMap<String, OwnedValue>;

fn text(options: &Options, name: &str) -> String {
    let value = options.get(name).cloned();
    value.map_or("-".into(), |value| String::try_from(value).unwrap())
}

fn number(options: &Options, name: &str) -> u32 {
    options.get(name).map_or(0, |v| u32::try_from(v).unwrap())
}

/// Plays the portal until the bus is gone.
async fn play(bus: Connection, manners: Arc<Mutex<Manners>>, tell: Sender<String>) {
    let mut messages = MessageStream::from(&bus);
    while let Some(Ok(message)) = messages.next().await {
        if message.message_type() == Type::MethodCall {
            // One that takes its time does not hold up the others.
            tokio::spawn(reply(
                bus.clone(),
                Arc::clone(&manners),
                tell.clone(),
                message,
            ));
        }
    }
}

async fn reply(
    bus: Connection,
    manners: Arc<Mutex<Manners>>,
    tell: Sender<String>,
    message: Message,
) {
    let header = message.header();
    let member = header.member().unwrap().as_str().to_owned();
    let path = header.path().unwrap().to_string();
    let sender = header.sender().unwrap().to_string();
    let own = sender.trim_start_matches(':').replace('.', "_");
    let body = message.body();
    let options: Options = match member.as_str() {
        "CreateSession" => body.deserialize().unwrap(),
        "SelectSources" | "OpenPipeWireRemote" => {
            let (session, options): (ObjectPath<'_>, Options) = body.deserialize().unwrap();
            *LAST.lock() = Some((sender.clone(), session.to_string()));
            options
        }
        "Start" => {
            let (_, _, options): (ObjectPath<'_>, String, Options) = body.deserialize().unwrap();
            options
        }
        _ => Options::new(),
    };
    let request = format!(
        "{PORTAL_PATH}/request/{own}/{}",
        text(&options, "handle_token").replace('-', "none")
    );
    let request = ObjectPath::try_from(request).unwrap();
    let mut answer = None;
    match member.as_str() {
        "GetAll" => {
            let delay = manners.lock().delay;
            tokio::time::sleep(delay).await;
            if manners.lock().busy {
                let name = "org.freedesktop.DBus.Error.NoReply";
                bus.reply_error(&header, name, &"too late").await.unwrap();
                return;
            }
            let sources = if manners.lock().asleep { 0u32 } else { 7 };
            let all = HashMap::from([
                ("version", Value::from(5u32)),
                ("AvailableSourceTypes", Value::from(sources)),
                ("AvailableCursorModes", Value::from(7u32)),
            ]);
            let _ = bus.reply(&header, &all).await;
        }
        "CreateSession" if manners.lock().frozen => {
            let name = "org.freedesktop.DBus.Error.NoReply";
            bus.reply_error(&header, name, &"too late").await.unwrap();
        }
        "CreateSession" => {
            bus.reply(&header, &request).await.unwrap();
            let mut manners = manners.lock();
            manners.asleep = manners.broken;
            let session = format!(
                "{PORTAL_PATH}/session/{own}/{}",
                text(&options, "session_handle_token")
            );
            let results = HashMap::from([("session_handle", Value::from(session))]);
            answer = Some(match manners.crashed {
                0 => (0, results),
                _ => (2, HashMap::new()),
            });
            manners.crashed = manners.crashed.saturating_sub(1);
        }
        "SelectSources" => {
            let token = text(&options, "restore_token");
            let _ = tell.send(format!(
                "select {} token {token} persist {} cursor {}",
                number(&options, "types"),
                number(&options, "persist_mode"),
                number(&options, "cursor_mode"),
            ));
            if manners.lock().bad_token == Some(&*token) {
                let name = "org.freedesktop.portal.Error.InvalidArgument";
                bus.reply_error(&header, name, &"what is that")
                    .await
                    .unwrap();
                return;
            }
            bus.reply(&header, &request).await.unwrap();
            let early = manners.lock().early;
            let (after, code) = early.unwrap_or_default();
            tokio::time::sleep(after).await;
            answer = Some((code, HashMap::new()));
        }
        "Start" => {
            let _ = tell.send("start".into());
            *QUESTION.lock() = Some((sender.clone(), request.to_string()));
            bus.reply(&header, &request).await.unwrap();
            let place = manners.lock().place;
            answer = match manners.lock().answer {
                Answer::None => None,
                Answer::No(code) => Some((code, HashMap::new())),
                Answer::Yes(node, token) => {
                    let mut about = HashMap::from([("source_type", Value::from(1u32))]);
                    if let Some(place) = place {
                        about.insert("position", Value::from(place));
                    }
                    let streams = Value::from(vec![(node, about)]);
                    let token = Value::from(token);
                    let results = HashMap::from([("streams", streams), ("restore_token", token)]);
                    Some((0, results))
                }
            };
        }
        "OpenPipeWireRemote" => {
            let socket = manners.lock().pipewire.clone();
            let end = match socket {
                Some(socket) => UnixStream::connect(socket).unwrap(),
                // Nobody is at the other end.
                None => UnixStream::pair().unwrap().0,
            };
            bus.reply(&header, &Fd::from(&end)).await.unwrap();
        }
        "Close" => {
            let kind = match path.contains("/request/") {
                true => "request",
                false => "session",
            };
            let _ = tell.send(format!("{kind} closed"));
            let _ = bus.reply(&header, &()).await;
        }
        _ => {
            let name = "org.freedesktop.DBus.Error.UnknownMethod";
            let _ = bus.reply_error(&header, name, &member).await;
        }
    }
    if let Some((code, results)) = answer {
        bus.emit_signal(
            Some(sender.as_str()),
            &request,
            REQUEST,
            "Response",
            &(code, results),
        )
        .await
        .unwrap();
    }
}

/// Who asked for something last, and the request that is answered.
static QUESTION: Mutex<Option<(String, String)>> = Mutex::new(None);
/// Who chose in a session last, and its path.
static LAST: Mutex<Option<(String, String)>> = Mutex::new(None);

impl Desktop {
    /// "Stop sharing" in the desktop's panel.
    fn end_session(&self) {
        self.end(LAST.lock().clone().unwrap());
    }

    /// The same for a session that is not the last one.
    fn end(&self, (owner, session): (String, String)) {
        let details = (HashMap::<&str, Value<'_>>::new(),);
        let to = Some(owner.as_str());
        let sending = self
            .bus
            .emit_signal(to, session.as_str(), SESSION, "Closed", &details);
        self.runtime.as_ref().unwrap().block_on(sending).unwrap();
    }

    /// The user picks this node in the dialog that is open.
    fn yes(&self, node: u32) {
        let (owner, request) = QUESTION.lock().clone().unwrap();
        let streams = Value::from(vec![(node, HashMap::<&str, Value<'_>>::new())]);
        let answer = (0u32, HashMap::from([("streams", streams)]));
        let to = Some(owner.as_str());
        let sending = (self.bus).emit_signal(to, request.as_str(), REQUEST, "Response", &answer);
        self.runtime.as_ref().unwrap().block_on(sending).unwrap();
    }
}

/// As the user starts it.
fn open(choice: Choice) -> Arc<Capture> {
    crate::portal::may_ask(choice);
    open_again(choice)
}

/// After a failure.
fn open_again(choice: Choice) -> Arc<Capture> {
    let device = Device::open(adapter_of(None, &[]).unwrap()).unwrap();
    Capture::start(Arc::new(device), CaptureTarget::Portal(choice)).unwrap()
}

/// How the capture ended.
fn end(capture: &Capture) -> Option<VideoError> {
    assert!(within(8000, || capture.is_closed()), "it goes on");
    assert!(!capture.is_asking());
    capture.failure()
}

#[test]
fn a_refusal_is_told_and_forgets_what_was_chosen() {
    let desktop = Desktop::new();
    keep_token(Choice::Last, Some("old"));
    desktop.answers(Answer::No(1));
    let capture = open(Choice::Last);
    desktop.hears("select 3 token old persist 2 cursor 2");
    desktop.hears("start");
    assert!(matches!(end(&capture), Some(VideoError::Refused)));
    assert!(!has_last());
    desktop.hears("session closed");
    assert!(capture.latest().is_none());

    // Who tries again is asked again.
    drop(capture);
    let _capture = open(Choice::Last);
    desktop.hears("select 3 token - persist 2 cursor 2");
    desktop.hears("start");
}

#[test]
fn a_refusal_of_something_new_keeps_what_was_chosen_before() {
    let desktop = Desktop::new();
    keep_token(Choice::Last, Some("old"));
    desktop.answers(Answer::No(1));
    let capture = open(Choice::New);
    desktop.hears("select 3 token - persist 2 cursor 2");
    assert!(matches!(end(&capture), Some(VideoError::Refused)));
    assert!(has_last());
    desktop.answers(Answer::No(2));
    let capture = open(Choice::Virtual);
    assert!(matches!(end(&capture), Some(VideoError::System { .. })));
}

#[test]
fn a_dialog_goes_away_with_the_last_who_waits_for_it() {
    let desktop = Desktop::new();
    let first = open(Choice::Last);
    desktop.hears("select 3 token - persist 2 cursor 2");
    desktop.hears("start");
    // The same question is asked once.
    let second = open(Choice::Last);
    desktop.hears_nothing(200);
    drop(first);
    desktop.hears_nothing(200);
    assert!(second.is_asking() && !second.is_closed());
    drop(second);
    desktop.hears("request closed");
    desktop.hears("session closed");

    // An extra screen is another question.
    let extra = open(Choice::Virtual);
    desktop.hears("select 4 token - persist 2 cursor 2");
    desktop.hears("start");
    drop(extra);
    desktop.hears("request closed");
}

/// A receiver that was away gets back what the desktop shares without a question, and no more.
#[test]
fn only_a_wish_of_the_user_opens_the_dialog() {
    let desktop = Desktop::new();
    for choice in Choice::ALL {
        let capture = open_again(choice);
        assert!(matches!(end(&capture), Some(VideoError::NeedsDialog)));
    }
    desktop.hears_nothing(200);

    // What was chosen is a closed window by now, so the desktop asks although it was shown a token.
    keep_token(Choice::Last, Some("old"));
    let capture = open_again(Choice::Last);
    desktop.hears("select 3 token old persist 2 cursor 2");
    desktop.hears("start");
    assert!(matches!(end(&capture), Some(VideoError::NeedsDialog)));
    desktop.hears("request closed");
    desktop.hears("session closed");
    assert!(!has_last());

    // A wish is good for one start, also when that joins what is shared already.
    let first = open(Choice::Last);
    desktop.hears("select 3 token - persist 2 cursor 2");
    desktop.hears("start");
    crate::portal::may_ask(Choice::Last);
    drop(first);
    desktop.hears("request closed");
    desktop.hears("session closed");
    let capture = open_again(Choice::Last);
    assert!(matches!(end(&capture), Some(VideoError::NeedsDialog)));
    desktop.hears_nothing(200);
}

/// Somebody chooses something else while a pipeline still waits or shows.
#[test]
fn asking_again_begins_a_question_of_its_own() {
    let desktop = Desktop::new();
    let first = open(Choice::New);
    desktop.hears("select 3 token - persist 2 cursor 2");
    desktop.hears("start");
    crate::portal::ask_again();
    assert!(first.is_outdated() && first.is_asking() && !first.is_closed());
    let second = open(Choice::New);
    desktop.hears("select 3 token - persist 2 cursor 2");
    desktop.hears("start");
    assert!(!second.is_outdated());
    // The first one goes for itself, and the second one is what others share.
    drop(first);
    desktop.hears("request closed");
    desktop.hears("session closed");
    let third = open(Choice::New);
    desktop.hears_nothing(200);
    drop(second);
    desktop.hears_nothing(200);
    assert!(third.is_asking() && !third.is_closed());
    drop(third);
    desktop.hears("request closed");
}

#[test]
fn a_capture_that_is_dropped_at_once_asks_nobody() {
    let desktop = Desktop::new();
    desktop.manners.lock().delay = Duration::from_millis(300);
    drop(open(Choice::Last));
    desktop.hears_nothing(700);
}

#[test]
fn the_permission_is_used_once_and_replaced() {
    let desktop = Desktop::new();
    let file = desktop.folder.join("token");
    crate::portal::set_token_file(&file);
    let kept = || std::fs::read_to_string(&file).unwrap_or_default();
    desktop.answers(Answer::Yes(1, "one"));
    // Nobody is at the other end of the connection to PipeWire, so there are no pictures.
    let capture = open(Choice::Last);
    desktop.hears("select 3 token - persist 2 cursor 2");
    assert!(within(5000, || kept() == "screen one\n"), "{}", kept());
    drop(capture);
    desktop.hears("start");
    desktop.hears_the_end();
    desktop.answers(Answer::Yes(1, "two"));
    let capture = open(Choice::Last);
    desktop.hears("select 3 token one persist 2 cursor 2");
    desktop.hears("start");
    assert!(within(5000, || kept() == "screen two\n"), "{}", kept());
    drop(capture);
    desktop.hears_the_end();

    // One that the portal does not take is dropped, and the user is asked.
    desktop.manners.lock().bad_token = Some("two");
    desktop.answers(Answer::No(2));
    let capture = open(Choice::Last);
    desktop.hears("select 3 token two persist 2 cursor 2");
    desktop.hears("session closed");
    desktop.hears("select 3 token - persist 2 cursor 2");
    desktop.hears("start");
    assert!(matches!(end(&capture), Some(VideoError::System { .. })));
    assert_eq!(kept(), "");
}

#[test]
fn a_portal_that_is_just_starting_gets_another_chance() {
    let desktop = Desktop::new();
    desktop.manners.lock().crashed = 2;
    desktop.answers(Answer::No(1));
    let capture = open(Choice::Last);
    desktop.hears("select 3 token - persist 2 cursor 2");
    assert!(matches!(end(&capture), Some(VideoError::Refused)));
}

/// The portal for wlroots runs its chooser before "Start".
#[test]
fn a_desktop_that_asks_early_is_understood_as_well() {
    let desktop = Desktop::new();
    let after = |ms, code| desktop.manners.lock().early = Some((Duration::from_millis(ms), code));
    after(700, 1);
    keep_token(Choice::Last, Some("old"));
    let capture = open(Choice::Last);
    desktop.hears("select 3 token old persist 2 cursor 2");
    assert!(capture.is_asking());
    desktop.hears("session closed");
    assert!(matches!(end(&capture), Some(VideoError::Refused)));
    assert!(!has_last());

    // Nobody says no as fast as a program that is not there.
    after(0, 1);
    let missing = end(&open(Choice::New)).unwrap().to_string();
    assert!(missing.contains("slurp"), "{missing}");
    desktop.hears("select 3 token - persist 2 cursor 2");
    desktop.hears("session closed");

    // Without a wish of the user its dialog does not stay either, and does not come back.
    after(60_000, 0);
    keep_token(Choice::Last, Some("old"));
    let capture = open_again(Choice::Last);
    desktop.hears("select 3 token old persist 2 cursor 2");
    desktop.hears("session closed");
    assert!(matches!(end(&capture), Some(VideoError::NeedsDialog)));
    assert!(!has_last());

    // Whoever does not wait any more is not asked any more.
    let capture = open(Choice::Last);
    desktop.hears("select 3 token - persist 2 cursor 2");
    drop(capture);
    assert!(within(1000, || CASTS.lock().is_empty()));
}

/// The desktop's part of the portal has crashed. The portal offers nothing then, until somebody makes it
/// start that part again.
#[test]
fn a_portal_that_offers_nothing_is_woken_up() {
    let desktop = Desktop::new();
    desktop.manners.lock().asleep = true;
    desktop.answers(Answer::No(1));
    let capture = open(Choice::Last);
    desktop.hears("session closed");
    desktop.hears("select 3 token - persist 2 cursor 2");
    desktop.hears("start");
    assert!(matches!(end(&capture), Some(VideoError::Refused)));
}

/// GNOME's portal goes on offering nothing after its other part alone has crashed.
#[test]
fn a_portal_that_stays_without_an_offer_is_told_apart() {
    let desktop = Desktop::new();
    let broken = Manners {
        asleep: true,
        broken: true,
        ..Manners::default()
    };
    *desktop.manners.lock() = broken;
    for choice in Choice::ALL {
        let failure = end(&open(choice));
        assert!(matches!(failure, Some(VideoError::Asleep)), "{failure:?}");
    }
    desktop.hears("session closed");
}

#[test]
fn a_portal_that_is_only_slow_is_not_called_missing() {
    let desktop = Desktop::new();
    desktop.manners.lock().busy = true;
    let failure = end(&open(Choice::Last));
    assert!(
        matches!(failure, Some(VideoError::NoAnswer(_))),
        "{failure:?}"
    );
    // Where nobody was asked, what was shared before can be tried again.
    keep_token(Choice::Last, Some("old"));
    let failure = end(&open_again(Choice::Last));
    assert!(
        matches!(failure, Some(VideoError::Interrupted(_))),
        "{failure:?}"
    );
    assert!(has_last());
    let late = std::io::Error::from(std::io::ErrorKind::TimedOut);
    assert!(is_slow(&late.into()));
    assert!(!is_slow(&zbus::Error::InterfaceNotFound));
}

#[test]
fn the_end_of_the_portal_ends_the_wait() {
    let desktop = Desktop::new();
    let capture = open(Choice::Last);
    desktop.hears("select 3 token - persist 2 cursor 2");
    desktop.hears("start");
    let bus = desktop.bus.clone();
    let runtime = desktop.runtime.as_ref().unwrap();
    runtime.block_on(bus.release_name(PORTAL)).unwrap();
    assert!(matches!(end(&capture), Some(VideoError::System { .. })));

    // Without any portal it is said what is missing.
    let capture = open(Choice::Last);
    let missing = end(&capture).unwrap().to_string();
    assert!(missing.contains("xdg-desktop-portal"), "{missing}");
}

/// When the desktop ends, a portal that begins anew would be in the way of that.
#[test]
fn nobody_starts_the_portal_again_to_say_goodbye() {
    let desktop = Desktop::new();
    let capture = open(Choice::Last);
    desktop.hears("select 3 token - persist 2 cursor 2");
    desktop.hears("start");
    let started = desktop.portal_ends();
    assert!(matches!(end(&capture), Some(VideoError::System { .. })));
    assert!(!started.exists(), "for the end of the session");
    drop(capture);

    // The same in the moment before the end of the portal is known.
    let desktop = {
        drop(desktop);
        Desktop::new()
    };
    let runtime = runtime().unwrap();
    let talk = runtime.block_on(Talk::prepare(Choice::New, true)).unwrap();
    let started = desktop.portal_ends();
    runtime.block_on(talk.cancel());
    assert!(!started.exists(), "for the end of the dialog");

    // Whoever wants to share does start it.
    let _capture = open(Choice::Last);
    assert!(within(5000, || started.exists()));
}

/// Nor to see what it offers, which is what it did before.
#[test]
fn a_look_does_not_start_a_portal_that_has_gone() {
    let desktop = Desktop::new();
    assert!(within(3000, || offer().is_some()));
    let before = offer().unwrap();
    assert!(before.is_some());
    let started = desktop.portal_ends();
    crate::portal::tests::look_again();
    assert_eq!(offer(), Some(before));
    assert!(!started.exists());
}

/// Nor to go on with what was sent before the dialog that ended with it.
#[test]
fn a_start_that_nobody_wished_for_gives_a_portal_that_has_gone_time() {
    let desktop = Desktop::new();
    keep_token(Choice::Last, Some("old"));
    let started = desktop.portal_ends();
    let capture = open_again(Choice::Last);
    assert!(!within(3000, || started.exists()));
    // Whoever gives up meanwhile does not wait for it.
    let asked = Instant::now();
    drop(capture);
    assert!(asked.elapsed() < Duration::from_secs(1));
    assert!(!started.exists());

    // It comes back only for this if it does not come by itself.
    let _capture = open_again(Choice::Last);
    assert!(!within(8000, || started.exists()));
    assert!(within(6000, || started.exists()));
}

/// The same for the dialog that ended with the portal and opens again by itself. A click does not wait.
#[test]
fn a_dialog_that_opens_again_gives_a_portal_that_has_gone_time() {
    for choice in Choice::ALL {
        let desktop = Desktop::new();
        let started = desktop.portal_ends();
        crate::portal::may_ask_again(choice);
        let _waits = open_again(choice);
        assert!(!within(2000, || started.exists()), "{choice:?}");
        // On the same thing again, or on something else.
        crate::portal::may_ask(Choice::New);
        assert!(within(2000, || started.exists()), "{choice:?}");
    }
}

/// The dialog of wlroots is open before "Start".
#[test]
fn the_end_of_the_portal_ends_an_early_dialog_too() {
    let desktop = Desktop::new();
    desktop.manners.lock().early = Some((Duration::from_secs(60), 0));
    let capture = open(Choice::Last);
    desktop.hears("select 3 token - persist 2 cursor 2");
    desktop.end_session();
    assert!(matches!(end(&capture), Some(VideoError::System { .. })));
    drop(capture);

    // Nobody was asked, so the permission stays.
    keep_token(Choice::Last, Some("old"));
    let capture = open_again(Choice::Last);
    desktop.hears("select 3 token old persist 2 cursor 2");
    let bus = desktop.bus.clone();
    let runtime = desktop.runtime.as_ref().unwrap();
    runtime.block_on(bus.release_name(PORTAL)).unwrap();
    assert!(matches!(end(&capture), Some(VideoError::Interrupted(_))));
    assert!(has_last());
}

#[test]
fn the_offer_is_known_without_a_long_wait() {
    let desktop = Desktop::new();
    desktop.manners.lock().delay = Duration::from_millis(900);
    let asked = Instant::now();
    assert!(offer().is_none());
    let waited = asked.elapsed();
    assert!(waited < Duration::from_millis(600), "{waited:?}");
    // Only the first one waits.
    let asked = Instant::now();
    assert!(offer().is_none());
    assert!(asked.elapsed() < Duration::from_millis(100));
    assert!(within(3000, || offer().is_some()));
    let offer = offer().unwrap().unwrap();
    assert!(Choice::ALL.into_iter().all(|choice| offer.has(choice)));
    // Asking what there is starts nothing.
    desktop.hears_nothing(100);
}

#[test]
fn a_desktop_without_a_portal_is_told_apart() {
    let desktop = Desktop::new();
    let bus = desktop.bus.clone();
    let runtime = desktop.runtime.as_ref().unwrap();
    runtime.block_on(bus.release_name(PORTAL)).unwrap();
    assert!(within(3000, || offer().is_some()));
    assert_eq!(offer(), Some(None));
}

/// It would be said that the portal has to be installed, or that there is no extra screen.
#[test]
fn a_portal_that_stands_still_is_not_taken_for_a_missing_one() {
    let desktop = Desktop::new();
    desktop.manners.lock().busy = true;
    assert!(!within(500, || offer().is_some()));
    desktop.manners.lock().busy = false;
    assert!(within(3000, || offer().is_some()));
    assert!(offer().unwrap().is_some());
}

/// Also while the desktop's part of it is only just woken. Logging out would not help then.
#[test]
fn a_portal_that_stands_still_is_not_taken_for_one_that_does_not_work() {
    let desktop = Desktop::new();
    desktop.manners.lock().frozen = true;
    for asleep in [false, true] {
        desktop.manners.lock().asleep = asleep;
        let err = end(&open(Choice::Last));
        assert!(matches!(err, Some(VideoError::NoAnswer(_))), "{err:?}");
    }
}

fn spec(choice: Choice) -> PipelineSpec {
    PipelineSpec {
        source: Some(CaptureTarget::Portal(choice).into()),
        video: VideoParams {
            max_width: 640,
            max_height: 360,
            fps: 30,
            bitrate_kbps: 1000,
            underscan_percent: 0.0,
        },
        pacing: Pacing::Constant,
        profile: Profile::High,
        rate_control: RateControl::Steady,
        key_frame_interval: None,
        encoder: EncoderChoice::Software,
    }
}

type Log = Arc<Mutex<Vec<VideoEvent>>>;

fn begin(engine: &VideoEngine, choice: Choice) -> (Pipeline, Log) {
    let log = Log::default();
    let sink = Arc::clone(&log);
    crate::portal::may_ask(choice);
    let started = engine.start(spec(choice), move |event| sink.lock().push(event));
    (started.unwrap(), log)
}

fn closed(log: &Log) -> usize {
    let log = log.lock();
    let closed = log.iter().filter(|e| matches!(e, VideoEvent::SourceClosed));
    closed.count()
}

#[test]
fn a_pipeline_waits_for_the_answer_and_does_not_ask_twice() {
    let desktop = Desktop::new();
    let engine = VideoEngine::new();
    let (pipeline, log) = begin(&engine, Choice::Last);
    desktop.hears("select 3 token - persist 2 cursor 2");
    desktop.hears("start");
    // Longer than a source that is open may take for its first picture.
    std::thread::sleep(Duration::from_millis(2500));
    assert!(
        log.lock().is_empty(),
        "nothing is sent while the user thinks"
    );
    assert!(pipeline.is_asking());
    pipeline.stop();
    desktop.hears("request closed");
    desktop.hears("session closed");

    desktop.answers(Answer::No(1));
    let (pipeline, log) = begin(&engine, Choice::Last);
    desktop.hears("select 3 token - persist 2 cursor 2");
    desktop.hears("start");
    assert!(within(5000, || closed(&log) == 1));
    assert!(!pipeline.is_asking());
    assert!(matches!(
        pipeline.capture_failure(),
        Some(VideoError::Refused)
    ));
    desktop.hears("session closed");
    // Neither standby nor anything else opens the dialog again,
    assert!(pipeline.suspend(Duration::from_secs(5)));
    pipeline.resume();
    desktop.hears_nothing(2500);
    assert_eq!(closed(&log), 1);
    assert!(matches!(
        pipeline.capture_failure(),
        Some(VideoError::Refused)
    ));
    // only somebody who sets the source again because the user wants it.
    desktop.answers(Answer::None);
    crate::portal::may_ask(Choice::New);
    pipeline.set_source(Some(CaptureTarget::Portal(Choice::New).into()));
    desktop.hears("select 3 token - persist 2 cursor 2");
    desktop.hears("start");
    assert!(within(1000, || pipeline.is_asking()));
    // Something else is shown before there is an answer, and nobody waits for one any more.
    pipeline.set_source(None);
    desktop.hears("request closed");
    assert!(within(1000, || !pipeline.is_asking()));
    pipeline.stop();
}

/// A node with pictures of one colour.
struct Producer {
    pipeline: gst::Pipeline,
    source: gst_app::AppSrc,
    next: std::cell::Cell<u64>,
}

impl Producer {
    fn new(desktop: &Desktop, name: &str) -> Self {
        gst::init().unwrap();
        let socket = desktop.folder.join("pipewire-0");
        let sink = gst::ElementFactory::make("pipewiresink")
            .property_from_str("mode", "provide")
            .property("client-name", name)
            .property("sync", false)
            .build()
            .unwrap();
        let remote = UnixStream::connect(socket).unwrap();
        sink.set_property("fd", std::os::fd::IntoRawFd::into_raw_fd(remote));
        let about = gst::Structure::builder("properties")
            .field("node.name", name)
            .field("media.class", "Video/Source");
        sink.set_property("stream-properties", about.build());
        let source = gst_app::AppSrc::builder()
            .format(gst::Format::Time)
            .is_live(true)
            .build();
        let pipeline = gst::Pipeline::new();
        let first: &gst::Element = gst::prelude::Cast::upcast_ref(&source);
        pipeline.add_many([first, &sink]).unwrap();
        source.link(&sink).unwrap();
        source.set_caps(Some(&Self::caps(64, 48)));
        pipeline.set_state(gst::State::Playing).unwrap();
        Self {
            pipeline,
            source,
            next: Default::default(),
        }
    }

    fn caps(width: u32, height: u32) -> gst::Caps {
        let info = gst_video::VideoInfo::builder(gst_video::VideoFormat::Rgbx, width, height);
        let info = info.fps(gst::Fraction::new(30, 1)).build().unwrap();
        info.to_caps().unwrap()
    }

    fn show(&self, width: u32, height: u32, color: [u8; 4]) {
        let at = self.next.replace(self.next.get() + 1);
        self.show_at(width, height, color, gst::ClockTime::from_mseconds(at * 33));
    }

    fn show_at(&self, width: u32, height: u32, color: [u8; 4], time: gst::ClockTime) {
        let mut buffer = gst::Buffer::from_slice(color.repeat((width * height) as usize));
        buffer.get_mut().unwrap().set_pts(time);
        self.source.set_caps(Some(&Self::caps(width, height)));
        self.source.push_buffer(buffer).unwrap();
    }
}

impl Drop for Producer {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

/// The size and the first pixel, as blue, green and red.
fn seen(capture: &Capture) -> Option<(Size, [u8; 3])> {
    let picture = capture.latest()?;
    Some((picture.size, picture.planes.data[..3].try_into().unwrap()))
}

/// While it lives, pictures arrive marked as damaged.
struct Marking;

impl Marking {
    fn begin() -> Self {
        DAMAGED.store(true, Ordering::Release);
        Self
    }
}

impl Drop for Marking {
    fn drop(&mut self) {
        DAMAGED.store(false, Ordering::Release);
    }
}

const RED: [u8; 4] = [255, 0, 0, 255];
const GREEN: [u8; 4] = [0, 255, 0, 255];

/// Draws until `capture` shows it.
fn is_followed(source: &Producer, capture: &Capture, size: Size, color: [u8; 4]) -> bool {
    let wanted = Some((size, [color[2], color[1], color[0]]));
    within(8000, || {
        source.show(size.width, size.height, color);
        std::thread::sleep(Duration::from_millis(20));
        seen(capture) == wanted
    })
}

#[test]
#[ignore = "needs PipeWire"]
fn the_picture_is_followed_until_the_desktop_ends_it() {
    let desktop = Desktop::with_pipewire();
    let source = Producer::new(&desktop, "screen");
    desktop.answers(Answer::Yes(desktop.node("screen"), "one"));
    let capture = open(Choice::Last);
    assert!(is_followed(&source, &capture, Size::new(64, 48), RED));
    assert!(!capture.is_asking());
    let age = Timestamp::now().since(capture.latest().unwrap().time);
    assert!(age < Duration::from_secs(1), "{age:?}");
    // `pipewiresink` cannot change its size, so that takes a real desktop.
    assert!(is_followed(&source, &capture, Size::new(64, 48), GREEN));

    // It ends by itself only when the desktop says so.
    std::thread::sleep(Duration::from_millis(500));
    assert!(!capture.is_closed());
    desktop.end_session();
    assert!(end(&capture).is_none());
    // The last picture stays for those who still show it.
    assert!(capture.latest().is_some());
}

/// The portal for wlroots begins with a picture of time 0 now and then. All that follow have the time of
/// this computer.
#[test]
#[ignore = "needs PipeWire"]
fn a_first_picture_from_long_ago_does_not_hold_up_the_others() {
    let desktop = Desktop::with_pipewire();
    let source = Producer::new(&desktop, "screen");
    desktop.answers(Answer::Yes(desktop.node("screen"), "one"));
    let capture = open(Choice::Last);
    assert!(within(8000, || {
        source.show_at(64, 48, RED, gst::ClockTime::ZERO);
        std::thread::sleep(Duration::from_millis(20));
        capture.latest().is_some()
    }));
    assert!(within(3000, || {
        let now = gst::ClockTime::from_nseconds(Timestamp::now().0 as u64 * 100);
        source.show_at(64, 48, GREEN, now);
        std::thread::sleep(Duration::from_millis(20));
        seen(&capture).is_some_and(|(_, color)| color == [0, 255, 0])
    }));
}

/// Otherwise `pipewiresrc` can hang for good, see `Held` in `pipewire.rs`.
#[test]
#[ignore = "needs PipeWire"]
fn buffers_go_back_on_the_thread_that_brings_them() {
    let desktop = Desktop::with_pipewire();
    let source = Producer::new(&desktop, "screen");
    desktop.answers(Answer::Yes(desktop.node("screen"), "one"));
    LET_GO.lock().clear();
    // One that is held for longer because it is damaged, and then others.
    let marking = Marking::begin();
    let capture = open(Choice::Last);
    assert!(within(8000, || {
        source.show(64, 48, RED);
        std::thread::sleep(Duration::from_millis(300));
        capture.latest().is_some()
    }));
    drop(marking);
    let _wanted = capture.subscribe(None, 100);
    for color in [GREEN, RED, GREEN] {
        assert!(is_followed(&source, &capture, Size::new(64, 48), color));
    }
    let threads = LET_GO.lock().clone();
    assert!(threads.len() > 3, "{threads:?}");
    let right = |name: &String| name.starts_with("pipewiresrc");
    assert!(threads.iter().all(right), "{threads:?}");
}

#[test]
#[ignore = "needs PipeWire"]
fn a_share_that_hangs_is_given_up_and_a_still_one_not() {
    let desktop = Desktop::with_pipewire();
    let source = Producer::new(&desktop, "screen");
    let other = Producer::new(&desktop, "still");
    desktop.answers(Answer::Yes(desktop.node("still"), "one"));
    let still = open(Choice::Virtual);
    assert!(is_followed(&other, &still, Size::new(64, 48), RED));
    desktop.answers(Answer::Yes(desktop.node("screen"), "two"));
    let capture = open(Choice::Last);
    assert!(is_followed(&source, &capture, Size::new(64, 48), RED));
    desktop.hears("select 4 token - persist 2 cursor 2");
    desktop.hears("start");
    desktop.hears("select 3 token - persist 2 cursor 2");
    desktop.hears("start");

    let hanging = Hanging::begin();
    source.show(64, 48, GREEN);
    let since = Instant::now();
    let limit = (ASK + Duration::from_secs(u64::from(ANSWER) + 2)).as_millis() as u64;
    assert!(within(limit, || capture.is_closed()), "it goes on");
    assert!(since.elapsed() > Duration::from_secs(u64::from(ANSWER)));
    let failure = capture.failure();
    assert!(
        matches!(failure, Some(VideoError::Interrupted(_))),
        "{failure:?}"
    );
    // Whoever starts now does not get it, also while it is still being taken down,
    let capture = open_again(Choice::Last);
    desktop.hears("select 3 token two persist 2 cursor 2");
    desktop.hears("start");
    desktop.hears("session closed");
    assert!(is_followed(&source, &capture, Size::new(64, 48), GREEN));
    // nor later, when it was left behind.
    drop(capture);
    let_go(Choice::Last);
    desktop.hears("session closed");
    let capture = open_again(Choice::Last);
    desktop.hears("select 3 token two persist 2 cursor 2");
    desktop.hears("start");
    assert!(is_followed(&source, &capture, Size::new(64, 48), RED));
    // The other one had no picture in all that time.
    assert!(!still.is_closed());
    assert!(is_followed(&other, &still, Size::new(64, 48), GREEN));
    drop(hanging);
}

/// On a screen on which nothing moves, the portal for wlroots may send one picture only, and that one
/// marked as damaged.
#[test]
#[ignore = "needs PipeWire"]
fn a_damaged_picture_is_shown_until_a_good_one_comes() {
    let desktop = Desktop::with_pipewire();
    let source = Producer::new(&desktop, "screen");
    desktop.answers(Answer::Yes(desktop.node("screen"), "one"));
    let marking = Marking::begin();
    let capture = open(Choice::Last);
    // While these come, nothing has settled, and there is nothing in them.
    assert!(!within(2000, || {
        source.show(64, 48, [0; 4]);
        std::thread::sleep(Duration::from_millis(20));
        capture.latest().is_some()
    }));
    assert!(!capture.is_asking());
    source.show(64, 48, RED);
    assert!(within(3000, || capture.latest().is_some()));
    assert_eq!(seen(&capture), Some((Size::new(64, 48), [0, 0, 255])));

    drop(marking);
    assert!(is_followed(&source, &capture, Size::new(64, 48), GREEN));
    // From here on something better is there.
    let _marking = Marking::begin();
    source.show(64, 48, RED);
    assert!(!within(1000, || seen(&capture).unwrap().1 != [0, 255, 0]));
}

/// The same portal takes the news about the damaged picture for the next one, in which there is nothing.
#[test]
#[ignore = "needs PipeWire"]
fn an_empty_picture_is_not_better_than_a_damaged_one() {
    let desktop = Desktop::with_pipewire();
    let source = Producer::new(&desktop, "screen");
    desktop.answers(Answer::Yes(desktop.node("screen"), "one"));
    let marking = Marking::begin();
    let before = MARKED.load(Ordering::Acquire);
    let capture = open(Choice::Last);
    assert!(within(8000, || {
        source.show(64, 48, RED);
        std::thread::sleep(Duration::from_millis(20));
        MARKED.load(Ordering::Acquire) > before
    }));
    // Those that are still on their way are marked as well.
    std::thread::sleep(Duration::from_millis(200));
    drop(marking);
    source.show(64, 48, [0; 4]);
    assert!(within(3000, || capture.latest().is_some()));
    // Not even for a moment before.
    let red = Some((Size::new(64, 48), [0, 0, 255]));
    assert!(!within(700, || seen(&capture) != red));
}

/// The screen may really be black, and then nothing better comes.
#[test]
#[ignore = "needs PipeWire"]
fn an_empty_picture_is_shown_when_the_damaged_one_stays_empty() {
    let desktop = Desktop::with_pipewire();
    let source = Producer::new(&desktop, "screen");
    desktop.answers(Answer::Yes(desktop.node("screen"), "one"));
    let marking = Marking::begin();
    let before = MARKED.load(Ordering::Acquire);
    let capture = open(Choice::Last);
    let black = |capture| seen(capture) == Some((Size::new(64, 48), [0; 3]));
    assert!(within(8000, || {
        source.show(64, 48, [0; 4]);
        std::thread::sleep(Duration::from_millis(20));
        MARKED.load(Ordering::Acquire) > before
    }));
    std::thread::sleep(Duration::from_millis(200));
    drop(marking);
    source.show(64, 48, [0; 4]);
    assert!(within(3000, || black(&capture)));
}

/// Like every picture of a turned monitor, the damaged one is as it is on the monitor, but it does not say
/// so. The portal says which monitor it is, and the compositor how that is turned.
#[test]
#[ignore = "needs PipeWire"]
fn a_damaged_picture_is_turned_as_the_compositor_says() {
    struct Compositor(PathBuf);
    impl Drop for Compositor {
        fn drop(&mut self) {
            *SOCKET.lock() = None;
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let desktop = Desktop::with_pipewire();
    let source = Producer::new(&desktop, "screen");
    let node = desktop.node("screen");
    let compositor = Compositor(compositor(&[(0, 0, 2), (1280, 0, 3)], true));
    *SOCKET.lock() = Some(compositor.0.clone());
    // The last one is not known to the compositor.
    let wide = Size::new(64, 48);
    for (place, size) in [
        ((1280, 0), Size::new(48, 64)),
        ((0, 0), wide),
        ((5, 5), wide),
    ] {
        desktop.answers(Answer::Yes(node, "one"));
        desktop.manners.lock().place = Some(place);
        let _marking = Marking::begin();
        let capture = open(Choice::New);
        assert!(within(8000, || {
            source.show(64, 48, RED);
            std::thread::sleep(Duration::from_millis(400));
            capture.latest().is_some()
        }));
        assert_eq!(seen(&capture), Some((size, [0, 0, 255])), "at {place:?}");
        drop(capture);
        crate::portal::ask_again();
    }
}

#[test]
#[ignore = "needs PipeWire"]
fn a_source_that_goes_away_is_closed() {
    let desktop = Desktop::with_pipewire();
    let source = Producer::new(&desktop, "window");
    // Nothing else may be shown in its place.
    let other = Producer::new(&desktop, "camera");
    desktop.answers(Answer::Yes(desktop.node("window"), "one"));
    desktop.node("camera");
    let capture = open(Choice::Last);
    assert!(is_followed(&source, &capture, Size::new(64, 48), RED));
    drop(source);
    other.show(64, 48, GREEN);
    assert!(end(&capture).is_none());
    assert_eq!(seen(&capture).unwrap().1, [0, 0, 255]);
    desktop.hears("select 3 token - persist 2 cursor 2");
    desktop.hears("start");
    desktop.hears("session closed");
}

/// The source of 1.0.5 does not even notice. Nobody has stopped anything, so what was shared is taken
/// up again, and nobody is asked.
#[test]
#[ignore = "needs PipeWire"]
fn the_end_of_pipewire_ends_the_picture_and_not_the_permission() {
    let mut desktop = Desktop::with_pipewire();
    let source = Producer::new(&desktop, "screen");
    desktop.answers(Answer::Yes(desktop.node("screen"), "one"));
    let capture = open(Choice::Last);
    assert!(is_followed(&source, &capture, Size::new(64, 48), RED));
    desktop.hears("select 3 token - persist 2 cursor 2");
    desktop.hears("start");
    desktop.end_pipewire();
    drop(source);
    let interrupted = |capture| matches!(end(capture), Some(VideoError::Interrupted(_)));
    assert!(interrupted(&capture));
    desktop.hears("session closed");
    // Too early: the desktop shares, but there is nothing to connect to yet.
    desktop.manners.lock().pipewire = None;
    let early = open_again(Choice::Last);
    desktop.hears("select 3 token one persist 2 cursor 2");
    desktop.hears("start");
    assert!(interrupted(&early));
    desktop.hears_the_end();

    desktop.start_pipewire();
    let source = Producer::new(&desktop, "screen");
    desktop.answers(Answer::Yes(desktop.node("screen"), "two"));
    let capture = open_again(Choice::Last);
    assert!(capture.latest().is_none(), "the old picture");
    desktop.hears("select 3 token one persist 2 cursor 2");
    desktop.hears("start");
    assert!(is_followed(&source, &capture, Size::new(64, 48), GREEN));

    // A desktop closes the session because its own connection has ended, perhaps a little earlier.
    desktop.end_session();
    desktop.end_pipewire();
    assert!(interrupted(&capture));
    drop(source);

    // While nobody wants its pictures, a session of the past is not kept for the next one either.
    desktop.start_pipewire();
    let source = Producer::new(&desktop, "screen");
    desktop.answers(Answer::Yes(desktop.node("screen"), "three"));
    let capture = open(Choice::Last);
    assert!(is_followed(&source, &capture, Size::new(64, 48), RED));
    drop(capture);
    desktop.end_pipewire();
    drop(source);
    assert!(within(1000, || CASTS.lock().is_empty()));
    assert!(!stopped(Choice::Last).load(Ordering::Acquire));
}

/// The desktop's button still works while the receiver is away.
#[test]
#[ignore = "needs PipeWire"]
fn what_the_user_stopped_meanwhile_is_not_shared_again_by_itself() {
    let desktop = Desktop::with_pipewire();
    let source = Producer::new(&desktop, "screen");
    desktop.answers(Answer::Yes(desktop.node("screen"), "one"));
    let capture = open(Choice::New);
    assert!(is_followed(&source, &capture, Size::new(64, 48), RED));
    desktop.hears("select 3 token - persist 2 cursor 2");
    desktop.hears("start");
    drop(capture);
    desktop.end_session();
    desktop.hears("session closed");
    assert!(has_last());
    let capture = open_again(Choice::Last);
    assert!(end(&capture).is_none());
    desktop.hears_nothing(200);
    // Until the user starts it.
    let capture = open(Choice::Last);
    desktop.hears("select 3 token one persist 2 cursor 2");
    desktop.hears("start");
    assert!(is_followed(&source, &capture, Size::new(64, 48), GREEN));
}

#[test]
#[ignore = "needs PipeWire"]
fn a_session_stays_for_a_moment() {
    let desktop = Desktop::with_pipewire();
    let source = Producer::new(&desktop, "screen");
    desktop.answers(Answer::Yes(desktop.node("screen"), "one"));
    let capture = open(Choice::New);
    assert!(is_followed(&source, &capture, Size::new(64, 48), RED));
    desktop.hears("select 3 token - persist 2 cursor 2");
    desktop.hears("start");

    // Who starts over sees the last picture at once, and nobody is asked.
    drop(capture);
    std::thread::sleep(Duration::from_millis(1500));
    let capture = open(Choice::New);
    assert!(capture.latest().is_some() && !capture.is_asking());
    // It is what was chosen last.
    let last = open(Choice::Last);
    desktop.hears_nothing(200);
    assert!(last.latest().is_some());
    drop(last);
    // While it is in use, nothing ends it.
    crate::portal::ask_again();
    desktop.hears_nothing(500);
    assert!(!capture.is_closed());
    drop(capture);
    crate::portal::ask_again();
    desktop.hears("session closed");

    let capture = open(Choice::New);
    desktop.hears("select 3 token - persist 2 cursor 2");
    desktop.hears("start");
    assert!(is_followed(&source, &capture, Size::new(64, 48), GREEN));
    let dropped = Instant::now();
    drop(capture);
    let heard = desktop.heard.recv_timeout(KEEP + Duration::from_secs(3));
    assert_eq!(heard.as_deref(), Ok("session closed"));
    assert!(dropped.elapsed() > KEEP - Duration::from_millis(100));
}

#[test]
#[ignore = "needs PipeWire"]
fn a_pipeline_sends_what_is_shared_and_makes_thumbnails() {
    let desktop = Desktop::with_pipewire();
    let source = Producer::new(&desktop, "screen");
    desktop.answers(Answer::Yes(desktop.node("screen"), "one"));
    let engine = VideoEngine::new();
    let target = CaptureTarget::Portal(Choice::Last);
    // This opens no dialog.
    assert!(engine.thumbnail(target).unwrap().is_none());
    desktop.hears_nothing(200);

    let (pipeline, log) = begin(&engine, Choice::Last);
    assert!(within(8000, || {
        source.show(64, 48, RED);
        std::thread::sleep(Duration::from_millis(20));
        pipeline.stats().frames > 0
    }));
    // No picture comes any more, and the stream goes on.
    let sent = pipeline.stats().frames;
    assert!(within(5000, || pipeline.stats().frames > sent + 30));
    assert!(engine.thumbnail(target).unwrap().is_some());
    assert_eq!(closed(&log), 0);
    desktop.end_session();
    assert!(within(5000, || closed(&log) == 1));
    assert!(pipeline.capture_failure().is_none());
    pipeline.stop();
}

/// The session of the first capture, while the desktop asks about something else.
struct Asked {
    capture: Arc<Capture>,
    share: Share,
    session: (String, String),
}

impl Asked {
    fn after(desktop: &Desktop, source: &Producer, first: Choice, second: Choice) -> Self {
        desktop.answers(Answer::Yes(desktop.node("screen"), "one"));
        let shown = open(first);
        assert!(is_followed(source, &shown, Size::new(64, 48), RED));
        desktop.hears("select 3 token - persist 2 cursor 2");
        desktop.hears("start");
        let session = LAST.lock().clone().unwrap();
        let share = shown.share().unwrap();
        desktop.answers(Answer::None);
        if second == Choice::New {
            crate::portal::ask_again();
        }
        let capture = open(second);
        assert!(desktop.heard.recv_timeout(Duration::from_secs(5)).is_ok());
        desktop.hears("start");
        drop(shown);
        Self {
            capture,
            share,
            session,
        }
    }
}

fn go_back(share: &Share) -> Option<Arc<Capture>> {
    let device = Device::open(adapter_of(None, &[]).unwrap()).unwrap();
    match Capture::start(Arc::new(device), CaptureTarget::Shared(share.id())) {
        Ok(capture) => Some(capture),
        Err(VideoError::SourceGone) => None,
        Err(err) => panic!("{err}"),
    }
}

/// Neither with the permission that is kept, nor because of a click from before.
#[test]
#[ignore = "needs PipeWire"]
fn what_was_stopped_while_the_desktop_asks_is_never_shared_again() {
    let desktop = Desktop::with_pipewire();
    let source = Producer::new(&desktop, "screen");
    for second in [Choice::Virtual, Choice::New] {
        for clicked in [true, false] {
            if clicked {
                // For nothing: the user clicks something else before anything starts.
                crate::portal::may_ask(Choice::Last);
            }
            let asked = Asked::after(&desktop, &source, Choice::New, second);
            if clicked {
                // This time the click is newer than what it would share.
                crate::portal::may_ask(Choice::Last);
            }
            desktop.end(asked.session.clone());
            desktop.hears("session closed");
            assert!(within(1000, || asked.share.is_over()));
            assert!(asked.capture.is_asking(), "the dialog stays");
            drop(asked.capture);
            desktop.hears("request closed");
            desktop.hears("session closed");
            assert!(go_back(&asked.share).is_none(), "{second:?} {clicked}");
            // Nor does a receiver that was away get it back.
            assert!(end(&open_again(Choice::Last)).is_none());
            desktop.hears_nothing(200);
        }
    }
    // The next click is another matter.
    desktop.answers(Answer::None);
    let _capture = open(Choice::Last);
    desktop.hears("select 3 token one persist 2 cursor 2");
}

/// Going back is no start, so it leaves a wish to the start that it was made for.
#[test]
#[ignore = "needs PipeWire"]
fn going_back_takes_what_is_still_shared_and_no_wish() {
    let desktop = Desktop::with_pipewire();
    let source = Producer::new(&desktop, "screen");
    let asked = Asked::after(&desktop, &source, Choice::New, Choice::Virtual);
    crate::portal::may_ask(Choice::New);
    drop(asked.capture);
    desktop.hears("request closed");
    desktop.hears("session closed");
    let shown = go_back(&asked.share).expect("it is shared all the time");
    assert!(is_followed(&source, &shown, Size::new(64, 48), GREEN));
    desktop.hears_nothing(200);
    assert!(take_wish(Choice::New).is_some());
}

/// The middle of what a pipeline sends in the end, by its brightness: 63 is red and 16 black.
fn brightness(log: &Log) -> u8 {
    let log = log.lock();
    let units = log.iter().filter_map(|event| match event {
        VideoEvent::Frame(unit) => Some(unit.clone()),
        _ => None,
    });
    let units: Vec<_> = units.collect();
    let (width, height) = (units[0].width as usize, units[0].height as usize);
    crate::tests::linux::decode(&units).last().unwrap()[width * (height + 1) / 2]
}

fn is_near(a: u8, b: u8) -> bool {
    a.abs_diff(b) < 6
}

/// How often the desktop has shared something for a pipeline.
fn shared(log: &Log) -> usize {
    let log = log.lock();
    let shared = log
        .iter()
        .filter(|e| matches!(e, VideoEvent::SourceShared(..)));
    shared.count()
}

/// Until then the receiver sees black. The source may be still, so nothing else would bring the picture.
#[test]
#[ignore = "needs PipeWire"]
fn a_first_picture_that_comes_late_takes_the_place_of_black() {
    let desktop = Desktop::with_pipewire();
    for (pacing, late) in [(Pacing::Live, 2500), (Pacing::Constant, 6000)] {
        let name = format!("late-{late}");
        let source = Producer::new(&desktop, &name);
        // Nobody gets this one, see below.
        source.show(64, 48, GREEN);
        desktop.answers(Answer::Yes(desktop.node(&name), "one"));
        let engine = VideoEngine::new();
        let log = Log::default();
        let sink = Arc::clone(&log);
        crate::portal::may_ask(Choice::Last);
        let spec = PipelineSpec {
            pacing,
            ..spec(Choice::Last)
        };
        let pipeline = engine.start(spec, move |event| sink.lock().push(event));
        let pipeline = pipeline.unwrap();
        assert!(within(5000, || shared(&log) == 1));
        std::thread::sleep(Duration::from_millis(late));
        let before = brightness(&log);
        assert!(is_near(before, 16), "{pacing:?}: {before}");
        source.show(64, 48, RED);
        assert!(within(3000, || is_near(brightness(&log), 63)));
        pipeline.stop();
        let_go(Choice::Last);
    }
}

/// GNOME's extra screen came without any picture once. What was sent before must not go on by its name.
#[test]
#[ignore = "needs PipeWire"]
fn the_picture_before_does_not_stay_once_something_else_was_chosen() {
    let desktop = Desktop::with_pipewire();
    let source = Producer::new(&desktop, "screen");
    let silent = Producer::new(&desktop, "silent");
    // Nobody listens yet, so nobody gets this one. Without any, the sink of newer PipeWire versions (1.6)
    // does not answer those that come later, and cannot be stopped.
    silent.show(64, 48, RED);
    for (pacing, paused) in [
        (Pacing::Live, false),
        (Pacing::Constant, false),
        (Pacing::Live, true),
    ] {
        desktop.answers(Answer::Yes(desktop.node("screen"), "one"));
        let engine = VideoEngine::new();
        let log = Log::default();
        let sink = Arc::clone(&log);
        crate::portal::may_ask(Choice::Last);
        let spec = PipelineSpec {
            pacing,
            ..spec(Choice::Last)
        };
        let pipeline = engine.start(spec, move |event| sink.lock().push(event));
        let pipeline = pipeline.unwrap();
        assert!(within(8000, || {
            source.show(64, 48, RED);
            std::thread::sleep(Duration::from_millis(20));
            pipeline.stats().frames > 5 && is_near(brightness(&log), 63)
        }));
        pipeline.set_paused(paused);
        desktop.answers(Answer::None);
        crate::portal::may_ask(Choice::Virtual);
        pipeline.set_source(Some(CaptureTarget::Portal(Choice::Virtual).into()));
        assert!(within(3000, || pipeline.is_asking()));
        std::thread::sleep(Duration::from_millis(700));
        let during = brightness(&log);
        assert!(is_near(during, 63), "it stays during the dialog: {during}");
        // The user says yes, but no picture comes.
        desktop.yes(desktop.node("silent"));
        assert!(within(5000, || shared(&log) == 2));
        std::thread::sleep(Duration::from_millis(800));
        let after = brightness(&log);
        assert!(is_near(after, 16), "{pacing:?} {paused}: {after}");
        pipeline.stop();
        // The next round is asked again.
        let_go(Choice::Virtual);
    }
}
