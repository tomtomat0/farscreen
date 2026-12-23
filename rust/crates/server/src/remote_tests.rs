//! Ported from test/server/remote.test.ts (the service cases) and test/remote/server.test.ts,
//! with the same names. Logic cases use the fakes and paused time; the wire cases a real server
//! on 127.0.0.1 and real time. The `Pairing` cases are in `pairing_tests.rs`.

use super::projection::{project, scrub_paths};
use super::{RemoteDeps, RemoteService};
use crate::tests::{LOOPBACK, Rig, raw, until};
use bytes::Bytes;
use farscreen_core::testing::{
    FakeEngine, FakeHttp, FakeHub, FakeNet, FakePage, FakeSources, FakeStore, capture_sources,
    fake_deps, media_item, receiver, remote_hello, settle,
};
use farscreen_core::{BaseDeps, HttpService, Lease, Task, empty_state, spawn_scoped};
use farscreen_model::{
    CaptureSource, CaptureSourceKind, Command, CommandOrigin, CommandResult, CommandType,
    ErrorCode, FarscreenError, Notice, NoticeLevel, Platform, ReceiverFamily, RemoteToServer,
    ServerToRemote, SourceSpec,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::cell::{Cell, RefCell};
use std::future::{pending, ready};
use std::rc::Rc;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

const JPEG: &[u8] = &[0xff, 0xd8, 0xff, 0xd9];

fn key_of(remote: &RemoteService) -> String {
    let url = remote.pairing_info().url;
    url.split_once("#k=").unwrap().1.to_owned()
}

// ---- logic, with fakes and paused time -------------------------------------------------------

struct Fakes {
    base: BaseDeps,
    store: Rc<FakeStore>,
    hub: Rc<FakeHub>,
    http: Rc<FakeHttp>,
    engine: Rc<FakeEngine>,
    remote: Rc<RemoteService>,
}

type FakePhone = Rc<FakePage<RemoteToServer, ServerToRemote>>;

impl Fakes {
    fn new() -> Self {
        let (base, store, _clock) = fake_deps();
        let (hub, http, engine) = (FakeHub::new(), FakeHttp::new(), FakeEngine::new());
        let sources = FakeSources::new(Vec::new());
        let thumb = Bytes::from_static(JPEG);
        let thumbnails = &sources.thumbnails;
        thumbnails.borrow_mut().insert("window:12:0".into(), thumb);
        let remote = RemoteService::new(RemoteDeps {
            base: base.clone(),
            net: FakeNet::new(),
            http: http.clone(),
            hub: hub.clone(),
            engine: engine.clone(),
            sources: sources.clone(),
        });
        Self {
            base,
            store,
            hub,
            http,
            engine,
            remote,
        }
    }

    /// A phone with the QR key, welcomed.
    async fn paired(&self) -> FakePhone {
        let phone = self
            .hub
            .remote(remote_hello(Some(&key_of(&self.remote)), None));
        settle().await;
        assert!(matches!(
            phone.sent.borrow().first(),
            Some(ServerToRemote::Welcome { .. })
        ));
        phone
    }
}

/// Connects a phone with `key` or `code` and returns why it was turned away.
async fn denied(hub: &FakeHub, key: Option<&str>, code: Option<&str>) -> String {
    let phone = hub.remote(remote_hello(key, code));
    settle().await;
    match phone.sent.borrow().first() {
        Some(ServerToRemote::Denied { reason }) => reason.clone(),
        other => panic!("not denied: {other:?}"),
    }
}

fn results(phone: &FakePhone) -> Vec<(u64, CommandResult)> {
    let sent = phone.sent.borrow();
    let results = sent.iter().filter_map(|m| match m {
        ServerToRemote::Result { id, result } => Some((*id, result.clone())),
        _ => None,
    });
    results.collect()
}

fn previews(phone: &FakePhone) -> Vec<(String, u64)> {
    let sent = phone.sent.borrow();
    let previews = sent.iter().filter_map(|m| match m {
        ServerToRemote::Preview { source_id, version } => Some((source_id.clone(), *version)),
        _ => None,
    });
    previews.collect()
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn the_remote_service_ignores_the_pongs_the_hub_passes_on() {
    let rig = Fakes::new();
    let phone = rig.paired().await;
    settle().await;
    let before = phone.sent.borrow().len();
    for _ in 0..100 {
        phone.say(RemoteToServer::Pong);
    }
    phone.say(RemoteToServer::Hello(remote_hello(Some("other"), None)));
    settle().await;
    assert_eq!(phone.sent.borrow().len(), before, "nothing answers a pong");
    assert_eq!(*phone.closed.borrow(), None);
    assert_eq!(rig.remote.connected(), 1);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_renewed_preview_reaches_the_phone() {
    let rig = Fakes::new();
    let (a, b) = (rig.paired().await, rig.paired().await);
    let ids = |ids: &[&str]| ids.iter().map(|&id| id.to_owned()).collect::<Vec<_>>();
    a.say(RemoteToServer::Previews {
        source_ids: ids(&["screen:0:0"]),
    });
    b.say(RemoteToServer::Previews {
        source_ids: ids(&["screen:1:0", "screen:0:0"]),
    });
    settle().await;
    let wanted = ids(&["screen:0:0", "screen:1:0"]);
    assert_eq!(*rig.engine.preview_sources.borrow(), wanted);
    rig.engine
        .set_preview("screen:1:0", Bytes::from_static(JPEG));
    settle().await;
    assert_eq!(previews(&a), []);
    assert_eq!(previews(&b), [("screen:1:0".to_owned(), 1)]);
    rig.engine
        .set_preview("screen:1:0", Bytes::from_static(JPEG));
    settle().await;
    assert_eq!(previews(&b)[1], ("screen:1:0".to_owned(), 2));
    // The picture itself loads with the phone's key.
    let welcome = a.sent.borrow()[0].clone();
    let ServerToRemote::Welcome { key, .. } = welcome else {
        unreachable!()
    };
    let path = format!("/api/preview/screen:1:0?k={key}&v=2");
    let reply = rig.http.get(&path).await.unwrap();
    assert_eq!(reply.status, 200);
    b.leave();
    settle().await;
    assert_eq!(*rig.engine.preview_sources.borrow(), ids(&["screen:0:0"]));
    rig.remote.reset_pairing();
    assert_eq!(*rig.engine.preview_sources.borrow(), Vec::<String>::new());
    assert!(a.closed.borrow().as_deref().unwrap().contains("reset"));
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn phones_never_see_a_path_a_host_or_meta_also_not_in_the_answer_to_a_command() {
    let rig = Fakes::new();
    rig.base.state.provide("test", |state| {
        let mut tv = receiver("cast:1", ReceiverFamily::Cast);
        tv.host = "192.168.1.77".into();
        tv.port = 8009;
        tv.meta.insert("secret".into(), "METASECRET".into());
        state.receivers = vec![tv];
        let mut item = media_item("trip");
        item.path = "C:\\Users\\jo\\Videos\\trip.mp4".into();
        item.error = Some("Cannot open C:\\Users\\jo\\Videos\\trip.mp4".into());
        state.queue.items = vec![item];
    });
    rig.base.bus.register(&[CommandType::MediaPause], |_, _| {
        let text = "Cannot read C:\\secret\\x.mp4";
        Box::pin(ready(Err(FarscreenError::new(ErrorCode::Internal, text))))
    });
    let phone = rig.paired().await;
    phone.say(RemoteToServer::Command {
        id: 3,
        command: Command::MediaPause,
    });
    rig.base.state.invalidate();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let error = results(&phone)[0].1.error.clone();
    assert_eq!(error.as_deref(), Some("Cannot read x.mp4"));
    let all = serde_json::to_string(&*phone.sent.borrow()).unwrap();
    assert!(all.contains("trip.mp4"), "{all}");
    for secret in [
        "METASECRET",
        "192.168.1.77",
        "8009",
        "Users",
        "secret\\\\x",
        "#k=",
    ] {
        assert!(!all.contains(secret), "{secret} in {all}");
    }
    assert!(!all.contains(&key_of(&rig.remote)));
    assert!(!all.contains(&rig.remote.local_key()));
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn lock_outs_of_code_entry_are_told_to_the_phone_and_end_in_time() {
    let rig = Fakes::new();
    rig.remote.set_code_entry_open(true);
    let wrong = async |rig: &Fakes| {
        let code = rig.remote.pairing_info().code;
        let wrong = if code == "000000" { "000001" } else { "000000" };
        denied(&rig.hub, None, Some(wrong)).await
    };
    for _ in 0..4 {
        assert!(wrong(&rig).await.contains("not right"));
    }
    let locked = wrong(&rig).await;
    assert_eq!(locked, "Too many wrong codes. Try again in a minute.");
    let code = rig.remote.pairing_info().code;
    let refused = denied(&rig.hub, None, Some(&code)).await;
    assert!(refused.starts_with("Too many wrong codes"));
    tokio::time::advance(Duration::from_secs(61)).await;
    rig.hub.remote(remote_hello(None, Some(&code)));
    settle().await;
    assert_eq!(rig.remote.connected(), 1);
    assert_ne!(rig.remote.pairing_info().code, code, "a code works once");
    // A key that is not ours, with no code, says so.
    let stranger = denied(&rig.hub, Some("nope"), None).await;
    assert!(stranger.contains("not paired"));
    assert!(!rig.store.values.borrow().contains_key("remote.pairingKey"));
    // The lock for everybody is told in minutes.
    let mut last = Ok(String::new());
    for i in 0..21 {
        let code = rig.remote.pairing_info().code;
        let wrong = if code == "000000" { "000001" } else { "000000" };
        let address = std::net::IpAddr::from([10, 9, 0, i]);
        last = rig
            .remote
            .authenticate(remote_hello(None, Some(wrong)), address);
    }
    assert_eq!(
        last.err().as_deref(),
        Some("Too many wrong codes. Try again in 5 minutes.")
    );
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_phone_may_have_24_commands_running_and_input_does_not_count() {
    let rig = Fakes::new();
    let hold =
        |_: Command, _: CommandOrigin| -> Task<farscreen_core::Result<()>> { Box::pin(pending()) };
    rig.base.bus.register(&[CommandType::MediaNext], hold);
    rig.base
        .bus
        .register(&[CommandType::InputPointerMove], hold);
    rig.store.change(|s| s.remote_input_enabled = true);
    let phone = rig.paired().await;
    for id in 0..30 {
        phone.say(RemoteToServer::Command {
            id,
            command: Command::MediaNext,
        });
    }
    for id in 100..110 {
        let command = Command::InputPointerMove { dx: 1.0, dy: 1.0 };
        phone.say(RemoteToServer::Command { id, command });
    }
    settle().await;
    let busy = results(&phone);
    let ids: Vec<u64> = busy.iter().map(|(id, _)| *id).collect();
    assert_eq!(ids, [24, 25, 26, 27, 28, 29]);
    assert_eq!(busy[0].1.error_code, Some(ErrorCode::Busy));
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn switching_the_remote_off_sends_every_phone_away_and_closing_too() {
    let rig = Fakes::new();
    let phone = rig.paired().await;
    // A message that arrives together with the change must not leave the phone half connected.
    let source_ids = vec!["screen:0:0".to_owned()];
    phone.say(RemoteToServer::Previews { source_ids });
    rig.store.change(|s| s.remote_enabled = false);
    settle().await;
    let reason = phone.closed.borrow().clone();
    assert_eq!(
        reason.as_deref(),
        Some("The phone remote was switched off.")
    );
    assert_eq!(rig.remote.connected(), 0);
    let late = denied(&rig.hub, Some(&key_of(&rig.remote)), None).await;
    assert!(late.contains("switched off"));
    rig.store.change(|s| s.remote_enabled = true);
    let again = rig.paired().await;
    rig.remote.close().await;
    rig.remote.close().await;
    let reason = again.closed.borrow().clone();
    assert_eq!(reason.as_deref(), Some("Farscreen is closing."));
    // The picture routes went with it.
    let reply = rig.http.get("/api/thumb/window:12:0").await.unwrap();
    assert_eq!(reply.status, 404);
    assert_eq!(rig.base.state.snapshot().remotes, 0);
}

/// The protection of ARCHITECTURE 4.1: the key of this computer works only from loopback, and
/// is new at every start. `FakeHttp` asks from 192.168.1.50.
#[tokio::test(flavor = "local", start_paused = true)]
async fn the_key_of_this_computer_works_only_from_loopback_and_is_new_at_every_start() {
    let rig = Fakes::new();
    let local = rig.remote.local_key();
    let path = format!("/api/thumb/window:12:0?k={local}");
    assert_eq!(rig.http.get(&path).await.unwrap().status, 403);
    let phone = rig.paired().await;
    let welcome = phone.sent.borrow()[0].clone();
    let ServerToRemote::Welcome { key, .. } = welcome else {
        unreachable!()
    };
    let path = format!("/api/thumb/window:12:0?k={key}");
    assert_eq!(rig.http.get(&path).await.unwrap().status, 200);
    let other = Fakes::new();
    assert_ne!(other.remote.local_key(), local);
    assert_eq!(other.remote.local_key().len(), 32);
}

/// Phones name keys after the system of the computer. Windows sends what it always sent.
#[test]
fn a_phone_learns_the_system_where_it_is_not_windows() {
    let mut s = empty_state("1.0.0");
    s.platform = Platform::Windows;
    let sent = serde_json::to_value(project(&s, "x")).unwrap();
    assert_eq!(sent.get("platform"), None);
    s.platform = Platform::Linux;
    let sent = serde_json::to_value(project(&s, "x")).unwrap();
    assert_eq!(sent["platform"], "linux");
}

#[test]
fn projection_hides_paths_addresses_meta_and_secrets() {
    let mut s = empty_state("1.0.0");
    s.server.local_key = "LOCALSECRET".into();
    s.server.remote_url = "http://x/remote#k=KEYSECRET".into();
    s.server.remote_code = "123456".into();
    let mut tv = receiver("cast:1", ReceiverFamily::Cast);
    tv.name = "TV".into();
    tv.host = "192.168.1.77".into();
    tv.port = 8009;
    tv.meta.insert("secret".into(), "METASECRET".into());
    s.receivers = vec![tv];
    let mut item = media_item("m");
    item.path = "C:\\Users\\jo\\Videos\\trip.mp4".into();
    item.name = "trip.mp4".into();
    item.title = "trip".into();
    item.error = Some("Cannot open C:\\Users\\jo\\Videos\\trip.mp4".into());
    s.queue.items = vec![item];
    s.notices = vec![Notice {
        id: "n".into(),
        level: NoticeLevel::Error,
        text: "Could not read \"\\\\nas\\share\\a b\\x.mkv\" now".into(),
        receiver_id: None,
        at: 1,
    }];
    s.sources = vec![CaptureSource {
        kind: CaptureSourceKind::Window,
        source_id: "window:1:0".into(),
        name: "C:\\Users\\jo\\secret.txt - Notepad".into(),
        ..capture_sources()[0].clone()
    }];
    assert_eq!(project(&s, "x").sources[0].name, "secret.txt - Notepad");
    let text = serde_json::to_string(&project(&s, "Study PC")).unwrap();
    for secret in [
        "LOCALSECRET",
        "KEYSECRET",
        "123456",
        "METASECRET",
        "192.168.1.77",
        "Users",
        "share",
    ] {
        assert!(!text.contains(secret), "{secret} in {text}");
    }
    assert!(text.contains("trip.mp4") && text.contains("x.mkv"));
    assert_eq!(
        scrub_paths("open /home/jo/a/b.mp3 failed"),
        "open b.mp3 failed"
    );
    let url = "See https://example.com/a/b for 5/6 of it";
    assert_eq!(scrub_paths(url), url);
}

/// More cases of the two expressions of `scrubPaths`, worked out from their JavaScript.
#[test]
fn path_scrubbing_follows_the_typescript() {
    let cases = [
        ("C:\\x.txt", "C:\\x.txt"),
        ("D:/films/a.mkv", "a.mkv"),
        ("file C://x/y", "file C://x/y"),
        ("(C:\\a\\b.mp4)", "(b.mp4)"),
        ("'C:\\a\\b.mp4' and 'D:\\c\\d.mp4'", "'b.mp4' and 'd.mp4'"),
        ("C:\\a\\b.mp4 and D:\\c\\d.mp4", "d.mp4"),
        ("xC:\\a\\b", "xC:\\a\\b"),
        ("\\\\nas\\x", "x"),
        ("/tmp/x", "x"),
        ("at /var/log/syslog: denied", "at syslog: denied"),
        ("/etc/passwd", "/etc/passwd"),
        ("a/home/b/c", "a/home/b/c"),
        ("\"/Users/jo/Movies/ä ö.mov\"", "\"ä ö.mov\""),
        ("line C:\\a\\b\nnext C:\\c\\d", "line b\nnext d"),
        ("Ünïcödé C:\\ä\\ö.txt", "Ünïcödé ö.txt"),
        // JavaScript's `\s`, which is not Rust's `char::is_whitespace`: it has U+FEFF and lacks
        // U+0085. Outputs made with Node.
        ("a\u{feff}/tmp/x/y.txt", "a\u{feff}y.txt"),
        ("a\u{85}/home/jo/b.mp3", "a\u{85}/home/jo/b.mp3"),
        ("open\u{3000}/Users/jo/c.mov now", "open\u{3000}c.mov now"),
        ("x\u{2028}/var/log/d.log", "x\u{2028}d.log"),
    ];
    for (input, expected) in cases {
        assert_eq!(scrub_paths(input), expected, "{input}");
    }
}

// ---- over the wire, real sockets and real time ------------------------------------------------

/// A scripted phone: collects messages and answers pings.
struct Phone {
    out: mpsc::UnboundedSender<Message>,
    messages: Rc<RefCell<Vec<Value>>>,
    closed: Rc<Cell<bool>>,
    /// Dropping the phone cuts its connection.
    _task: Lease,
}

impl Phone {
    async fn open(port: u16) -> Self {
        let request = format!("ws://127.0.0.1:{port}/ws").into_client_request();
        let stream = TcpStream::connect((LOOPBACK, port)).await.unwrap();
        let (ws, _) = tokio_tungstenite::client_async(request.unwrap(), stream)
            .await
            .unwrap();
        let (out, mut outgoing) = mpsc::unbounded_channel::<Message>();
        let messages: Rc<RefCell<Vec<Value>>> = Rc::default();
        let closed: Rc<Cell<bool>> = Rc::default();
        let (seen, ended, answer) = (messages.clone(), closed.clone(), out.clone());
        let task = spawn_scoped("test phone", async move {
            let (mut sink, mut stream) = ws.split();
            loop {
                tokio::select! {
                    message = outgoing.recv() => match message {
                        Some(message) => {
                            if sink.send(message).await.is_err() {
                                break;
                            }
                        }
                        None => break,
                    },
                    frame = stream.next() => match frame {
                        Some(Ok(Message::Text(text))) => {
                            let value: Value = serde_json::from_str(text.as_str()).unwrap();
                            if value["t"] == "ping" {
                                let pong = json!({ "t": "pong" }).to_string();
                                let _ = answer.send(Message::text(pong));
                            } else {
                                seen.borrow_mut().push(value);
                            }
                        }
                        Some(Ok(_)) => {}
                        Some(Err(_)) | None => break,
                    },
                }
            }
            ended.set(true);
            Ok(())
        });
        Self {
            out,
            messages,
            closed,
            _task: task,
        }
    }

    /// Connects and says hello with a key, a code or neither.
    async fn hello(port: u16, key: Option<&str>, code: Option<&str>) -> Self {
        let phone = Self::open(port).await;
        let mut hello = json!({ "t": "hello", "role": "remote", "v": 1, "name": "Phone" });
        if let Some(key) = key {
            hello["key"] = json!(key);
        }
        if let Some(code) = code {
            hello["code"] = json!(code);
        }
        phone.send(hello);
        phone
    }

    fn send(&self, value: Value) {
        let _ = self.out.send(Message::text(value.to_string()));
    }

    /// Waits for the next message of type `t` and takes it.
    async fn next(&self, t: &str) -> Value {
        let mut found = None;
        until(|| {
            let mut messages = self.messages.borrow_mut();
            if let Some(i) = messages.iter().position(|m| m["t"] == t) {
                found = Some(messages.remove(i));
            }
            found.is_some()
        })
        .await;
        found.unwrap()
    }

    /// Whether a message of type `t` arrived that `check` likes; it stays.
    fn has(&self, t: &str, check: impl Fn(&Value) -> bool) -> bool {
        let messages = self.messages.borrow();
        messages.iter().any(|m| m["t"] == t && check(m))
    }
}

struct Wire {
    rig: Rig,
    engine: Rc<FakeEngine>,
    remote: Rc<RemoteService>,
}

impl Wire {
    async fn start(open: bool, change: impl FnOnce(&mut crate::ServerOptions)) -> Self {
        let rig = Rig::start(change).await;
        let engine = FakeEngine::new();
        let sources = FakeSources::new(Vec::new());
        let thumb = Bytes::from_static(b"thumb");
        sources
            .thumbnails
            .borrow_mut()
            .insert("window:12:0".into(), thumb);
        engine.set_preview("screen:0:0", Bytes::from_static(b"preview"));
        let http: Rc<dyn HttpService> = rig.server.clone();
        let remote = RemoteService::new(RemoteDeps {
            base: rig.base.clone(),
            net: FakeNet::new(),
            http,
            hub: rig.server.hub(),
            engine: engine.clone(),
            sources,
        });
        if open {
            let command = Command::RemoteSetCodeEntryOpen { open: true };
            let result = rig.base.bus.execute(command, CommandOrigin::Panel).await;
            assert!(result.ok);
        }
        Self {
            rig,
            engine,
            remote,
        }
    }

    fn port(&self) -> u16 {
        self.rig.port()
    }

    async fn phone(&self, key: Option<&str>, code: Option<&str>) -> Phone {
        Phone::hello(self.port(), key, code).await
    }

    async fn stop(self) {
        self.remote.close().await;
        self.remote.close().await;
        self.rig.server.stop().await;
    }
}

#[tokio::test(flavor = "local")]
async fn pairing_over_the_wire_state_commands_previews_revocation() {
    let wire = Wire::start(true, |_| {}).await;
    let (remote, bus) = (&wire.remote, &wire.rig.base.bus);
    let info = remote.pairing_info();
    let prefix = format!("http://127.0.0.1:{}/remote#k=", wire.port());
    let pairing_key = info.url.strip_prefix(&prefix).unwrap().to_owned();
    assert_eq!(pairing_key.len(), 24);
    assert!(
        pairing_key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    );

    let nobody = wire.phone(None, None).await;
    let reason = nobody.next("denied").await["reason"].clone();
    assert!(reason.as_str().unwrap().contains("six-digit"));
    let bad = wire.phone(Some("nope"), None).await;
    let reason = bad.next("denied").await["reason"].clone();
    assert!(reason.as_str().unwrap().contains("not paired"));

    let spaced = format!("{} {}", &info.code[..3], &info.code[3..]);
    let a = wire.phone(None, Some(&spaced)).await;
    let welcome_a = a.next("welcome").await;
    assert_eq!(welcome_a["state"]["hostName"], "Study PC");
    assert_ne!(welcome_a["key"], json!(pairing_key));
    let b = wire.phone(Some(&pairing_key), None).await;
    let welcome_b = b.next("welcome").await;
    assert_ne!(welcome_b["key"], welcome_a["key"]);
    assert_eq!(remote.connected(), 2);
    drop(b);
    until(|| remote.connected() == 1).await;
    let key_b = welcome_b["key"].as_str().unwrap().to_owned();
    let back = wire.phone(Some(&key_b), None).await;
    assert_eq!(back.next("welcome").await["key"], json!(key_b));

    let ran: Rc<RefCell<Vec<Command>>> = Rc::default();
    let seen = ran.clone();
    bus.register(
        &[CommandType::MediaSeek, CommandType::AppQuit],
        move |c, _| {
            seen.borrow_mut().push(c);
            Box::pin(ready(Ok(())))
        },
    );
    bus.register(&[CommandType::MediaPause], |_, _| {
        let text = "Cannot read C:\\secret\\x.mp4";
        Box::pin(ready(Err(FarscreenError::new(ErrorCode::Internal, text))))
    });
    let seek = json!({ "type": "media.seek", "positionSec": 4, "junk": true });
    a.send(json!({ "t": "command", "id": 1, "command": seek }));
    let result = a.next("result").await;
    assert_eq!(
        result,
        json!({ "t": "result", "id": 1, "result": { "ok": true } })
    );
    a.send(json!({ "t": "command", "id": 2, "command": { "type": "app.quit" } }));
    assert_eq!(a.next("result").await["result"]["ok"], false);
    a.send(json!({ "t": "command", "id": 3, "command": { "type": "media.pause" } }));
    assert_eq!(
        a.next("result").await["result"]["error"],
        "Cannot read x.mp4"
    );
    assert_eq!(*ran.borrow(), [Command::MediaSeek { position_sec: 4.0 }]);

    let selected = Rc::new(Cell::new(false));
    let media = selected.clone();
    wire.rig.base.state.provide("selectedSource", move |state| {
        let source = if media.get() {
            SourceSpec::Media
        } else {
            SourceSpec::Audio
        };
        state.selected_source = Some(source);
    });
    let kind = |m: &Value, kind: &str| m["state"]["selectedSource"]["kind"] == kind;
    until(|| a.has("state", |m| kind(m, "audio"))).await;
    selected.set(true);
    wire.rig.base.state.invalidate();
    until(|| back.has("state", |m| kind(m, "media"))).await;

    let engine = &wire.engine;
    a.send(json!({ "t": "previews", "sourceIds": ["screen:0:0"] }));
    back.send(json!({ "t": "previews", "sourceIds": ["screen:0:0", "screen:1:0"] }));
    until(|| engine.preview_sources.borrow().len() == 2).await;
    engine.set_preview("screen:0:0", Bytes::from_static(b"preview"));
    let preview = a.next("preview").await;
    let expected = json!({ "t": "preview", "sourceId": "screen:0:0", "version": 2 });
    assert_eq!(preview, expected);
    drop(back);
    until(|| engine.preview_sources.borrow().len() == 1).await;

    let reset = bus.execute(Command::RemoteResetPairing, CommandOrigin::Settings);
    assert!(reset.await.ok);
    let bye = a.next("bye").await;
    assert!(bye["reason"].as_str().unwrap().contains("reset"));
    assert_eq!(remote.connected(), 0);
    assert!(engine.preview_sources.borrow().is_empty());
    let key_a = welcome_a["key"].as_str().unwrap();
    wire.phone(Some(key_a), None).await.next("denied").await;
    wire.phone(Some(&pairing_key), None)
        .await
        .next("denied")
        .await;

    let c = wire.phone(None, Some(&remote.pairing_info().code)).await;
    c.next("welcome").await;
    wire.rig.store.change(|s| s.remote_enabled = false);
    c.next("bye").await;
    let off = wire.phone(None, Some(&remote.pairing_info().code)).await;
    let reason = off.next("denied").await["reason"].clone();
    assert!(reason.as_str().unwrap().contains("switched off"));
    wire.stop().await;
}

#[tokio::test(flavor = "local")]
async fn a_phone_turned_away_for_lack_of_room_uses_up_neither_keys_nor_the_code() {
    let wire = Wire::start(true, |options| {
        options.hub.max_per_address = 40;
        options.hub.max_clients = 40;
    })
    .await;
    let remote = &wire.remote;
    let pairing_key = key_of(remote);
    let own = wire.phone(Some(&pairing_key), None).await;
    let own_key = own.next("welcome").await["key"]
        .as_str()
        .unwrap()
        .to_owned();
    drop(own);
    until(|| remote.connected() == 0).await;
    let mut phones = Vec::new();
    for _ in 0..16 {
        let phone = wire.phone(Some(&pairing_key), None).await;
        phone.next("welcome").await;
        phones.push(phone);
    }
    assert_eq!(remote.connected(), 16);
    let store = &wire.rig.store;
    let issued = || {
        let value = store.value_of("remote.issuedKeys");
        value.as_array().map_or(0, Vec::len)
    };
    let before = issued();
    for _ in 0..5 {
        let phone = wire.phone(Some(&pairing_key), None).await;
        let reason = phone.next("denied").await["reason"].clone();
        assert!(reason.as_str().unwrap().contains("Too many"));
    }
    let code = remote.pairing_info().code;
    let phone = wire.phone(None, Some(&code)).await;
    let reason = phone.next("denied").await["reason"].clone();
    assert!(reason.as_str().unwrap().contains("Too many"));
    assert_eq!(issued(), before, "no keys were issued");
    assert_eq!(remote.pairing_info().code, code, "the code was not used up");
    assert!(remote.is_valid_key(&own_key));
    wire.stop().await;
}

#[tokio::test(flavor = "local")]
async fn over_the_wire_codes_need_the_pairing_card_the_qr_key_does_not() {
    let wire = Wire::start(false, |_| {}).await;
    let (remote, bus) = (&wire.remote, &wire.rig.base.bus);
    let code = remote.pairing_info().code;
    let phone = wire.phone(None, Some(&code)).await;
    let reason = phone.next("denied").await["reason"].clone();
    assert!(reason.as_str().unwrap().contains("Open \"Phone remote\""));
    let key = key_of(remote);
    wire.phone(Some(&key), None).await.next("welcome").await;
    // The panel and the settings window both show the card: open while either does.
    let show = |open| Command::RemoteSetCodeEntryOpen { open };
    assert!(bus.execute(show(true), CommandOrigin::Panel).await.ok);
    assert!(bus.execute(show(true), CommandOrigin::Settings).await.ok);
    assert!(bus.execute(show(false), CommandOrigin::Panel).await.ok);
    wire.phone(None, Some(&code)).await.next("welcome").await;
    let denied = bus.execute(show(true), CommandOrigin::Remote).await;
    assert!(!denied.ok, "phones cannot open code entry");
    wire.stop().await;
}

#[tokio::test(flavor = "local")]
async fn thumbnail_and_preview_routes_need_a_key() {
    let wire = Wire::start(true, |_| {}).await;
    let remote = &wire.remote;
    let key = key_of(remote);
    let local = remote.local_key();
    let port = wire.port();
    let get = async |path: String, headers: &[(&str, &str)]| {
        let answer = raw(port, "GET", &path, headers).await;
        (answer.status, String::from_utf8(answer.body).unwrap())
    };
    let thumb = || "/api/thumb/window:12:0".to_owned();
    assert_eq!(get(thumb(), &[]).await.0, 403);
    assert_eq!(get(thumb() + "?k=wrong", &[]).await.0, 403);
    let with_key = format!("/api/thumb/window:12:0?k={key}");
    assert_eq!(get(with_key.clone(), &[]).await, (200, "thumb".into()));
    let encoded = format!("/api/thumb/window%3A12%3A0?k={local}");
    assert_eq!(get(encoded, &[]).await, (200, "thumb".into()));
    let preview = format!("/api/preview/screen:0:0?k={key}&v=3");
    assert_eq!(get(preview, &[]).await, (200, "preview".into()));
    let head = raw(port, "HEAD", &with_key, &[]).await;
    assert_eq!(head.header("content-length"), Some("5"));
    assert_eq!(head.header("content-type"), Some("image/jpeg"));
    assert_eq!(head.header("cache-control"), Some("no-store"));
    let post = raw(port, "POST", &with_key, &[]).await;
    assert_eq!(
        (post.status, post.header("allow")),
        (405, Some("GET, HEAD"))
    );
    let missing = format!("/api/preview/screen:5:0?k={key}");
    assert_eq!(get(missing, &[]).await.0, 404);
    assert_eq!(get(format!("/api/thumb/%zz?k={key}"), &[]).await.0, 404);
    let evil = [("Host", "evil.example")];
    assert_eq!(get(with_key.clone(), &evil).await.0, 403);
    assert!(
        !remote.is_valid_key(&local),
        "the local key is not a remote key"
    );
    assert!(!remote.is_valid_key(""));
    wire.rig.store.change(|s| s.remote_enabled = false);
    assert_eq!(get(with_key, &[]).await.0, 403);
    let local_thumb = format!("/api/thumb/window:12:0?k={local}");
    assert_eq!(get(local_thumb, &[]).await.0, 200);
    wire.stop().await;
}

/// Ported from test/remote/server.test.ts. The page's controller stays TypeScript (ARCHITECTURE
/// 9), so a scripted phone does what it does: pair with the key of the QR code, keep the key it
/// gets, and pair again by code after a reset.
#[tokio::test(flavor = "local")]
async fn the_page_pairs_controls_sees_pictures_and_handles_revocation_with_the_real_server() {
    let wire = Wire::start(false, |_| {}).await;
    let (remote, bus) = (&wire.remote, &wire.rig.base.bus);
    // The pairing card is shown on the computer.
    remote.set_code_entry_open(true);
    let hash_key = key_of(remote);
    let ran: Rc<RefCell<Vec<Command>>> = Rc::default();
    let seen = ran.clone();
    let types = [CommandType::MediaSeek, CommandType::InputPointerMove];
    bus.register(&types, move |c, _| {
        seen.borrow_mut().push(c);
        Box::pin(ready(Ok(())))
    });

    let phone = wire.phone(Some(&hash_key), None).await;
    phone.send(json!({ "t": "previews", "sourceIds": ["screen:0:0"] }));
    let welcome = phone.next("welcome").await;
    assert_eq!(welcome["state"]["hostName"], "Study PC");
    let key = welcome["key"].as_str().unwrap().to_owned();
    assert!(remote.is_valid_key(&key) && key != hash_key);

    // Commands go through the bus; a forbidden one comes back as a plain sentence.
    let seek = json!({ "type": "media.seek", "positionSec": 12 });
    phone.send(json!({ "t": "command", "id": 1, "command": seek }));
    assert_eq!(phone.next("result").await["result"], json!({ "ok": true }));
    phone.send(json!({ "t": "command", "id": 2, "command": { "type": "app.quit" } }));
    let quit = phone.next("result").await["result"].clone();
    assert_eq!(quit["ok"], false);
    assert!(
        quit["error"]
            .as_str()
            .unwrap()
            .contains("not available from a remote")
    );

    // Input needs the setting; with it, motion arrives.
    wire.rig.store.change(|s| s.remote_input_enabled = true);
    let motion = json!({ "type": "input.pointerMove", "dx": 3, "dy": -2 });
    phone.send(json!({ "t": "command", "id": 3, "command": motion }));
    until(|| ran.borrow().len() == 2).await;
    let moved = Command::InputPointerMove { dx: 3.0, dy: -2.0 };
    let expected = [Command::MediaSeek { position_sec: 12.0 }, moved];
    assert_eq!(*ran.borrow(), expected);

    // Previews: the service hears what to capture and announces new pictures, which load with
    // the key.
    let wanted = || wire.engine.preview_sources.borrow().join(",") == "screen:0:0";
    until(wanted).await;
    wire.engine
        .set_preview("screen:0:0", Bytes::from_static(JPEG));
    let version = phone.next("preview").await["version"].clone();
    assert_eq!(version, 2);
    let port = wire.port();
    let preview = raw(
        port,
        "GET",
        &format!("/api/preview/screen:0:0?k={key}&v=2"),
        &[],
    )
    .await;
    assert_eq!(preview.status, 200);
    assert_eq!(preview.header("content-type"), Some("image/jpeg"));
    assert_eq!(preview.body, JPEG);
    let thumb = raw(
        port,
        "GET",
        &format!("/api/thumb/window:12:0?k={key}&v=1"),
        &[],
    )
    .await;
    assert_eq!(thumb.status, 200);
    let wrong = "/api/thumb/window:12:0?k=wrong-key-123&v=1";
    assert_eq!(raw(port, "GET", wrong, &[]).await.status, 403);

    // Pairing reset on the computer: bye, a retry with the old key, a refusal, the code screen.
    let reset = bus.execute(Command::RemoteResetPairing, CommandOrigin::Settings);
    assert!(reset.await.ok);
    phone.next("bye").await;
    until(|| phone.closed.get()).await;
    let retry = wire.phone(Some(&key), None).await;
    let reason = retry.next("denied").await["reason"].clone();
    assert!(reason.as_str().unwrap().contains("not paired any more"));

    // Pair again by code.
    let again = wire.phone(None, Some(&remote.pairing_info().code)).await;
    let renewed = again.next("welcome").await["key"].clone();
    assert_ne!(renewed, json!(key));
    assert_eq!(remote.connected(), 1);
    wire.stop().await;
}

trait ValueOf {
    fn value_of(&self, key: &str) -> Value;
}

impl ValueOf for FakeStore {
    fn value_of(&self, key: &str) -> Value {
        farscreen_core::Store::value(self, key).unwrap_or(Value::Null)
    }
}
