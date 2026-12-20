//! The cases of `test/server/browser-driver.test.ts`, against the fake hub, with the same names.

use farscreen_browser::{
    BrowserDeps, BrowserDriver, BrowserLimits, BrowserTimings, browser_media_support,
    browser_receiver_id, guess_kind, probes,
};
use farscreen_core::testing::{
    FakeHttp, FakeHub, FakeNet, FakePage, FakeRegistry, FakeStore, VISITOR, drain, fake_deps,
    lan_address, media_item, receiver_hello, settle,
};
use farscreen_core::{
    ConnectionEvent, ConvertContainer, EventSender, EventStream, HttpService, LiveFormat,
    LoadRequest, LoadSubtitle, MediaSupport, Opened, PublishOptions, ReceiverConnection,
    ReceiverDriver, ReceiverPage, ReceiverRegistry, RtcChannelEvent, RtcLink, WebHub, WebOut,
    events,
};
use farscreen_model::{
    BYE_DUPLICATE, BYE_SHUTDOWN, ErrorCode, MediaItem, MediaKind, PageRtcState, PlaybackState,
    PlaybackStatus, Receiver, ReceiverHello, ReceiverKind, ReceiverToServer, RemoteHello,
    RtcSignal, ServerToReceiver,
};
use serde_json::{Value, json};
use std::cell::{Cell, RefCell};
use std::net::{IpAddr, Ipv4Addr};
use std::rc::Rc;
use std::time::Duration;
use tokio::task::spawn_local;
use tokio::time::sleep;

const DEVICE: &str = "device-0123456789abcdef";

type Page = Rc<FakePage<ReceiverToServer, ServerToReceiver>>;
type Connection = Opened<dyn ReceiverConnection, ConnectionEvent>;

fn id() -> String {
    browser_receiver_id(DEVICE)
}

fn address(last: u8) -> IpAddr {
    IpAddr::V4(Ipv4Addr::new(192, 168, 1, last))
}

/// The fake hub, with pages that come from other addresses than the usual one.
struct TestHub {
    fake: Rc<FakeHub>,
    fake_pages: RefCell<EventStream<(ReceiverHello, ReceiverPage)>>,
    pages: EventSender<(ReceiverHello, ReceiverPage)>,
    stream: Cell<Option<EventStream<(ReceiverHello, ReceiverPage)>>>,
}

impl TestHub {
    fn new() -> Rc<Self> {
        let fake = FakeHub::new();
        let fake_pages = fake.receivers().expect("pages");
        let (pages, stream) = events();
        Rc::new(Self {
            fake,
            fake_pages: RefCell::new(fake_pages),
            pages,
            stream: Cell::new(Some(stream)),
        })
    }

    fn open(&self, from: IpAddr, hello: ReceiverHello) -> Page {
        let page = self.fake.receiver(hello);
        let (hello, mut client) = self.fake_pages.borrow_mut().try_recv().expect("page");
        client.remote = from;
        self.pages.send((hello, client));
        page
    }
}

impl WebHub for TestHub {
    fn receivers(&self) -> Option<EventStream<(ReceiverHello, ReceiverPage)>> {
        self.stream.take()
    }
    fn remotes(&self) -> Option<EventStream<(RemoteHello, farscreen_core::RemotePage)>> {
        None
    }
}

struct Rig {
    hub: Rc<TestHub>,
    registry: Rc<FakeRegistry>,
    http: Rc<FakeHttp>,
    net: Rc<FakeNet>,
    store: Rc<FakeStore>,
    driver: Rc<BrowserDriver>,
}

/// The abilities that `test/server/helpers.ts` gives its pages.
fn hello(device_id: &str) -> ReceiverHello {
    let mut hello = receiver_hello(device_id);
    hello.caps.playable = caps_playable();
    hello
}

fn caps_playable() -> Vec<String> {
    [
        "video/mp4",
        "video/mp4; codecs=\"avc1.640028\"",
        "audio/mp4; codecs=\"mp4a.40.2\"",
        "video/webm",
        "audio/mpeg",
    ]
    .map(String::from)
    .to_vec()
}

fn timings(grace_ms: u64) -> BrowserTimings {
    BrowserTimings {
        grace: Duration::from_millis(grace_ms),
        challenge: Duration::from_millis(100),
        resume: Duration::from_millis(100),
    }
}

fn rig_with(timings: BrowserTimings, limits: BrowserLimits) -> Rig {
    let (base, store, _clock) = fake_deps();
    let (hub, registry, http, net) = (
        TestHub::new(),
        FakeRegistry::new(),
        FakeHttp::new(),
        FakeNet::new(),
    );
    let list = registry.clone();
    let deps = BrowserDeps {
        base,
        net: net.clone(),
        http: http.clone(),
        hub: hub.clone(),
        registry: Rc::new(move || Some(list.clone() as Rc<dyn ReceiverRegistry>)),
    };
    let driver = BrowserDriver::with_options(deps, timings, limits);
    Rig {
        hub,
        registry,
        http,
        net,
        store,
        driver,
    }
}

fn rig() -> Rig {
    rig_with(timings(300), BrowserLimits::default())
}

impl Rig {
    fn open(&self) -> Page {
        self.hub.open(VISITOR, hello(DEVICE))
    }

    fn open_at(&self, from: IpAddr, device_id: &str) -> Page {
        self.hub.open(from, hello(device_id))
    }

    fn receiver(&self, id: &str) -> Receiver {
        self.registry.get(id).expect("receiver")
    }

    async fn connect(&self) -> Connection {
        let connecting = self.driver.connect(self.receiver(&id()), None);
        connecting.await.expect("connected")
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.driver.dispose();
        self.driver.dispose();
    }
}

fn messages(page: &Page) -> Vec<Value> {
    let sent = page.sent.borrow();
    sent.iter()
        .map(|m| serde_json::to_value(m).expect("json"))
        .collect()
}

fn kinds(page: &Page) -> Vec<String> {
    let all = messages(page);
    all.iter()
        .map(|m| m["t"].as_str().unwrap_or("").to_owned())
        .collect()
}

fn last(page: &Page, kind: &str) -> Option<Value> {
    messages(page).into_iter().rev().find(|m| m["t"] == kind)
}

fn session(page: &Page, kind: &str) -> String {
    let message = last(page, kind).expect(kind);
    message["sessionId"]
        .as_str()
        .expect("session id")
        .to_owned()
}

fn bye(page: &Page) -> Option<String> {
    page.closed.borrow().clone()
}

fn request() -> LoadRequest {
    LoadRequest {
        url: "http://127.0.0.1:1/x.mp4".into(),
        mime: "video/mp4".into(),
        kind: MediaKind::Video,
        live: false,
        title: "Trip".into(),
        duration_sec: Some(100.0),
        start_sec: None,
        size_bytes: None,
        seekable: true,
        subtitles: Vec::new(),
        active_subtitle: None,
        art_url: None,
        width: None,
        height: None,
    }
}

fn media_state(session_id: &str, state: PlaybackState, position_sec: f64) -> ReceiverToServer {
    ReceiverToServer::MediaState {
        session_id: session_id.into(),
        state,
        position_sec,
        duration_sec: None,
        error: None,
    }
}

fn playing_of_100(session_id: &str, position_sec: f64) -> ReceiverToServer {
    ReceiverToServer::MediaState {
        session_id: session_id.into(),
        state: PlaybackState::Playing,
        position_sec,
        duration_sec: Some(100.0),
        error: None,
    }
}

fn playbacks(events: &[ConnectionEvent]) -> Vec<PlaybackStatus> {
    let all = events.iter().filter_map(|e| match e {
        ConnectionEvent::Playback(status) => Some(status.clone()),
        _ => None,
    });
    all.collect()
}

fn closed(events: &[ConnectionEvent]) -> Option<bool> {
    events.iter().find_map(|e| match e {
        ConnectionEvent::Closed { by_receiver, .. } => Some(*by_receiver),
        _ => None,
    })
}

fn code<T>(result: farscreen_core::Result<T>) -> ErrorCode {
    match result {
        Ok(_) => panic!("succeeded"),
        Err(error) => error.code,
    }
}

const BOTH: farscreen_core::Want = farscreen_core::Want {
    video: true,
    audio: true,
};

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_page_becomes_a_receiver_can_be_renamed_and_goes_offline_after_the_grace_period() {
    let rig = rig();
    let page = rig.open();
    settle().await;
    let r = rig.receiver(&id());
    assert_eq!(r.name, "Kitchen");
    assert!(r.capabilities.live_video);
    // Pages that play video show <track> subtitles.
    assert_eq!(r.capabilities.subtitles, Some(r.capabilities.media_video));
    assert_eq!(last(&page, "welcome").expect("welcome")["receiverId"], id());
    assert_eq!(
        last(&page, "welcome").expect("welcome")["hostName"],
        "Study PC"
    );
    assert!(last(&page, "idle").is_some());
    assert_eq!(rig.driver.live_formats(&r, BOTH), vec![LiveFormat::WebRtc]);
    let bare = Receiver {
        meta: Default::default(),
        ..r.clone()
    };
    assert!(rig.driver.live_formats(&bare, BOTH).is_empty());
    page.say(ReceiverToServer::Rename { name: "Den".into() });
    settle().await;
    assert_eq!(rig.receiver(&id()).name, "Den");
    page.leave();
    settle().await;
    assert!(rig.receiver(&id()).online);
    sleep(Duration::from_millis(400)).await;
    assert!(!rig.receiver(&id()).online);
    assert_eq!(
        code(rig.driver.connect(r, None).await),
        ErrorCode::Unreachable
    );
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_live_page_cannot_be_displaced_a_dead_one_can() {
    let rig = rig();
    let page = rig.open();
    settle().await;
    let mut connection = rig.connect().await;

    let intruder = rig.open_at(address(66), DEVICE);
    let second = rig.open_at(address(67), DEVICE);
    settle().await;
    assert_eq!(bye(&second).as_deref(), Some(BYE_DUPLICATE));
    assert!(kinds(&page).contains(&"ping".to_owned()));
    page.say(ReceiverToServer::Pong);
    settle().await;
    assert!(!intruder.is_open());
    assert_eq!(bye(&intruder).as_deref(), Some(BYE_DUPLICATE));
    assert_eq!(last(&intruder, "welcome"), None);
    assert!(page.is_open());
    intruder.say(ReceiverToServer::Rename {
        name: "Stolen".into(),
    });
    settle().await;
    assert_eq!(rig.receiver(&id()).name, "Kitchen");

    // The page does not answer.
    let back = rig.open();
    settle().await;
    sleep(Duration::from_millis(150)).await;
    assert!(last(&back, "welcome").is_some());
    assert!(!page.is_open());
    assert_eq!(
        bye(&page).as_deref(),
        Some("This screen was opened again elsewhere.")
    );
    // The session survives.
    assert_eq!(closed(&drain(&mut connection.events)), None);

    // The old socket closing during the challenge lets the new page in at once.
    let third = rig.open();
    settle().await;
    back.leave();
    settle().await;
    assert!(last(&third, "welcome").is_some());
    assert_eq!(closed(&drain(&mut connection.events)), None);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn files_load_events_transport_control_errors_stop_volume() {
    let rig = rig();
    let page = rig.open();
    page.say(ReceiverToServer::Volume {
        level: 0.4,
        muted: true,
    });
    settle().await;
    let Opened {
        handle: c,
        mut events,
    } = rig.connect().await;
    let volume = ConnectionEvent::Volume {
        level: Some(0.4),
        muted: true,
    };
    assert_eq!(drain(&mut events), vec![volume]);
    assert_eq!(code(c.play().await), ErrorCode::Invalid);

    let publish = |data: &'static str, mime: &str, name: &str| {
        let options = PublishOptions {
            mime: mime.into(),
            name: Some(name.into()),
            ..PublishOptions::default()
        };
        rig.http.publish_bytes(data.into(), options)
    };
    let own = publish("x", "video/mp4", "a.mp4");
    let sub = publish("WEBVTT", "text/vtt", "a.vtt");
    let base = rig.http.base_url_for(None);
    let subtitle = LoadSubtitle {
        url: format!("{base}{}", sub.path),
        label: "English".into(),
        language: None,
    };
    let loading = spawn_local(c.load(LoadRequest {
        url: format!("{base}{}", own.path),
        start_sec: Some(5.0),
        subtitles: vec![subtitle],
        active_subtitle: Some(0),
        ..request()
    }));
    settle().await;
    let message = last(&page, "media.load").expect("load");
    // Own URLs are sent as paths.
    assert_eq!(message["url"], own.path.as_str());
    assert_eq!(
        message["subtitles"],
        json!([{ "url": sub.path, "label": "English" }])
    );
    assert_eq!(message["startSec"], 5);
    assert_eq!(message["activeSubtitle"], 0);
    let s = session(&page, "media.load");
    page.say(media_state(&s, PlaybackState::Loading, 0.0));
    settle().await;
    assert!(!loading.is_finished());
    page.say(media_state("other", PlaybackState::Playing, 0.0));
    page.say(media_state(&s, PlaybackState::Playing, 5.0));
    settle().await;
    loading.await.expect("task").expect("loaded");
    let seen = playbacks(&drain(&mut events));
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[1].duration_sec, Some(100.0));

    c.pause().await.expect("paused");
    c.seek(50.0).await.expect("moved");
    c.set_subtitle(None).await.expect("no subtitle");
    assert_eq!(code(c.set_subtitle(Some(4)).await), ErrorCode::Invalid);
    c.set_volume(3.0).await.expect("volume");
    let all = kinds(&page);
    assert_eq!(
        all[all.len() - 4..],
        ["media.pause", "media.seek", "media.subtitle", "volume"]
    );
    let volume = json!({ "t": "volume", "level": 1, "muted": true });
    assert_eq!(last(&page, "volume"), Some(volume));

    let superseded = spawn_local(c.load(request()));
    settle().await;
    let failing = spawn_local(c.load(request()));
    settle().await;
    let superseded = superseded.await.expect("task");
    assert_eq!(code(superseded), ErrorCode::Cancelled);
    page.say(ReceiverToServer::MediaState {
        session_id: session(&page, "media.load"),
        state: PlaybackState::Error,
        position_sec: 0.0,
        duration_sec: None,
        error: Some("No decoder.".into()),
    });
    settle().await;
    let error = failing.await.expect("task").expect_err("refused");
    assert_eq!(error.code, ErrorCode::Rejected);
    assert_eq!(error.message, "No decoder.");

    let pending = spawn_local(c.load(LoadRequest {
        seekable: false,
        start_sec: Some(9.0),
        ..request()
    }));
    settle().await;
    assert_eq!(last(&page, "media.load").expect("load")["startSec"], 0);
    let s = session(&page, "media.load");
    page.say(media_state(&s, PlaybackState::Playing, 0.0));
    settle().await;
    pending.await.expect("task").expect("loaded");
    assert_eq!(code(c.seek(3.0).await), ErrorCode::Unsupported);
    c.stop().await.expect("stopped");
    assert!(last(&page, "media.stop").is_some());
    drain(&mut events);
    c.close().await;
    c.close().await;
    assert_eq!(closed(&drain(&mut events)), Some(false));
    assert_eq!(kinds(&page).last().map(String::as_str), Some("idle"));
    assert_eq!(code(c.load(request()).await), ErrorCode::Closed);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn files_a_reloaded_page_continues_where_it_was_a_surviving_one_is_left_alone() {
    let rig = rig_with(timings(5000), BrowserLimits::default());
    let mut page = rig.open();
    settle().await;
    let Opened {
        handle: c,
        mut events,
    } = rig.connect().await;
    let loading = spawn_local(c.load(request()));
    settle().await;
    let id = session(&page, "media.load");
    page.say(playing_of_100(&id, 30.0));
    settle().await;
    loading.await.expect("task").expect("loaded");
    page.leave();
    settle().await;
    let seen = playbacks(&drain(&mut events));
    assert_eq!(seen.last().map(|s| s.state), Some(PlaybackState::Buffering));

    page = rig.open();
    settle().await;
    page.say(playing_of_100(&id, 31.0));
    sleep(Duration::from_millis(400)).await;
    // The page kept playing.
    assert_eq!(last(&page, "media.load"), None);

    page.leave();
    settle().await;
    c.pause().await.expect("paused while the page is away");
    page = rig.open();
    sleep(Duration::from_millis(150)).await;
    let again = last(&page, "media.load").expect("loaded again");
    let start = again["startSec"].as_f64().expect("start");
    assert!((31.0..34.0).contains(&start), "{start}");
    assert_eq!(again["autoplay"], false);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn live_signaling_stale_channels_reload_leave() {
    let rig = rig_with(timings(5000), BrowserLimits::default());
    let mut page = rig.open();
    settle().await;
    let Opened {
        handle: c,
        mut events,
    } = rig.connect().await;
    let one = c.open_rtc("same".into(), BOTH).await.expect("rtc");
    let id_one = session(&page, "rtc.start");
    one.handle.send(RtcSignal::Offer { sdp: "a".into() });
    let signal = json!({ "t": "rtc.signal", "sessionId": id_one, "signal": { "type": "offer", "sdp": "a" } });
    assert_eq!(last(&page, "rtc.signal"), Some(signal));

    let mut two = c.open_rtc("same".into(), BOTH).await.expect("rtc");
    let id_two = session(&page, "rtc.start");
    assert_ne!(id_one, id_two);
    one.handle.close();
    one.handle.send(RtcSignal::Offer { sdp: "late".into() });
    // Closing the old channel does not stop the new one.
    assert_eq!(last(&page, "rtc.stop"), None);
    let answer = |session_id: &str, sdp: &str| ReceiverToServer::RtcSignal {
        session_id: session_id.into(),
        signal: RtcSignal::Answer { sdp: sdp.into() },
    };
    let connected = |session_id: &str| ReceiverToServer::RtcState {
        session_id: session_id.into(),
        state: PageRtcState::Connected,
    };
    page.say(answer(&id_one, "stale"));
    page.say(answer(&id_two, "b"));
    page.say(connected(&id_two));
    settle().await;
    let b = RtcChannelEvent::Signal(RtcSignal::Answer { sdp: "b".into() });
    let up = RtcChannelEvent::Link(RtcLink::Connected);
    assert_eq!(drain(&mut two.events), vec![b, up.clone()]);
    two.handle.set_paused(true);
    assert_eq!(last(&page, "paused").expect("paused")["paused"], true);

    // Socket hiccup: the peer connection survived.
    page.leave();
    settle().await;
    page = rig.open();
    settle().await;
    page.say(connected(&id_two));
    settle().await;
    assert_eq!(last(&page, "paused").expect("paused")["paused"], true);
    sleep(Duration::from_millis(400)).await;
    assert_eq!(drain(&mut two.events), vec![up]);

    // Reload: it did not.
    page.leave();
    settle().await;
    page = rig.open();
    sleep(Duration::from_millis(150)).await;
    let failed = RtcChannelEvent::Link(RtcLink::Failed);
    assert_eq!(drain(&mut two.events), vec![failed]);
    assert_eq!(two.events.recv().await, None, "the channel is over");
    let three = c.open_rtc("same".into(), BOTH).await.expect("rtc");
    page.say(ReceiverToServer::Leave {
        session_id: session(&page, "rtc.start"),
    });
    settle().await;
    assert_eq!(closed(&drain(&mut events)), Some(true));
    three.handle.close();
    three.handle.send(RtcSignal::EndOfCandidates);
    assert_eq!(kinds(&page).last().map(String::as_str), Some("idle"));
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn connect_waits_for_a_page_that_is_reloading_a_vanished_page_closes_the_session() {
    let rig = rig();
    let mut page = rig.open();
    settle().await;
    let r = rig.receiver(&id());
    page.leave();
    settle().await;
    let connecting = spawn_local(rig.driver.connect(r, None));
    settle().await;
    assert!(!connecting.is_finished());
    page = rig.open();
    settle().await;
    let Opened {
        handle: c,
        mut events,
    } = connecting.await.expect("task").expect("connected");
    let loading = spawn_local(c.load(request()));
    settle().await;
    page.leave();
    sleep(Duration::from_millis(400)).await;
    assert_eq!(code(loading.await.expect("task")), ErrorCode::Closed);
    assert_eq!(closed(&drain(&mut events)), Some(true));

    let other = "another-device-0123456";
    rig.open_at(VISITOR, other).leave();
    settle().await;
    let gone = rig
        .driver
        .connect(rig.receiver(&browser_receiver_id(other)), None);
    assert_eq!(code(gone.await), ErrorCode::Unreachable);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn the_device_id_stays_secret_receiver_ids_cannot_be_used_to_take_over_a_page_that_is_away() {
    let rig = rig_with(timings(5000), BrowserLimits::default());
    let page = rig.open();
    settle().await;
    let r = rig.receiver(&id());
    assert!(r.id.starts_with("browser:"));
    // The receiver id does not reveal the device id.
    assert!(!r.id.contains(DEVICE));
    let list = serde_json::to_string(&rig.registry.list()).expect("json");
    assert!(!list.contains(DEVICE));
    assert_eq!(last(&page, "welcome").expect("welcome")["receiverId"], id());
    let Opened { handle: c, .. } = rig.connect().await;
    let _rtc = c.open_rtc("s".into(), BOTH).await.expect("rtc");
    page.leave(); // the TV reloads
    settle().await;

    // Someone who saw the receiver id (a phone's state) tries it as a device id.
    let intruder = rig.open_at(address(66), &id()["browser:".len()..]);
    settle().await;
    let welcome = last(&intruder, "welcome").expect("welcome");
    assert_ne!(welcome["receiverId"], id());
    assert_eq!(last(&intruder, "rtc.start"), None);
    let back = rig.open();
    settle().await;
    // The real page gets its place back.
    assert_eq!(last(&back, "welcome").expect("welcome")["receiverId"], id());
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn new_pages_are_limited_per_address_and_in_total_known_pages_may_always_return() {
    let limits = BrowserLimits {
        devices_per_address: 3,
        devices: 5,
    };
    let rig = rig_with(timings(5000), limits);
    let ids = |n: u32| format!("flood-device-{n:06}");
    for i in 0..3 {
        rig.open_at(address(66), &ids(i)).leave();
        settle().await;
    }
    let refused = rig.open_at(address(66), &ids(3));
    settle().await;
    assert!(!refused.is_open());
    assert!(bye(&refused).is_some_and(|b| b.contains("Too many screens")));
    assert_eq!(last(&refused, "welcome"), None);
    // No receiver for a refused page.
    assert!(rig.registry.get(&browser_receiver_id(&ids(3))).is_none());
    // A known page from that address may come back.
    let known = rig.open_at(address(66), &ids(1));
    settle().await;
    assert!(last(&known, "welcome").is_some());
    // Other addresses are not affected.
    let other = rig.open_at(address(67), &ids(10));
    let another = rig.open_at(address(68), &ids(11));
    settle().await;
    assert!(last(&other, "welcome").is_some());
    assert!(last(&another, "welcome").is_some());
    // The total is limited as well.
    let full = rig.open_at(address(69), &ids(12));
    settle().await;
    assert_eq!(last(&full, "welcome"), None);
    assert_eq!(rig.registry.list().len(), 5);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_volume_change_made_while_the_page_was_away_is_not_undone_by_its_welcome_report() {
    let rig = rig_with(timings(5000), BrowserLimits::default());
    let page = rig.open();
    page.say(ReceiverToServer::Volume {
        level: 1.0,
        muted: false,
    });
    settle().await;
    let Opened {
        handle: c,
        mut events,
    } = rig.connect().await;
    assert_eq!(drain(&mut events).len(), 1);
    page.leave();
    settle().await;
    c.set_volume(0.3).await.expect("volume");

    // Like the real page: it applies volume messages in order and reports its level on welcome.
    let fresh = rig.open();
    settle().await;
    let order = kinds(&fresh);
    let at = |kind: &str| order.iter().position(|k| k == kind);
    assert!(at("volume") < at("welcome"), "{order:?}");
    let level = last(&fresh, "volume").expect("volume")["level"]
        .as_f64()
        .expect("level");
    fresh.say(ReceiverToServer::Volume {
        level,
        muted: false,
    });
    settle().await;
    let volumes: Vec<_> = drain(&mut events)
        .into_iter()
        .filter_map(|e| match e {
            ConnectionEvent::Volume { level, .. } => level,
            _ => None,
        })
        .collect();
    assert_eq!(volumes.last(), Some(&0.3));
    assert_eq!(level, 0.3);
}

#[test]
fn media_support_follows_what_the_page_can_play() {
    let item = |change: &dyn Fn(&mut MediaItem)| {
        let mut item = media_item("i");
        change(&mut item);
        item
    };
    let caps = caps_playable();
    let support =
        |change: &dyn Fn(&mut MediaItem)| browser_media_support("TV", &caps, &item(change));
    let mode = |change: &dyn Fn(&mut MediaItem)| match support(change) {
        MediaSupport::Direct { .. } => "direct",
        MediaSupport::Convert { .. } => "convert",
        MediaSupport::Live { .. } => "live",
        MediaSupport::Unsupported { .. } => "unsupported",
    };
    let codecs = |video: &'static str, audio: &'static str| {
        move |i: &mut MediaItem| {
            i.video_codec = Some(video.into());
            i.audio_codec = Some(audio.into());
        }
    };
    assert_eq!(mode(&|_| {}), "direct");
    assert_eq!(mode(&codecs("h264", "aac")), "direct");
    let quicktime = |audio: &'static str| {
        move |i: &mut MediaItem| {
            codecs("h264", audio)(i);
            i.mime = "video/quicktime".into();
        }
    };
    let mp4 = MediaSupport::Direct {
        mime: "video/mp4".into(),
    };
    assert_eq!(support(&quicktime("aac")), mp4);
    assert_eq!(mode(&quicktime("pcm_s16le")), "convert");
    assert_eq!(mode(&|i| i.video_codec = Some("hevc".into())), "convert");
    assert_eq!(mode(&codecs("h264", "ac3")), "convert");
    assert_eq!(
        mode(&|i| {
            codecs("h264", "aac")(i);
            i.mime = "video/x-matroska".into();
        }),
        "convert"
    );
    let avi = item(&|i| i.mime = "video/x-msvideo".into());
    let nothing = browser_media_support("TV", &[], &avi);
    assert!(matches!(nothing, MediaSupport::Unsupported { .. }));
    assert_eq!(
        mode(&|i| {
            i.kind = MediaKind::Audio;
            i.mime = "audio/mpeg".into();
            i.audio_codec = Some("mp3".into());
        }),
        "direct"
    );
    let alac = support(&|i| {
        i.kind = MediaKind::Audio;
        i.mime = "audio/x-m4a".into();
        i.audio_codec = Some("alac".into());
    });
    assert!(
        matches!(alac, MediaSupport::Convert { target, .. } if target.container == ConvertContainer::Mp3)
    );
    let image = |mime: &'static str| {
        move |i: &mut MediaItem| {
            i.kind = MediaKind::Image;
            i.mime = mime.into();
        }
    };
    assert_eq!(mode(&image("image/jpeg")), "direct");
    assert_eq!(mode(&image("image/heic")), "unsupported");
    // Fits the limits of the hello.
    let probes = probes();
    assert!(probes.len() <= 64 && probes.iter().all(|p| p.len() <= 120));
    let tv = "Mozilla/5.0 (Linux; Android 9; AFTMM) AppleWebKit Silk/108";
    assert_eq!(guess_kind(tv), ReceiverKind::Tv);
    let phone = "Mozilla/5.0 (iPhone; CPU iPhone OS 17_0)";
    assert_eq!(guess_kind(phone), ReceiverKind::Phone);
    let computer = "Mozilla/5.0 (Windows NT 10.0; Win64; x64)";
    assert_eq!(guess_kind(computer), ReceiverKind::Computer);
}

// ---- cases that the TypeScript did not have ------------------------------------------------------

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_new_host_name_is_sent_to_every_page() {
    let rig = rig();
    let page = rig.open();
    settle().await;
    rig.store
        .change(|s| s.device_name = "Living Room PC".into());
    settle().await;
    let welcome = last(&page, "welcome").expect("welcome");
    assert_eq!(welcome["hostName"], "Living Room PC");
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn urls_on_a_lan_address_of_ours_become_paths_and_others_stay() {
    let rig = rig();
    rig.net.set(vec![lan_address([192, 168, 1, 5], 24)]);
    let page = rig.open();
    settle().await;
    let Opened { handle: c, .. } = rig.connect().await;
    let port = rig.http.port();
    let lan = format!("http://192.168.1.5:{port}/media/7/b.mp4?k=1");
    let first = spawn_local(c.load(LoadRequest {
        url: lan,
        ..request()
    }));
    settle().await;
    let message = last(&page, "media.load").expect("load");
    assert_eq!(message["url"], "/media/7/b.mp4?k=1");
    let foreign = format!("http://192.168.1.6:{port}/x.mp4");
    let second = spawn_local(c.load(LoadRequest {
        url: foreign.clone(),
        ..request()
    }));
    settle().await;
    assert_eq!(last(&page, "media.load").expect("load")["url"], foreign);
    // The first was replaced by the second.
    assert_eq!(code(first.await.expect("task")), ErrorCode::Cancelled);
    second.abort();
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_load_without_any_answer_fails_after_12_s_and_one_with_an_answer_succeeds() {
    let rig = rig();
    let page = rig.open();
    settle().await;
    let Opened { handle: c, .. } = rig.connect().await;
    let silent = spawn_local(c.load(request()));
    sleep(Duration::from_millis(12_100)).await;
    assert_eq!(code(silent.await.expect("task")), ErrorCode::Unreachable);
    let slow = spawn_local(c.load(request()));
    settle().await;
    let s = session(&page, "media.load");
    page.say(media_state(&s, PlaybackState::Loading, 0.0));
    sleep(Duration::from_millis(12_100)).await;
    slow.await.expect("task").expect("heard from the page");
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn disposing_ends_connections_and_turns_new_pages_away() {
    let rig = rig();
    let _page = rig.open();
    settle().await;
    let Opened {
        handle: _connection,
        mut events,
    } = rig.connect().await;
    rig.driver.dispose();
    assert_eq!(closed(&drain(&mut events)), Some(true));
    let late = rig.open_at(VISITOR, "late-device-0123456789");
    settle().await;
    assert_eq!(bye(&late).as_deref(), Some(BYE_SHUTDOWN));
    let gone = rig.driver.connect(rig.receiver(&id()), None);
    assert_eq!(code(gone.await), ErrorCode::Unreachable);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn dropping_the_connection_stops_the_page() {
    let rig = rig();
    let page = rig.open();
    settle().await;
    let Opened { handle, .. } = rig.connect().await;
    let rtc = handle.open_rtc("s".into(), BOTH).await.expect("rtc");
    drop(rtc);
    assert!(last(&page, "rtc.stop").is_some());
    drop(handle);
    assert_eq!(kinds(&page).last().map(String::as_str), Some("idle"));
}
