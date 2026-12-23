//! The AirPlay driver against mock receivers: discovery, authentication, playback, events, sound.
//! Ported from `test/airplay/driver.test.ts`.

mod mock;

use farscreen_airplay::plist::{Dict, Value};
use farscreen_airplay::profile::profile_of;
use farscreen_airplay::{
    AIRPLAY_TYPE, AirplayDeps, AirplayDriver, AirplayOptions, RAOP_TYPE, Timings,
};
use farscreen_core::testing::{FakeRaop, fake_deps};
use farscreen_core::{
    ConnectionEvent, EventStream, LiveContainer, LiveFormat, LoadRequest, MdnsService,
    MediaSupport, MediaTime, MirrorFormat, Opened, PcmBlock, RaopClient, RaopClosed, RaopLink,
    RaopNeeds, RaopTarget, ReceiverConnection, ReceiverDraft, ReceiverDriver, Result,
    StoredCredential, Task, Want,
};
use farscreen_model::{
    DiscoverySource, ErrorCode, FarscreenError, LatencyClass, MediaItem, MediaKind, PlaybackState,
    PlaybackStatus, Receiver, ReceiverAuth, ReceiverKind,
};
use mock::{Mock, MockOptions, Phase, Variant};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, TcpListener};
use std::rc::Rc;
use std::time::{Duration, Instant};

// ---- helpers ------------------------------------------------------------------------------------

/// `FakeRaop` with the answers of the TypeScript test: `pw=true` needs a password, an Apple TV
/// model needs pairing. `planner`: ask the real RAOP planner instead.
struct TsRaop {
    inner: Rc<FakeRaop>,
    planner: bool,
}

impl RaopClient for TsRaop {
    fn can_stream(
        &self,
        txt: &BTreeMap<String, String>,
    ) -> std::result::Result<(), (RaopNeeds, String)> {
        if self.planner {
            return farscreen_raop::plan::can_stream(txt);
        }
        if txt.get("pw").is_some_and(|v| v == "true") {
            return Err((RaopNeeds::Password, "needs a password".into()));
        }
        let model = txt
            .get("am")
            .or_else(|| txt.get("model"))
            .map_or("", String::as_str);
        if model.starts_with("AppleTV") {
            return Err((RaopNeeds::Pairing, "AirPlay 2 audio needs pairing.".into()));
        }
        Ok(())
    }

    fn open(&self, target: RaopTarget, volume: f64, client_name: String) -> Task<Result<RaopLink>> {
        self.inner.open(target, volume, client_name)
    }
}

fn ts_raop() -> (Rc<TsRaop>, Rc<FakeRaop>) {
    let inner = FakeRaop::new();
    let raop = Rc::new(TsRaop {
        inner: inner.clone(),
        planner: false,
    });
    (raop, inner)
}

fn timings(load_ms: u64) -> Timings {
    Timings {
        poll: Duration::from_millis(25),
        retry: Duration::from_millis(10),
        start_polls: 40,
        request: Duration::from_millis(3000),
        load: Duration::from_millis(load_ms),
        ..Timings::default()
    }
}

struct Setup {
    probe_port: u16,
    load_ms: u64,
    mirroring: bool,
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            probe_port: 7000,
            load_ms: 8000,
            mirroring: false,
        }
    }
}

fn driver_with(raop: Rc<dyn RaopClient>, s: Setup) -> Rc<AirplayDriver> {
    let (base, _, _) = fake_deps();
    let options = AirplayOptions {
        timings: timings(s.load_ms),
        probe_port: s.probe_port,
        mirroring: s.mirroring,
        ..AirplayOptions::default()
    };
    AirplayDriver::with_options(AirplayDeps { base, raop }, options)
}

fn setup() -> Rc<AirplayDriver> {
    driver_with(ts_raop().0, Setup::default())
}

fn service(kind: &str, name: &str, port: u16, txt: &[(&str, &str)]) -> MdnsService {
    MdnsService {
        kind: kind.into(),
        name: name.into(),
        host: "mock.local".into(),
        addresses: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
        port,
        txt: txt
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect(),
    }
}

fn service_map(kind: &str, name: &str, port: u16, txt: BTreeMap<String, String>) -> MdnsService {
    MdnsService {
        txt,
        ..service(kind, name, port, &[])
    }
}

fn receiver(draft: ReceiverDraft) -> Receiver {
    Receiver {
        id: draft.id,
        family: draft.family,
        name: draft.name,
        kind: draft.kind,
        model: draft.model,
        manufacturer: draft.manufacturer,
        host: draft.host,
        port: draft.port,
        capabilities: draft.capabilities,
        auth: draft.auth,
        note: draft.note,
        paired: false,
        source: DiscoverySource::Mdns,
        online: true,
        last_seen: 0,
        pinned: None,
        meta: draft.meta,
    }
}

fn draft(driver: &AirplayDriver, s: &MdnsService) -> ReceiverDraft {
    driver.draft_from_mdns(s, None).expect("a draft")
}

fn receiver_of(driver: &AirplayDriver, mock: &Mock) -> Receiver {
    receiver(draft(
        driver,
        &service_map(AIRPLAY_TYPE, "Mock", mock.port, mock.txt()),
    ))
}

async fn until(what: &str, ok: impl Fn() -> bool) {
    for _ in 0..400 {
        if ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(ok(), "{what} not reached");
}

/// Collects the events of a connection as they are asked for.
struct Watch {
    stream: RefCell<EventStream<ConnectionEvent>>,
    events: RefCell<Vec<ConnectionEvent>>,
}

impl Watch {
    fn new(stream: EventStream<ConnectionEvent>) -> Self {
        Self {
            stream: RefCell::new(stream),
            events: RefCell::default(),
        }
    }

    fn drain(&self) {
        while let Some(e) = self.stream.borrow_mut().try_recv() {
            self.events.borrow_mut().push(e);
        }
    }

    fn states(&self) -> Vec<PlaybackStatus> {
        self.drain();
        self.events
            .borrow()
            .iter()
            .filter_map(|e| match e {
                ConnectionEvent::Playback(s) => Some(s.clone()),
                _ => None,
            })
            .collect()
    }

    fn last(&self) -> Option<PlaybackStatus> {
        self.states().pop()
    }

    fn is(&self, state: PlaybackState) -> bool {
        self.last().is_some_and(|s| s.state == state)
    }

    fn closed(&self) -> Vec<(bool, String)> {
        self.drain();
        self.events
            .borrow()
            .iter()
            .filter_map(|e| match e {
                ConnectionEvent::Closed {
                    by_receiver,
                    reason,
                } => Some((*by_receiver, reason.clone())),
                _ => None,
            })
            .collect()
    }
}

type Conn = Rc<dyn ReceiverConnection>;

async fn connect(
    driver: &AirplayDriver,
    r: &Receiver,
    credential: Option<StoredCredential>,
) -> (Conn, Watch) {
    match driver.connect(r.clone(), credential).await {
        Ok(Opened { handle, events }) => (handle, Watch::new(events)),
        Err(e) => panic!("connect: {e:?}"),
    }
}

fn video(url: &str) -> LoadRequest {
    LoadRequest {
        url: url.into(),
        mime: "video/mp4".into(),
        kind: MediaKind::Video,
        live: false,
        title: "Film".into(),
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

fn live_hls(url: &str) -> LoadRequest {
    LoadRequest {
        mime: "application/vnd.apple.mpegurl".into(),
        live: true,
        title: "Screen".into(),
        duration_sec: None,
        seekable: false,
        ..video(url)
    }
}

fn image(url: &str) -> LoadRequest {
    LoadRequest {
        mime: "image/jpeg".into(),
        kind: MediaKind::Image,
        duration_sec: None,
        seekable: false,
        ..video(url)
    }
}

fn check_sentence(e: &FarscreenError) {
    let m = &e.message;
    assert!(
        m.starts_with(|c: char| c.is_ascii_uppercase()) && m.ends_with('.'),
        "plain sentence: {m}"
    );
}

async fn rejects<T>(task: impl Future<Output = Result<T>>, code: ErrorCode) -> FarscreenError {
    match task.await {
        Ok(_) => panic!("expected {code:?}"),
        Err(e) => {
            assert_eq!(e.code, code, "{e:?}");
            check_sentence(&e);
            e
        }
    }
}

fn item(kind: MediaKind, mime: &str, video: Option<&str>, audio: Option<&str>) -> MediaItem {
    MediaItem {
        id: "i".into(),
        path: "p".into(),
        name: "n".into(),
        title: "t".into(),
        kind,
        size_bytes: 1,
        mime: mime.into(),
        duration_sec: None,
        width: None,
        height: None,
        video_codec: video.map(str::to_owned),
        audio_codec: audio.map(str::to_owned),
        audio_channels: None,
        audio_tracks: None,
        subtitles: Vec::new(),
        error: None,
    }
}

fn hls(segments: LiveContainer, video: bool, audio: bool) -> LiveFormat {
    LiveFormat::Hls {
        segments,
        video,
        audio,
    }
}

const PCM: LiveFormat = LiveFormat::Pcm {
    sample_rate: 44_100,
    block_frames: 352,
};

// ---- discovery ------------------------------------------------------------------------------------

#[tokio::test(flavor = "local")]
async fn merges_airplay_and_raop_of_one_device_and_derives_capabilities() {
    let driver = driver_with(
        ts_raop().0,
        Setup {
            mirroring: true,
            ..Setup::default()
        },
    );
    let features = "0x4A7FDFD5,0x3C155FDE";
    let ap = draft(
        &driver,
        &service(
            AIRPLAY_TYPE,
            "Living Room",
            7000,
            &[
                ("deviceid", "58:55:CA:1A:E2:88"),
                ("features", features),
                ("flags", "0x244"),
                ("model", "AppleTV6,2"),
            ],
        ),
    );
    assert_eq!(ap.id, "airplay:5855CA1AE288");
    assert_eq!(ap.kind, ReceiverKind::Tv);
    assert_eq!(ap.auth, ReceiverAuth::Pin);
    assert_eq!(ap.manufacturer.as_deref(), Some("Apple"));
    // Screen mirroring (feature bit 7) makes the live screen real-time.
    let c = &ap.capabilities;
    assert!(c.media_video && c.live_video && c.live_latency == LatencyClass::Realtime);
    assert_eq!(c.subtitles, Some(false));
    assert_eq!(
        driver
            .id_from_mdns(RAOP_TYPE, "5855CA1AE288@Living Room")
            .as_deref(),
        Some("airplay:5855CA1AE288")
    );
    assert_eq!(driver.id_from_mdns(AIRPLAY_TYPE, "Living Room"), None);
    let existing = receiver(ap.clone());
    let raop = service(
        RAOP_TYPE,
        "5855CA1AE288@Living Room",
        7000,
        &[("am", "AppleTV6,2"), ("ft", features), ("sf", "0x244")],
    );
    let merged = driver
        .draft_from_mdns(&raop, Some(&existing))
        .expect("merged");
    assert_eq!(merged.id, ap.id);
    assert_eq!(merged.name, "Living Room");
    assert_eq!(merged.meta["airplayPort"], "7000");
    assert_eq!(merged.meta["raopPort"], "7000");
    assert!(merged.meta.contains_key("airplayTxt") && merged.meta.contains_key("raopTxt"));
    // Real-time mirroring (sound as ALAC) first, HLS of the screen with AAC next; sound alone goes
    // the HLS way since AirPlay 2 RAOP is not available.
    let r = receiver(merged);
    let both = Want {
        video: true,
        audio: true,
    };
    let screen = driver.live_formats(&r, both);
    assert_eq!(screen[0], LiveFormat::AirplayMirror { audio: true });
    assert_eq!(
        driver.live_formats(
            &r,
            Want {
                video: true,
                audio: false
            }
        )[0],
        LiveFormat::AirplayMirror { audio: false }
    );
    assert_eq!(screen[1], hls(LiveContainer::MpegTs, true, true));
    assert_eq!(screen[2], hls(LiveContainer::Mp4, true, true));
    let sound = Want {
        video: false,
        audio: true,
    };
    assert_eq!(
        driver.live_formats(&r, sound),
        vec![hls(LiveContainer::MpegTs, false, true)]
    );
    // Limits of the live stream.
    let limits = driver.live_limits(&r).expect("limits");
    assert_eq!(
        (
            limits.max_width,
            limits.max_height,
            limits.max_fps,
            limits.max_video_kbps
        ),
        (1920, 1080, 30, 8000)
    );

    // A speaker announced only as RAOP.
    let speaker = draft(
        &driver,
        &service(
            RAOP_TYPE,
            "001122334455@Kitchen",
            5000,
            &[
                ("am", "AirPort10,115"),
                ("cn", "0,1"),
                ("et", "0,1"),
                ("sf", "0x4"),
            ],
        ),
    );
    assert_eq!(speaker.id, "airplay:001122334455");
    assert_eq!(speaker.name, "Kitchen");
    assert_eq!(speaker.kind, ReceiverKind::Speaker);
    assert_eq!(speaker.port, 5000);
    let c = &speaker.capabilities;
    assert!(c.live_audio && !c.live_video && c.volume);
    let sr = receiver(speaker);
    assert_eq!(driver.live_formats(&sr, sound), vec![PCM]);
    assert_eq!(driver.live_formats(&sr, both), Vec::new());
    // Speakers take files live: played here, sound sent as it plays.
    let song = item(MediaKind::Audio, "audio/flac", None, None);
    assert!(matches!(
        driver.media_support(&sr, &song),
        MediaSupport::Live { .. }
    ));
    let clip = item(MediaKind::Video, "video/x-matroska", None, None);
    assert!(matches!(
        driver.media_support(&sr, &clip),
        MediaSupport::Live { .. }
    ));
    // Restricted and FairPlay-only devices are shown with a reason.
    let locked = draft(
        &driver,
        &service(
            AIRPLAY_TYPE,
            "Locked",
            7000,
            &[
                ("deviceid", "AA:AA:AA:AA:AA:AA"),
                ("features", features),
                ("acl", "1"),
            ],
        ),
    );
    assert_eq!(locked.auth, ReceiverAuth::Unsupported);
    assert!(locked.note.is_some());
    let ap2speaker = draft(
        &driver,
        &service(
            RAOP_TYPE,
            "0A0B0C0D0E0F@Bedroom TV",
            7000,
            &[("am", "AppleTV11,1"), ("ft", features)],
        ),
    );
    assert_eq!(ap2speaker.auth, ReceiverAuth::Unsupported);
}

#[tokio::test(flavor = "local")]
async fn mirroring_is_not_offered_until_it_exists() {
    // The default: package 12 brings mirroring; until then the HLS copy is the live screen.
    let driver = setup();
    let ap = draft(
        &driver,
        &service(
            AIRPLAY_TYPE,
            "Living Room",
            7000,
            &[
                ("deviceid", "58:55:CA:1A:E2:88"),
                ("features", "0x4A7FDFD5,0x3C155FDE"),
                ("flags", "0x244"),
                ("model", "AppleTV6,2"),
            ],
        ),
    );
    assert_eq!(ap.capabilities.live_latency, LatencyClass::Seconds);
    assert!(ap.note.is_some());
    let formats = driver.live_formats(
        &receiver(ap),
        Want {
            video: true,
            audio: true,
        },
    );
    assert_eq!(formats[0], hls(LiveContainer::MpegTs, true, true));
}

#[tokio::test(flavor = "local")]
async fn airplay2_devices_known_only_from_airplay_are_not_offered_raop_sound() {
    // The real RAOP planner: it reads the model as 'am', which the _airplay._tcp record calls 'model'.
    let raop = Rc::new(TsRaop {
        inner: FakeRaop::new(),
        planner: true,
    });
    let driver = driver_with(raop, Setup::default());
    let sound = Want {
        video: false,
        audio: true,
    };
    let atv = receiver(draft(
        &driver,
        &service(
            AIRPLAY_TYPE,
            "Den",
            7000,
            &[
                ("deviceid", "58:55:CA:1A:E2:99"),
                ("features", "0x4A7FDFD5,0x3C155FDE"),
                ("flags", "0x4"),
                ("model", "AppleTV6,2"),
            ],
        ),
    ));
    assert_eq!(
        driver.live_formats(&atv, sound),
        vec![hls(LiveContainer::MpegTs, false, true)]
    );
    let homepod = draft(
        &driver,
        &service(
            AIRPLAY_TYPE,
            "Kitchen",
            7000,
            &[
                ("deviceid", "58:55:CA:1A:E2:AA"),
                ("features", "0x4A7FCA00,0xBC354BD0"),
                ("flags", "0x4"),
                ("model", "AudioAccessory5,1"),
            ],
        ),
    );
    assert!(!homepod.capabilities.live_audio && !homepod.capabilities.media_audio);
    assert_eq!(driver.live_formats(&receiver(homepod), sound), Vec::new());
    // Third-party receivers in the same situation keep RAOP sound, with their plan unchanged.
    let other = draft(
        &driver,
        &service(
            AIRPLAY_TYPE,
            "Speaker",
            7000,
            &[
                ("deviceid", "58:55:CA:1A:E2:BB"),
                ("features", "0x40000A00"),
                ("flags", "0x4"),
                ("model", "Acme,1"),
            ],
        ),
    );
    assert!(other.capabilities.live_audio);
    let txt = profile_of(&other.meta).raop.expect("raop").txt;
    let plan = farscreen_raop::plan::plan_for(&txt).expect("a plan");
    assert_eq!(
        plan.crypto,
        farscreen_raop::plan::Crypto::Rsa,
        "unchanged RAOP plan"
    );
}

#[tokio::test(flavor = "local")]
async fn media_support_decisions() {
    let driver = setup();
    let r = receiver(draft(
        &driver,
        &service(
            AIRPLAY_TYPE,
            "TV",
            7000,
            &[
                ("deviceid", "01:02:03:04:05:06"),
                ("features", "0x20F7"),
                ("model", "Xbmc,1"),
            ],
        ),
    ));
    let support = |i: MediaItem| driver.media_support(&r, &i);
    assert_eq!(
        support(item(
            MediaKind::Video,
            "video/mp4",
            Some("h264"),
            Some("aac")
        )),
        MediaSupport::Direct {
            mime: "video/mp4".into()
        }
    );
    // AirPlay players read files with byte ranges.
    match support(item(
        MediaKind::Video,
        "video/x-matroska",
        Some("h264"),
        None,
    )) {
        MediaSupport::Convert { target, .. } => assert!(target.needs_ranges),
        other => panic!("{other:?}"),
    }
    let mut surround = item(
        MediaKind::Video,
        "video/x-matroska",
        Some("h264"),
        Some("dts"),
    );
    surround.audio_channels = Some(6);
    match support(surround) {
        MediaSupport::Convert { target, .. } => assert_eq!(target.max_audio_channels, 6),
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        support(item(MediaKind::Video, "video/mp4", Some("vp9"), None)),
        MediaSupport::Convert { .. }
    ));
    assert!(matches!(
        support(item(MediaKind::Audio, "audio/mpeg", None, Some("mp3"))),
        MediaSupport::Direct { .. }
    ));
    assert!(matches!(
        support(item(MediaKind::Audio, "audio/flac", None, Some("flac"))),
        MediaSupport::Convert { .. }
    ));
    assert!(matches!(
        support(item(MediaKind::Image, "image/jpeg", None, None)),
        MediaSupport::Direct { .. }
    ));
    assert!(matches!(
        support(item(MediaKind::Image, "image/webp", None, None)),
        MediaSupport::Unsupported { .. }
    ));
}

// ---- legacy ---------------------------------------------------------------------------------------

#[tokio::test(flavor = "local")]
async fn legacy_play_start_offset_pause_seek_events_stopped_on_device_ended_stop_close() {
    let mock = Mock::start(MockOptions {
        variant: Variant::Legacy,
        fail500: 2,
        ..MockOptions::default()
    });
    let driver = setup();
    let r = receiver_of(&driver, &mock);
    assert_eq!(r.auth, ReceiverAuth::None);
    let (conn, w) = connect(&driver, &r, None).await;
    let mut first = video("http://10.0.0.5:4747/media/t/film.mp4");
    first.start_sec = Some(30.0);
    conn.load(first).await.expect("load");
    {
        let s = mock.state();
        assert_eq!(s.plays.len(), 1);
        assert_eq!(
            s.plays[0].str("Content-Location"),
            Some("http://10.0.0.5:4747/media/t/film.mp4")
        );
        assert_eq!(s.plays[0].num("Start-Position"), Some(0.0));
        assert_eq!(s.plays[0].str("userAgent"), Some("MediaControl/1.0"));
    }
    assert_eq!(
        mock.log_count("POST /play"),
        3,
        "two 500 answers were retried"
    );
    assert!(mock.log_has("POST /reverse"));
    until("seek to the start offset", || {
        mock.log_has("POST /scrub?position=30.000000")
    })
    .await;
    until("playing", || w.is(PlaybackState::Playing)).await;
    assert!(w.states().iter().any(|s| s.state == PlaybackState::Loading));
    conn.pause().await.expect("pause");
    assert!(mock.log_has("POST /rate?value=0.000000"));
    until("paused", || w.is(PlaybackState::Paused)).await;
    conn.play().await.expect("play");
    conn.seek(50.0).await.expect("seek");
    assert!(mock.log_has("POST /scrub?position=50.000000"));
    // Stopped with the TV's remote halfway: idle (not ended), the connection stays.
    mock.end_playback(false);
    until("idle after stop on the device", || {
        w.is(PlaybackState::Idle)
    })
    .await;
    assert!(w.closed().is_empty());
    // The next item plays to its end.
    conn.load(video("http://10.0.0.5:4747/media/t/two.mp4"))
        .await
        .expect("load");
    until("second item playing", || w.is(PlaybackState::Playing)).await;
    mock.end_playback(true);
    until("ended", || w.is(PlaybackState::Ended)).await;
    conn.load(video("http://10.0.0.5:4747/media/t/three.mp4"))
        .await
        .expect("load");
    conn.stop().await.expect("stop");
    assert!(mock.log_has("POST /stop"));
    assert_eq!(w.last().map(|s| s.state), Some(PlaybackState::Idle));
    conn.set_volume(0.25).await.expect("volume");
    assert_eq!(mock.state().volume, Some(0.25));
    conn.close().await;
    conn.close().await;
    until("closed event", || !w.closed().is_empty()).await;
    assert_eq!(w.closed(), vec![(false, "closed".to_owned())]);
    until("sockets closed", || mock.open_connections() == 0).await;
}

#[tokio::test(flavor = "local")]
async fn legacy_live_hls_has_no_duration_and_is_judged_by_readiness() {
    let mock = Mock::start(MockOptions::default());
    let driver = setup();
    let (conn, w) = connect(&driver, &receiver_of(&driver, &mock), None).await;
    conn.load(live_hls("http://10.0.0.5:4747/live/x/index.m3u8"))
        .await
        .expect("load");
    until("playing", || w.is(PlaybackState::Playing)).await;
    assert_eq!(w.last().and_then(|s| s.duration_sec), None);
    rejects(conn.seek(10.0), ErrorCode::Unsupported).await;
    conn.close().await;
}

#[tokio::test(flavor = "local")]
async fn legacy_receiver_with_a_password_http_digest() {
    let mock = Mock::start(MockOptions {
        password: Some("hunter2".into()),
        ..MockOptions::default()
    });
    let driver = setup();
    let r = receiver_of(&driver, &mock);
    assert_eq!(r.auth, ReceiverAuth::Password);
    let password = |p: &str| {
        Some(StoredCredential {
            password: Some(p.into()),
            pairing: None,
        })
    };
    rejects(driver.connect(r.clone(), None), ErrorCode::AuthRequired).await;
    rejects(
        driver.connect(r.clone(), password("wrong")),
        ErrorCode::AuthFailed,
    )
    .await;
    let (conn, _w) = connect(&driver, &r, password("hunter2")).await;
    conn.load(video("http://10.0.0.5:4747/media/t/film.mp4"))
        .await
        .expect("load");
    assert_eq!(mock.state().plays.len(), 1);
    conn.close().await;
}

#[tokio::test(flavor = "local")]
async fn legacy_device_verification_pin_pairing_wrong_code_then_verified_sessions() {
    let mock = Mock::start(MockOptions {
        legacy_pin: Some("2271".into()),
        ..MockOptions::default()
    });
    let driver = setup();
    let r = receiver_of(&driver, &mock);
    assert_eq!(r.auth, ReceiverAuth::Pin);
    rejects(driver.connect(r.clone(), None), ErrorCode::AuthRequired).await;
    let bad = driver.begin_pairing(r.clone()).await.expect("pairing");
    assert_eq!(mock.state().pin_shown, 1);
    rejects(bad.submit("1111".into()), ErrorCode::AuthFailed).await;
    let flow = driver.begin_pairing(r.clone()).await.expect("pairing");
    let credential = flow.submit("2271".into()).await.expect("paired");
    let pairing = credential.pairing.clone().expect("pairing");
    assert_eq!(pairing["kind"], "legacy");
    let id = &pairing["clientId"];
    assert!(
        id.len() == 16
            && id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'A'..=b'F').contains(&b)),
        "{id}"
    );
    let (conn, w) = connect(&driver, &r, Some(credential.clone())).await;
    conn.load(video("http://10.0.0.5:4747/media/t/film.mp4"))
        .await
        .expect("load");
    until("playing", || w.is(PlaybackState::Playing)).await;
    conn.close().await;
    // Pairing with another computer invalidates ours.
    mock.state().legacy_paired = Some(vec![0; 32]);
    rejects(driver.connect(r, Some(credential)), ErrorCode::AuthFailed).await;
}

/// Serves `body` to every GET on 127.0.0.1.
fn http_server(body: Vec<u8>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("address").port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(&[head.as_bytes(), &body].concat());
        }
    });
    port
}

#[tokio::test(flavor = "local")]
async fn legacy_photos_are_fetched_from_our_server_and_sent_with_put_photo() {
    let jpeg = [vec![0xff, 0xd8, 0xff], vec![7; 5000]].concat();
    let port = http_server(jpeg.clone());
    let mock = Mock::start(MockOptions::default());
    let driver = setup();
    let (conn, w) = connect(&driver, &receiver_of(&driver, &mock), None).await;
    conn.load(image(&format!("http://127.0.0.1:{port}/p/a.jpg")))
        .await
        .expect("photo");
    assert_eq!(mock.state().photos[0], jpeg);
    assert_eq!(w.last().map(|s| s.state), Some(PlaybackState::Playing));
    rejects(
        conn.load(image("http://127.0.0.1:1/x.jpg")),
        ErrorCode::Rejected,
    )
    .await;
    conn.close().await;
}

#[tokio::test(flavor = "local")]
async fn a_receiver_that_vanishes_during_playback_is_lost_not_closed_by_the_receiver() {
    let mock = Mock::start(MockOptions::default());
    let driver = setup();
    let (conn, w) = connect(&driver, &receiver_of(&driver, &mock), None).await;
    conn.load(video("http://10.0.0.5:4747/media/t/film.mp4"))
        .await
        .expect("load");
    until("playing", || w.is(PlaybackState::Playing)).await;
    mock.drop_all();
    until("closed", || w.closed().len() == 1).await;
    // A dropped connection is a network loss: the session may connect again.
    assert!(!w.closed()[0].0);
    rejects(conn.load(video("http://x/y.mp4")), ErrorCode::Closed).await;
}

// ---- AirPlay 2 ------------------------------------------------------------------------------------

#[tokio::test(flavor = "local")]
async fn airplay2_apple_tv_pin_pairing_verify_encrypted_session_play_polling_pause_close() {
    let mock = Mock::start(MockOptions {
        variant: Variant::Atv,
        pin: Some("4821".into()),
        ..MockOptions::default()
    });
    let driver = setup();
    let r = receiver_of(&driver, &mock);
    assert_eq!(r.auth, ReceiverAuth::Pin);
    rejects(driver.connect(r.clone(), None), ErrorCode::AuthRequired).await;
    let wrong = driver.begin_pairing(r.clone()).await.expect("pairing");
    assert_eq!(mock.state().pin_shown, 1);
    rejects(wrong.submit("0000".into()), ErrorCode::AuthFailed).await;
    let flow = driver.begin_pairing(r.clone()).await.expect("pairing");
    let credential = flow.submit("4821".into()).await.expect("paired");
    assert_eq!(
        credential.pairing.as_ref().map(|p| p["kind"].as_str()),
        Some("hap")
    );
    assert_eq!(mock.state().paired.len(), 1);

    let (conn, w) = connect(&driver, &r, Some(credential.clone())).await;
    let mut first = video("http://10.0.0.5:4747/media/t/film.mp4");
    first.start_sec = Some(12.0);
    conn.load(first).await.expect("load");
    {
        let s = mock.state();
        let play = &s.plays[0];
        assert_eq!(
            play.str("Content-Location"),
            Some("http://10.0.0.5:4747/media/t/film.mp4")
        );
        assert_eq!(play.num("Start-Position-Seconds"), Some(12.0));
        assert_eq!(play.str("mediaType"), Some("file"));
        assert_eq!(play.str("protocol"), Some("HTTP/1.1"));
        assert!(
            s.setups[0].num("timingPort").is_some_and(|p| p > 0.0)
                && s.setups[0].str("deviceID").is_some()
        );
        assert!(s.log.iter().any(|l| l.starts_with("RECORD rtsp://")));
    }
    assert!(mock.log_has("POST /rate?value=1.000000"));
    assert!(mock.log_has("PUT /setProperty?actionAtItemEnd"));
    until("playing", || w.is(PlaybackState::Playing)).await;
    // The event channel answered the receiver's updateInfo.
    until("event reply", || {
        mock.state()
            .log
            .iter()
            .any(|l| l.starts_with("event-reply RTSP/1.0 200"))
    })
    .await;
    conn.pause().await.expect("pause");
    until("paused", || w.is(PlaybackState::Paused)).await;
    until("feedback keep-alive", || mock.log_has("POST /feedback")).await;
    // stop() ends the AirPlay session; the next load builds a new verified one.
    conn.stop().await.expect("stop");
    conn.load(video("http://10.0.0.5:4747/media/t/two.mp4"))
        .await
        .expect("load");
    assert_eq!(mock.state().plays.len(), 2);
    conn.close().await;
    until("sockets closed", || mock.open_connections() == 0).await;

    // Credentials the receiver no longer knows are rejected and must be renewed.
    let known = mock.state().paired.clone();
    mock.state().paired.clear();
    rejects(
        driver.connect(r.clone(), Some(credential.clone())),
        ErrorCode::AuthFailed,
    )
    .await;
    // A forged accessory key is caught by the signature check.
    mock.state().paired = known;
    let mut forged = credential.clone();
    if let Some(p) = forged.pairing.as_mut() {
        p.insert("accessoryLtpk".into(), "11".repeat(32));
    }
    rejects(driver.connect(r, Some(forged)), ErrorCode::AuthFailed).await;
}

#[tokio::test(flavor = "local")]
async fn airplay2_transient_pairing_needs_no_code_and_a_refusal_asks_for_one() {
    {
        let mock = Mock::start(MockOptions {
            variant: Variant::Atv,
            transient: true,
            pin: Some("1234".into()),
            ..MockOptions::default()
        });
        let driver = setup();
        let (conn, w) = connect(&driver, &receiver_of(&driver, &mock), None).await;
        conn.load(video("http://10.0.0.5:4747/media/t/film.mp4"))
            .await
            .expect("load");
        until("playing", || w.is(PlaybackState::Playing)).await;
        assert!(mock.state().paired.is_empty());
        conn.close().await;
    }
    let mock = Mock::start(MockOptions {
        variant: Variant::Atv,
        transient: false,
        pin: Some("1234".into()),
        ..MockOptions::default()
    });
    let driver = setup();
    // Announced as transient-capable, but the device insists on PIN pairing.
    let mut txt = mock.txt();
    txt.insert("flags".into(), "0x4".into());
    let r = receiver(draft(
        &driver,
        &service_map(AIRPLAY_TYPE, "TV", mock.port, txt),
    ));
    assert_eq!(r.auth, ReceiverAuth::Pin);
    rejects(driver.connect(r.clone(), None), ErrorCode::AuthRequired).await;
    let flow = driver.begin_pairing(r.clone()).await.expect("pairing");
    let credential = flow.submit("1234".into()).await.expect("paired");
    let (conn, _w) = connect(&driver, &r, Some(credential)).await;
    conn.close().await;
}

#[tokio::test(flavor = "local")]
async fn airplay2_with_a_password_srp_pairing_with_the_password() {
    let mock = Mock::start(MockOptions {
        variant: Variant::Atv,
        password: Some("pw123".into()),
        ..MockOptions::default()
    });
    let driver = setup();
    let r = receiver_of(&driver, &mock);
    assert_eq!(r.auth, ReceiverAuth::Password);
    let password = |p: &str| {
        Some(StoredCredential {
            password: Some(p.into()),
            pairing: None,
        })
    };
    rejects(driver.connect(r.clone(), None), ErrorCode::AuthRequired).await;
    rejects(
        driver.connect(r.clone(), password("nope")),
        ErrorCode::AuthFailed,
    )
    .await;
    let (conn, _w) = connect(&driver, &r, password("pw123")).await;
    conn.load(video("http://10.0.0.5:4747/media/t/film.mp4"))
        .await
        .expect("load");
    assert_eq!(mock.state().plays.len(), 1);
    conn.close().await;
}

#[tokio::test(flavor = "local")]
async fn airplay2_tv_without_play_uses_the_play_queue_hls_as_streaming_events_end_of_item() {
    let mock = Mock::start(MockOptions {
        variant: Variant::Tv,
        pin: Some("5555".into()),
        ..MockOptions::default()
    });
    let driver = setup();
    let r = receiver_of(&driver, &mock);
    let flow = driver.begin_pairing(r.clone()).await.expect("pairing");
    let credential = flow.submit("5555".into()).await.expect("paired");
    let (conn, w) = connect(&driver, &r, Some(credential)).await;
    conn.load(video("http://10.0.0.5:4747/media/t/film.mp4"))
        .await
        .expect("load");
    {
        let s = mock.state();
        let stream = s
            .setups
            .iter()
            .find_map(|d| match d.get("streams") {
                Some(Value::Array(a)) => a.first().and_then(Value::as_dict).cloned(),
                _ => None,
            })
            .expect("a stream setup");
        assert_eq!(stream.str("channelID"), Some("AA:BB:CC:00:11:22-RCS-2"));
        let types: Vec<&str> = s.commands.iter().filter_map(|c| c.str("type")).collect();
        assert_eq!(types, ["insertPlayQueueItem", "setProperty", "setRate"]);
        let item = s.commands[0].dict("item").expect("item");
        assert_eq!(
            item.str("Content-Location"),
            Some("http://10.0.0.5:4747/media/t/film.mp4")
        );
        assert_eq!(item.str("mediaType"), Some("file"));
    }
    until("playing from the event channel", || {
        w.is(PlaybackState::Playing)
    })
    .await;
    conn.pause().await.expect("pause");
    until("paused", || w.is(PlaybackState::Paused)).await;
    mock.end_playback(true);
    until("ended", || w.is(PlaybackState::Ended)).await;
    // The receiver saying so ends an item even when its length was never known.
    let mut clip = video("http://10.0.0.5:4747/media/t/clip.mp4");
    clip.duration_sec = None;
    conn.load(clip).await.expect("load");
    until("clip playing", || w.is(PlaybackState::Playing)).await;
    mock.end_playback(true);
    until("clip ended without a duration", || {
        w.is(PlaybackState::Ended)
    })
    .await;

    conn.load(live_hls("http://10.0.0.5:4747/live/s/index.m3u8"))
        .await
        .expect("load");
    {
        let s = mock.state();
        let last = s
            .commands
            .iter()
            .rev()
            .find(|c| c.str("type") == Some("insertPlayQueueItem"))
            .and_then(|c| c.dict("item"))
            .expect("item");
        assert_eq!(last.str("mediaType"), Some("streaming"));
        assert!(last.get("Start-Position").is_none());
        assert!(last.get("timeToPausePlayback").is_some());
    }
    until("live playing", || w.is(PlaybackState::Playing)).await;
    conn.close().await;
}

// ---- sound-only endpoints -----------------------------------------------------------------------

#[tokio::test(flavor = "local")]
async fn sound_only_speaker_live_pcm_through_raop_volume_receiver_side_end() {
    let (raop, fake) = ts_raop();
    let driver = driver_with(raop, Setup::default());
    let txt = [("am", "AirPort10,115"), ("cn", "0,1"), ("sf", "0x4")];
    let r = receiver(draft(
        &driver,
        &service(RAOP_TYPE, "001122334455@Kitchen", 5000, &txt),
    ));
    let (conn, w) = connect(&driver, &r, None).await;
    assert!(conn.features().pcm);
    rejects(conn.load(video("http://x/y.mp4")), ErrorCode::Unsupported).await;
    let link = conn.open_pcm(44_100, 352).await.expect("pcm");
    assert_eq!(
        (link.sound.sample_rate, link.sound.block_frames),
        (44_100, 352)
    );
    let mut writer = link.sound.writer;
    writer.write(PcmBlock {
        samples: vec![0i16; 704].into(),
        first_frame: 0,
        silent: false,
        captured: MediaTime(0),
    });
    assert_eq!(fake.sessions.borrow()[0].written.take().blocks.len(), 1);
    {
        let targets = fake.targets.borrow();
        let t = &targets[0];
        assert_eq!(
            (t.host.as_str(), t.port, t.name.as_str()),
            ("127.0.0.1", 5000, "Kitchen")
        );
        let want: BTreeMap<String, String> = txt
            .iter()
            .map(|(k, v)| ((*k).into(), (*v).into()))
            .collect();
        assert_eq!(t.txt, want);
        assert_eq!(t.password, None);
    }
    conn.set_volume(0.3).await.expect("volume");
    conn.set_muted(true).await.expect("mute");
    let session = fake.sessions.borrow()[0].clone();
    // The volume at the start, then every change.
    assert_eq!(&session.volumes.borrow()[1..], [0.3, 0.0]);
    session.events.send(RaopClosed {
        by_receiver: true,
        reason: "the speaker was switched off".into(),
    });
    until("closed by the speaker", || !w.closed().is_empty()).await;
    assert!(w.closed()[0].0);

    // Password-protected speakers ask for it before anything is opened.
    let locked = receiver(draft(
        &driver,
        &service(
            RAOP_TYPE,
            "0099AABBCCDD@Den",
            5000,
            &[("am", "AirPort10,115"), ("pw", "true")],
        ),
    ));
    assert_eq!(locked.auth, ReceiverAuth::Password);
    rejects(
        driver.connect(locked.clone(), None),
        ErrorCode::AuthRequired,
    )
    .await;
    let credential = StoredCredential {
        password: Some("x".into()),
        pairing: None,
    };
    let (c2, _w2) = connect(&driver, &locked, Some(credential)).await;
    let _link = c2.open_pcm(44_100, 352).await.expect("pcm");
    assert_eq!(fake.targets.borrow()[1].password.as_deref(), Some("x"));
    c2.close().await;
}

// ---- robustness ------------------------------------------------------------------------------------

#[tokio::test(flavor = "local")]
async fn unreachable_silent_and_garbage_speaking_receivers_fail_cleanly() {
    let driver = setup();
    let ghost = receiver(draft(
        &driver,
        &service(
            AIRPLAY_TYPE,
            "Ghost",
            1,
            &[("deviceid", "0A:0A:0A:0A:0A:0A"), ("features", "0x20F7")],
        ),
    ));
    rejects(driver.connect(ghost.clone(), None), ErrorCode::Unreachable).await;

    for behaviour in ["garbage", "huge-header", "silent", "huge-body"] {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("address").port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                std::thread::spawn(move || {
                    let mut buf = [0u8; 4096];
                    while let Ok(n) = stream.read(&mut buf) {
                        if n == 0 {
                            break;
                        }
                        let answer: Vec<u8> = match behaviour {
                            "garbage" => b"\x00\x01\x02 not http at all\r\n\r\n".to_vec(),
                            "huge-header" => {
                                [&b"HTTP/1.1 200 OK\r\nX: "[..], &[b'a'; 70_000]].concat()
                            }
                            "huge-body" => {
                                b"HTTP/1.1 200 OK\r\nContent-Length: 999999999\r\n\r\n".to_vec()
                            }
                            _ => Vec::new(),
                        };
                        let _ = stream.write_all(&answer);
                    }
                });
            }
        });
        let r = Receiver {
            port,
            ..ghost.clone()
        };
        let started = Instant::now();
        let e = match driver.connect(r, None).await {
            Ok(_) => panic!("{behaviour}: connected"),
            Err(e) => e,
        };
        assert!(
            matches!(e.code, ErrorCode::Closed | ErrorCode::Unreachable),
            "{behaviour}: {e:?}"
        );
        check_sentence(&e);
        assert!(started.elapsed() < Duration::from_secs(9), "{behaviour}");
    }
}

#[tokio::test(flavor = "local")]
async fn probe_reads_info_of_an_airplay2_receiver_and_server_info_of_a_legacy_one() {
    {
        let mock = Mock::start(MockOptions {
            variant: Variant::Atv,
            pin: Some("1".into()),
            ..MockOptions::default()
        });
        let driver = driver_with(
            ts_raop().0,
            Setup {
                probe_port: mock.port,
                ..Setup::default()
            },
        );
        let found = driver.probe("127.0.0.1".into()).await.expect("probe");
        assert_eq!(found.len(), 1);
        let d = &found[0];
        assert_eq!(d.id, "airplay:AABBCC001122");
        assert_eq!(d.name, "Mock TV");
        assert_eq!(d.auth, ReceiverAuth::Pin);
        assert!(d.capabilities.media_video);
        // The probed draft connects like a discovered one.
        let mut r = receiver(d.clone());
        r.source = DiscoverySource::Manual;
        rejects(driver.connect(r, None), ErrorCode::AuthRequired).await;
    }
    {
        let mock = Mock::start(MockOptions::default());
        let driver = driver_with(
            ts_raop().0,
            Setup {
                probe_port: mock.port,
                ..Setup::default()
            },
        );
        let found = driver.probe("127.0.0.1".into()).await.expect("probe");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].auth, ReceiverAuth::None);
        assert_eq!(found[0].kind, ReceiverKind::Computer);
        assert!(mock.log_has("GET /server-info"));
    }
    let driver = driver_with(
        ts_raop().0,
        Setup {
            probe_port: 1,
            ..Setup::default()
        },
    );
    assert_eq!(
        driver.probe("127.0.0.1".into()).await.expect("probe"),
        Vec::new()
    );
}

#[tokio::test(flavor = "local")]
async fn probe_lists_an_apple_tv_3_from_its_first_answer() {
    // What Bluetooth discovery relies on: an Apple TV 3 (AppleTV3,2, 220.68) answers GET /info
    // over RTSP with a binary plist whose features are a 32-bit integer.
    let mock = Mock::start(MockOptions {
        apple_tv3: true,
        device_id: Some("58:55:CA:0F:1E:2D".into()),
        ..MockOptions::default()
    });
    let driver = driver_with(
        ts_raop().0,
        Setup {
            probe_port: mock.port,
            ..Setup::default()
        },
    );
    let found = driver.probe("127.0.0.1".into()).await.expect("probe");
    assert_eq!(found.len(), 1, "{found:?}");
    let d = &found[0];
    assert_eq!(d.id, "airplay:5855CA0F1E2D");
    assert_eq!(d.name, "Apple TV");
    assert_eq!(d.kind, ReceiverKind::Tv);
    assert_eq!(d.model.as_deref(), Some("AppleTV3,2"));
    assert_eq!(d.manufacturer.as_deref(), Some("Apple"));
    assert_eq!(d.auth, ReceiverAuth::None);
    assert!(d.capabilities.media_video && d.capabilities.live_video && d.capabilities.images);
    assert_eq!(d.port, mock.port);
    let txt = &d.meta["airplayTxt"];
    assert!(txt.contains(r#""features":"0x5A7FFFF7,0x0""#), "{txt}");
    assert!(
        txt.contains(r#""srcvers":"220.68""#) && txt.contains(r#""flags":"0x44""#),
        "{txt}"
    );
    assert_eq!(
        mock.state().log,
        ["GET /info"],
        "answered by the first request"
    );
}

#[tokio::test(flavor = "local")]
async fn receivers_that_want_a_fresh_code_every_time_do_not_accept_old_pairings() {
    let mock = Mock::start(MockOptions {
        variant: Variant::Atv,
        pin: Some("2468".into()),
        ..MockOptions::default()
    });
    let driver = setup();
    let mut txt = mock.txt();
    txt.insert("flags".into(), "0x8".into());
    let mut r = receiver(draft(
        &driver,
        &service_map(AIRPLAY_TYPE, "TV", mock.port, txt),
    ));
    r.paired = true;
    let flow = driver.begin_pairing(r.clone()).await.expect("pairing");
    let fresh = flow.submit("2468".into()).await.expect("paired");
    let (conn, _w) = connect(&driver, &r, Some(fresh.clone())).await;
    conn.close().await;
    let mut old = fresh.clone();
    if let Some(p) = old.pairing.as_mut() {
        p.insert("issued".into(), "1".into());
    }
    rejects(
        driver.connect(r.clone(), Some(old)),
        ErrorCode::AuthRequired,
    )
    .await;
    until("connections closed", || mock.open_connections() == 0).await;
    // A dropped flow releases its connection.
    let flow = driver.begin_pairing(r.clone()).await.expect("pairing");
    assert_eq!(mock.open_connections(), 1);
    drop(flow);
    until("pairing connection closed", || mock.open_connections() == 0).await;
    // A flow whose connection is gone asks to start again.
    let flow = driver.begin_pairing(r.clone()).await.expect("pairing");
    mock.drop_all();
    until("pairing connection dropped", || {
        mock.open_connections() == 0
    })
    .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    rejects(flow.submit("2468".into()), ErrorCode::Rejected).await;
    // dispose() ends the flows that wait for a code.
    let _flow = driver.begin_pairing(r).await.expect("pairing");
    assert_eq!(mock.open_connections(), 1);
    driver.dispose();
    until("disposed", || mock.open_connections() == 0).await;
}

#[tokio::test(flavor = "local")]
async fn a_pairing_revoked_between_two_items_ends_the_connection_so_the_session_can_ask_again() {
    let mock = Mock::start(MockOptions {
        variant: Variant::Atv,
        pin: Some("9999".into()),
        ..MockOptions::default()
    });
    let driver = setup();
    let r = receiver_of(&driver, &mock);
    let flow = driver.begin_pairing(r.clone()).await.expect("pairing");
    let credential = flow.submit("9999".into()).await.expect("paired");
    let (conn, w) = connect(&driver, &r, Some(credential.clone())).await;
    conn.load(video("http://10.0.0.5:4747/media/t/a.mp4"))
        .await
        .expect("load");
    conn.stop().await.expect("stop");
    mock.state().paired.clear();
    rejects(
        conn.load(video("http://10.0.0.5:4747/media/t/b.mp4")),
        ErrorCode::Closed,
    )
    .await;
    until("closed", || !w.closed().is_empty()).await;
    assert_eq!(w.closed().iter().map(|c| c.0).collect::<Vec<_>>(), [false]);
    rejects(driver.connect(r, Some(credential)), ErrorCode::AuthFailed).await;
}

#[tokio::test(flavor = "local")]
async fn legacy_stop_while_play_is_unanswered_stops_the_item_the_receiver_then_starts() {
    let mock = Mock::start(MockOptions {
        play_delay_ms: 300,
        ..MockOptions::default()
    });
    let driver = setup();
    let (conn, w) = connect(&driver, &receiver_of(&driver, &mock), None).await;
    let loading = {
        let conn = conn.clone();
        tokio::task::spawn_local(async move {
            conn.load(video("http://10.0.0.5:4747/media/t/a.mp4")).await
        })
    };
    until("/play received", || mock.state().plays.len() == 1).await;
    conn.stop().await.expect("stop");
    let outcome = loading.await.expect("joined");
    assert_eq!(outcome.err().map(|e| e.code), Some(ErrorCode::Cancelled));
    // The receiver logs a request before it acts on it, so its state follows a moment later.
    until("POST /stop after the late /play answer", || {
        mock.log_has("POST /stop") && mock.state().phase == Phase::Idle
    })
    .await;
    assert_eq!(w.last().map(|s| s.state), Some(PlaybackState::Idle));
    conn.close().await;
}

#[tokio::test(flavor = "local")]
async fn legacy_the_load_deadline_passing_while_play_is_unanswered_stops_the_item_too() {
    let mock = Mock::start(MockOptions {
        play_delay_ms: 500,
        ..MockOptions::default()
    });
    let driver = driver_with(
        ts_raop().0,
        Setup {
            load_ms: 250,
            ..Setup::default()
        },
    );
    let (conn, _w) = connect(&driver, &receiver_of(&driver, &mock), None).await;
    rejects(
        conn.load(video("http://10.0.0.5:4747/media/t/a.mp4")),
        ErrorCode::Unreachable,
    )
    .await;
    // The receiver logs a request before it acts on it, so its state follows a moment later.
    until("POST /stop after the late /play answer", || {
        mock.log_has("POST /stop") && mock.state().phase == Phase::Idle
    })
    .await;
    conn.close().await;
}

#[tokio::test(flavor = "local")]
async fn legacy_a_newer_load_is_not_stopped_by_the_late_answer_to_the_one_it_replaced() {
    let mock = Mock::start(MockOptions {
        play_delay_ms: 200,
        ..MockOptions::default()
    });
    let driver = setup();
    let (conn, w) = connect(&driver, &receiver_of(&driver, &mock), None).await;
    let first = {
        let conn = conn.clone();
        tokio::task::spawn_local(async move {
            conn.load(video("http://10.0.0.5:4747/media/t/a.mp4")).await
        })
    };
    until("first /play received", || mock.state().plays.len() == 1).await;
    conn.load(video("http://10.0.0.5:4747/media/t/b.mp4"))
        .await
        .expect("load");
    let _ = first.await;
    until("second item playing", || w.is(PlaybackState::Playing)).await;
    assert!(!mock.log_has("POST /stop"));
    conn.close().await;
}

#[tokio::test(flavor = "local")]
async fn load_gives_up_within_its_deadline_and_nothing_of_it_lingers() {
    let mock = Mock::start(MockOptions {
        hang_play: true,
        ..MockOptions::default()
    });
    let driver = driver_with(
        ts_raop().0,
        Setup {
            load_ms: 300,
            ..Setup::default()
        },
    );
    let (conn, w) = connect(&driver, &receiver_of(&driver, &mock), None).await;
    let started = Instant::now();
    rejects(
        conn.load(video("http://10.0.0.5:4747/media/t/a.mp4")),
        ErrorCode::Unreachable,
    )
    .await;
    assert!(started.elapsed() < Duration::from_secs(2));
    // Nothing reports for the abandoned item afterwards.
    let seen = w.states().len();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(w.states().len(), seen);
    conn.close().await;
}

#[tokio::test(flavor = "local")]
async fn kodi_volume_and_sender_id() {
    let mock = Mock::start(MockOptions::default());
    let (base, store, _) = fake_deps();
    let options = AirplayOptions {
        timings: timings(8000),
        ..AirplayOptions::default()
    };
    let driver = AirplayDriver::with_options(
        AirplayDeps {
            base,
            raop: ts_raop().0,
        },
        options,
    );
    let sender = driver.sender_info();
    let id = sender.device_id.clone();
    assert_eq!(id.len(), 17);
    // Locally administered and unicast.
    let first = u8::from_str_radix(&id[..2], 16).expect("hex");
    assert_eq!(first & 0x03, 0x02);
    assert_eq!(driver.sender_info().device_id, id, "kept");
    use farscreen_core::Store as _;
    assert_eq!(
        store
            .value("airplay.senderId")
            .and_then(|v| v.as_str().map(str::to_owned)),
        Some(id)
    );
    let (conn, _w) = connect(&driver, &receiver_of(&driver, &mock), None).await;
    conn.set_volume(2.0).await.expect("volume");
    assert_eq!(mock.state().volume, Some(1.0));
    rejects(conn.set_muted(true), ErrorCode::Unsupported).await;
    conn.close().await;
    let _ = Dict::new();
}

// ---- teardown and the mirroring seam -------------------------------------------------------------

#[tokio::test(flavor = "local")]
async fn dropping_a_legacy_connection_closes_its_sockets() {
    let mock = Mock::start(MockOptions::default());
    let driver = setup();
    let (conn, w) = connect(&driver, &receiver_of(&driver, &mock), None).await;
    conn.load(video("http://10.0.0.5:4747/media/t/film.mp4"))
        .await
        .expect("load");
    until("playing", || w.is(PlaybackState::Playing)).await;
    assert_eq!(mock.open_connections(), 2, "control and event connection");
    drop(conn);
    drop(w);
    until("sockets closed", || mock.open_connections() == 0).await;
}

#[tokio::test(flavor = "local")]
async fn dropping_an_airplay2_connection_closes_its_session_and_sockets() {
    let mock = Mock::start(MockOptions {
        variant: Variant::Atv,
        transient: true,
        ..MockOptions::default()
    });
    let driver = setup();
    let (conn, w) = connect(&driver, &receiver_of(&driver, &mock), None).await;
    conn.load(video("http://10.0.0.5:4747/media/t/film.mp4"))
        .await
        .expect("load");
    until("playing", || w.is(PlaybackState::Playing)).await;
    drop(conn);
    drop(w);
    until("sockets closed", || mock.open_connections() == 0).await;
    let feedback = mock.log_count("POST /feedback");
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(
        mock.log_count("POST /feedback"),
        feedback,
        "no keep-alive after the drop"
    );
}

#[tokio::test(flavor = "local")]
async fn a_failed_mirroring_attempt_offers_hls_for_a_while() {
    // This mock has no mirroring data port: the attempt fails, which counts against the receiver.
    // tests/mirror.rs covers a working session and a refusal by a mirroring receiver.
    let mock = Mock::start(MockOptions {
        variant: Variant::Atv,
        transient: true,
        ..MockOptions::default()
    });
    let driver = driver_with(
        ts_raop().0,
        Setup {
            mirroring: true,
            ..Setup::default()
        },
    );
    let r = receiver_of(&driver, &mock);
    let both = Want {
        video: true,
        audio: true,
    };
    assert_eq!(
        driver.live_formats(&r, both)[0],
        LiveFormat::AirplayMirror { audio: true }
    );
    let (conn, _w) = connect(&driver, &r, None).await;
    let want = MirrorFormat {
        width: 1920,
        height: 1080,
        fps: 30,
        max_video_kbps: 8000,
    };
    rejects(conn.open_mirror(want, true), ErrorCode::Rejected).await;
    assert_eq!(
        driver.live_formats(&r, both)[0],
        hls(LiveContainer::MpegTs, true, true)
    );
    conn.close().await;
}
