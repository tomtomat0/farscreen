//! Screen mirroring against the mock receiver (`mirror_mock`): FairPlay, SETUP order, both picture
//! ciphers, NTP and PTP times, heartbeat, /feedback, TEARDOWN, losses and sound. Ported from
//! `test/airplay/mirror.test.ts`; its pure cases are unit tests in `src/mirror`.

mod mirror_mock;

use farscreen_airplay::ap2::SenderInfo;
use farscreen_airplay::mirroring::{self, MirrorError, MirrorStart};
use farscreen_airplay::pairing::encrypt_control;
use farscreen_airplay::plist::{Dict, Value};
use farscreen_airplay::wire::Wire;
use farscreen_airplay::{AirplayDeps, AirplayDriver, AirplayOptions};
use farscreen_core::testing::{FakeRaop, fake_deps};
use farscreen_core::{
    ConnectionEvent, EncodedPicture, H264Config, LiveFormat, MediaTime, MirrorEvent, MirrorFormat,
    MirrorLink, PcmBlock, PcmWriter, ReceiverDriver, Want,
};
use farscreen_crypto::system_random;
use farscreen_model::{DiscoverySource, ErrorCode, LatencyClass, Receiver};
use mirror_mock::{MirrorMock, MockOptions, timestamp_ms};
use std::cell::RefCell;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const SPS: &[u8] = &[
    0x67, 0x64, 0x00, 0x2a, 0xac, 0xd9, 0x40, 0x78, 0x02, 0x27, 0xe5, 0xc0, 0x5a, 0x80, 0x80, 0x80,
    0xa0, 0x00, 0x00, 0x03, 0x00, 0x20, 0x00, 0x00, 0x07, 0x81, 0xe3, 0x06, 0x32, 0xc0,
];
const PPS: &[u8] = &[0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0];
const WANT: MirrorFormat = MirrorFormat {
    width: 1920,
    height: 1080,
    fps: 30,
    max_video_kbps: 6000,
};
/// Tones stay at amplitude 0.001 or less (ARCHITECTURE, section 9).
const LEFT: f64 = 30.0;
const RIGHT: f64 = 20.0;

// ---- helpers ------------------------------------------------------------------------------------

fn unix_ms() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
        * 1000.0
}

/// The clock of the contract as tests make it: any steady clock does, the sender learns it.
fn media_now() -> MediaTime {
    static START: OnceLock<Instant> = OnceLock::new();
    let start = *START.get_or_init(Instant::now);
    MediaTime(1_000_000_000 + (start.elapsed().as_nanos() / 100) as i64)
}

fn config() -> Arc<H264Config> {
    Arc::new(H264Config {
        sps: SPS.to_vec().into(),
        pps: PPS.to_vec().into(),
        width: 1280,
        height: 720,
    })
}

/// Bytes without zeros, so that no start code can appear inside a unit.
fn filler(n: usize) -> Vec<u8> {
    let mut b = vec![0u8; n];
    system_random(&mut b);
    b.iter().map(|x| x | 1).collect()
}

/// One picture: an SEI, then one slice of `size` bytes (IDR or not), Annex B.
fn picture(key: bool, size: usize) -> EncodedPicture {
    let mut annex_b = vec![0, 0, 0, 1, 0x06];
    annex_b.extend(filler(9));
    annex_b.extend_from_slice(&[0, 0, 0, 1, if key { 0x65 } else { 0x41 }]);
    annex_b.extend(filler(size - 1));
    let now = media_now();
    EncodedPicture {
        annex_b: annex_b.into(),
        config: config(),
        key,
        captured: now,
        encoded: now,
    }
}

/// A short stream: a key picture, then pictures of odd sizes (AES-CTR continuity).
fn stream(link: &mut MirrorLink, count: usize) {
    for i in 0..count {
        link.video.write(picture(i % 6 == 0, 1000 + i * 37));
    }
}

async fn until(what: &str, ms: u64, ok: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_millis(ms);
    while !ok() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

type Lost = Rc<RefCell<Vec<(bool, String)>>>;

struct Opened {
    link: MirrorLink,
    wire: Rc<Wire>,
    lost: Lost,
}

#[derive(Default, Clone, Copy)]
struct Extra {
    audio: bool,
    ntp: bool,
}

async fn try_open(mock: &MirrorMock, extra: Extra) -> Result<Opened, MirrorError> {
    let limit = Duration::from_secs(2);
    let wire = Wire::connect(mock.host(), mock.port, "Mock", limit)
        .await
        .expect("connect");
    let secret = mock.options().secret.clone();
    if let Some(secret) = &secret {
        encrypt_control(&wire, secret).expect("encrypt");
    }
    let lost: Lost = Rc::default();
    let seen = lost.clone();
    let start = MirrorStart {
        control: wire.clone(),
        secret,
        host: mock.host().into(),
        port: mock.port,
        name: "Mock".into(),
        features: mock.features(),
        source_version: Some("770.8.1".into()),
        sender: SenderInfo {
            device_id: "02:11:22:33:44:55".into(),
            name: "Desk PC".into(),
        },
        want: WANT,
        audio: extra.audio,
        ntp_timing: extra.ntp,
        request_timeout: limit,
        random: system_random,
        on_lost: Rc::new(move |by, reason| seen.borrow_mut().push((by, reason))),
    };
    let link = mirroring::open(start).await?;
    Ok(Opened { link, wire, lost })
}

async fn open_on(mock: &MirrorMock, extra: Extra) -> Opened {
    match try_open(mock, extra).await {
        Ok(o) => o,
        Err(e) => panic!("open: {e:?}"),
    }
}

fn streams(dict: &Dict) -> Vec<Dict> {
    match dict.get("streams") {
        Some(Value::Array(s)) => s.iter().filter_map(Value::as_dict).cloned().collect(),
        _ => Vec::new(),
    }
}

fn integer(dict: &Dict, key: &str) -> Option<i128> {
    match dict.get(key) {
        Some(Value::Integer(n)) => Some(*n),
        _ => None,
    }
}

// ---- pictures -----------------------------------------------------------------------------------

#[tokio::test(flavor = "local")]
async fn plaintext_receiver_with_fairplay_aes_ctr_ntp_heartbeat_teardown() {
    let mock = MirrorMock::start(MockOptions::default());
    let Opened {
        mut link,
        wire,
        lost,
    } = open_on(&mock, Extra::default()).await;
    assert_eq!(link.format, WANT);
    assert!(link.sound.is_none());
    {
        let s = mock.state();
        // FairPlay ran and the receiver recovered the key from the ekey (no shk in the clear).
        assert!(s.fair_play_key.is_some());
        let fp: Vec<_> = s.requests.iter().filter(|r| r.uri == "/fp-setup").collect();
        assert_eq!(fp.len(), 2);
        assert!(
            fp.iter()
                .all(|r| r.headers.get("x-apple-et").map(String::as_str) == Some("32"))
        );
        let (_, control) = &s.setups[0];
        assert_eq!(control.bool("isScreenMirroringSession"), Some(true));
        assert_eq!(control.str("timingProtocol"), Some("NTP"));
        assert_eq!(integer(control, "et"), Some(32));
        assert_eq!(control.data("ekey").map(<[u8]>::len), Some(72));
        assert_eq!(streams(&s.setups[1].1)[0].num("type"), Some(96.0));
        let (uri, video) = &s.setups[2];
        let vs = &streams(video)[0];
        assert_eq!(vs.num("type"), Some(110.0));
        assert!(vs.get("shk").is_none());
        let id = integer(vs, "streamConnectionID").expect("an integer id");
        assert!(uri.ends_with(&format!("/{id}")), "{uri}");
        assert_eq!(integer(vs, "latencyMs"), Some(150));
        // RECORD before the media streams (plain control).
        let order: Vec<_> = s
            .requests
            .iter()
            .map(|r| r.method.as_str())
            .filter(|m| *m == "SETUP" || *m == "RECORD")
            .collect();
        assert_eq!(order, ["SETUP", "RECORD", "SETUP", "SETUP"]);
        assert!(
            s.requests
                .iter()
                .all(|r| r.headers.get("user-agent").map(String::as_str) == Some("AirPlay/935.7.1"))
        );
    }
    // The sender answers the receiver's NTP request: the origin is our transmit time.
    until("timing reply", 4000, || {
        !mock.state().timing_replies.is_empty()
    })
    .await;
    {
        let s = mock.state();
        let reply = &s.timing_replies[0];
        assert_eq!(reply[1], 0xd3);
        assert_eq!(reply[8..12], 0x1234_5678u32.to_be_bytes());
    }

    // A picture before any key frame is dropped and a key frame asked for.
    link.video.write(picture(false, 500));
    let mut asked = false;
    for _ in 0..100 {
        if let Some(MirrorEvent::KeyFrameWanted) = link.events.try_recv() {
            asked = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(asked, "a key frame was asked for");
    stream(&mut link, 12);
    until("pictures", 4000, || mock.state().pictures.len() == 12).await;
    let now = unix_ms();
    {
        let s = mock.state();
        assert!(s.errors.is_empty(), "{:?}", s.errors);
        assert_eq!(s.codecs.len(), 1);
        assert_eq!(
            (s.codecs[0].sps.as_slice(), s.codecs[0].pps.as_slice()),
            (SPS, PPS)
        );
        assert_eq!((s.codecs[0].width, s.codecs[0].height), (1280.0, 720.0));
        let keys: Vec<bool> = s.pictures.iter().map(|p| p.key).collect();
        let expected: Vec<bool> = (0..12).map(|i| i % 6 == 0).collect();
        assert_eq!(keys, expected);
        assert_eq!(s.pictures[0].nal_types, [6, 5]);
        assert_eq!(s.pictures[1].nal_types, [6, 1]);
        // NTP: Unix time a little ahead of capture, increasing, no time line.
        let ts: Vec<u64> = s.pictures.iter().map(|p| p.timestamp).collect();
        assert!(ts.windows(2).all(|w| w[1] > w[0]));
        let lead = timestamp_ms(ts[0]) - now;
        assert!(lead > 50.0 && lead < 200.0, "lead {lead}");
        assert!(s.pictures.iter().all(|p| p.timeline == 0));
    }
    until("heartbeat and feedback", 3000, || {
        let s = mock.state();
        s.heartbeats >= 1 && s.feedbacks >= 1
    })
    .await;
    link.sink.close().await;
    assert_eq!(mock.state().teardowns, 1);
    link.sink.close().await;
    assert_eq!(mock.state().teardowns, 1, "close can be called again");
    assert!(lost.borrow().is_empty());
    wire.close("done");
}

#[tokio::test(flavor = "local")]
async fn coreutils_receiver_chacha_pictures_ptp_time_line_shk_in_the_descriptor() {
    let mut secret = vec![0u8; 64];
    system_random(&mut secret);
    let mock = MirrorMock::start(MockOptions {
        secret: Some(secret),
        ptp: true,
        ..MockOptions::default()
    });
    let Opened { mut link, wire, .. } = open_on(&mock, Extra::default()).await;
    {
        let s = mock.state();
        let control = &s.setups[0].1;
        assert_eq!(control.str("timingProtocol"), Some("PTP"));
        assert!(control.dict("timingPeerInfo").is_some());
        // CoreUtils: no FairPlay fields at the root; the key travels in the (encrypted) descriptor.
        assert!(control.get("ekey").is_none());
        let vs = &streams(&s.setups[2].1)[0];
        assert_eq!(vs.data("shk").map(<[u8]>::len), Some(16));
    }
    stream(&mut link, 6);
    until("pictures", 4000, || mock.state().pictures.len() == 6).await;
    {
        let s = mock.state();
        assert!(s.errors.is_empty(), "{:?}", s.errors);
        assert!(s.pictures.iter().all(|p| p.timeline == mock.clock_id()));
        // The receiver's time line: its clock (ms + 1e6 in the mock) plus the lead.
        let due = timestamp_ms(s.pictures[0].timestamp) - mock.remote_now_ms();
        assert!(due > 0.0 && due < 400.0, "due in {due} ms");
    }
    // A newer time line from the event channel is used for the next pictures.
    mock.announce_timeline(0x99);
    tokio::time::sleep(Duration::from_millis(100)).await;
    link.video.write(picture(true, 800));
    until("picture on the new time line", 4000, || {
        mock.state().pictures.len() == 7
    })
    .await;
    assert_eq!(mock.state().pictures[6].timeline, 0x99);
    link.sink.close().await;
    wire.close("done");
}

#[tokio::test(flavor = "local")]
async fn media_first_receivers_get_the_session_root_with_the_audio_setup() {
    let mock = MirrorMock::start(MockOptions {
        refuse_control_setup: Some(455),
        ..MockOptions::default()
    });
    let Opened { mut link, wire, .. } = open_on(&mock, Extra::default()).await;
    {
        let s = mock.state();
        let refused = &s.setups[0].1;
        assert!(refused.get("streams").is_none());
        let audio = &s.setups[1].1;
        assert!(audio.get("sessionUUID").is_some() && audio.data("ekey").is_some());
        assert_eq!(streams(&s.setups[2].1)[0].num("type"), Some(110.0));
    }
    stream(&mut link, 3);
    until("pictures", 4000, || mock.state().pictures.len() == 3).await;
    assert!(mock.state().errors.is_empty(), "{:?}", mock.state().errors);
    link.sink.close().await;
    wire.close("done");
}

#[tokio::test(flavor = "local")]
async fn a_receiver_without_a_ptp_clock_makes_the_sender_fall_back_to_ntp() {
    let mut secret = vec![0u8; 32];
    system_random(&mut secret);
    let mock = MirrorMock::start(MockOptions {
        secret: Some(secret),
        ptp: false,
        ..MockOptions::default()
    });
    match try_open(&mock, Extra::default()).await {
        Err(MirrorError::PtpUnavailable(e)) => {
            assert_eq!(e.code, ErrorCode::Rejected);
            assert!(
                e.message.contains("did not share its clock"),
                "{}",
                e.message
            );
        }
        Err(e) => panic!("expected PtpUnavailable, got {e:?}"),
        Ok(_) => panic!("expected PtpUnavailable"),
    }
    // The session it had started is released.
    assert_eq!(mock.state().teardowns, 1);
    let Opened { mut link, wire, .. } = open_on(
        &mock,
        Extra {
            ntp: true,
            ..Extra::default()
        },
    )
    .await;
    {
        let s = mock.state();
        let n = s.setups.len();
        assert_eq!(s.setups[n - 3].1.str("timingProtocol"), Some("NTP"));
    }
    stream(&mut link, 2);
    until("pictures", 4000, || mock.state().pictures.len() == 2).await;
    link.sink.close().await;
    wire.close("done");
}

#[tokio::test(flavor = "local")]
async fn the_receiver_ending_mirroring_is_a_receiver_teardown_a_broken_connection_is_not() {
    let mock = MirrorMock::start(MockOptions::default());
    let mut a = open_on(&mock, Extra::default()).await;
    stream(&mut a.link, 1);
    until("picture", 4000, || mock.state().pictures.len() == 1).await;
    mock.end_mirroring();
    until("loss", 4000, || a.lost.borrow().len() == 1).await;
    assert!(a.lost.borrow()[0].0, "{:?}", a.lost.borrow());
    // A lost session sends no TEARDOWN and its close does nothing more.
    a.link.sink.close().await;
    assert_eq!(mock.state().teardowns, 0);
    a.wire.close("done");

    let fresh = MirrorMock::start(MockOptions::default());
    let mut b = open_on(&fresh, Extra::default()).await;
    b.link.video.write(picture(true, 100));
    until("second picture", 4000, || fresh.state().pictures.len() == 1).await;
    fresh.break_data();
    until("loss", 4000, || b.lost.borrow().len() == 1).await;
    assert!(!b.lost.borrow()[0].0, "{:?}", b.lost.borrow());
    b.wire.close("done");
}

/// A 0xd2 timing request as receivers send it.
fn timing_request(seq: u16) -> [u8; 32] {
    let mut request = [0u8; 32];
    request[..2].copy_from_slice(&[0x80, 0xd2]);
    request[2..4].copy_from_slice(&seq.to_be_bytes());
    request[24..28].copy_from_slice(&0x1234_5678u32.to_be_bytes());
    request
}

async fn reply_to(socket: &tokio::net::UdpSocket, request: &[u8], to: SocketAddr) -> bool {
    socket.send_to(request, to).await.expect("send");
    let mut buf = [0u8; 256];
    let wait = Duration::from_millis(1500);
    match tokio::time::timeout(wait, socket.recv_from(&mut buf)).await {
        Ok(Ok((n, _))) => n == 32 && buf[1] == 0xd3,
        _ => false,
    }
}

// Not in mirror.test.ts. Windows reports a datagram larger than the buffer as an error
// (WSAEMSGSIZE): the timing port must go on answering after one, or an NTP receiver holds the
// first picture for good.
#[tokio::test(flavor = "local")]
async fn the_timing_port_goes_on_answering_after_an_oversized_datagram() {
    let mock = MirrorMock::start(MockOptions::default());
    let Opened { link, wire, .. } = open_on(&mock, Extra::default()).await;
    let port = mock.state().setups[0]
        .1
        .num("timingPort")
        .expect("timingPort") as u16;
    let to = SocketAddr::from(([127, 0, 0, 1], port));
    let socket = tokio::net::UdpSocket::bind("127.0.0.1:0")
        .await
        .expect("bind");
    assert!(reply_to(&socket, &timing_request(1), to).await, "a reply");
    socket.send_to(&[0x80; 600], to).await.expect("send");
    assert!(
        reply_to(&socket, &timing_request(2), to).await,
        "still a reply after an oversized datagram"
    );
    link.sink.close().await;
    wire.close("done");
}

// ---- driver -------------------------------------------------------------------------------------

fn receiver_of(draft: farscreen_core::ReceiverDraft) -> Receiver {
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
        source: DiscoverySource::Manual,
        online: true,
        last_seen: 0,
        pinned: None,
        meta: draft.meta,
    }
}

#[tokio::test(flavor = "local")]
async fn driver_mirrors_a_probed_receiver_and_offers_hls_after_a_refusal() {
    let mock = MirrorMock::start(MockOptions::default());
    let (base, _, _) = fake_deps();
    let options = AirplayOptions {
        probe_port: mock.port,
        ..AirplayOptions::default()
    };
    assert!(options.mirroring, "mirroring is offered by default now");
    let deps = AirplayDeps {
        base,
        raop: FakeRaop::new(),
    };
    let driver = AirplayDriver::with_options(deps, options);
    let drafts = driver.probe(mock.host().into()).await.expect("probe");
    let draft = drafts.into_iter().next().expect("a draft");
    assert_eq!(draft.capabilities.live_latency, LatencyClass::Realtime);
    let receiver = receiver_of(draft);
    let video = Want {
        video: true,
        audio: false,
    };
    assert_eq!(
        driver.live_formats(&receiver, video)[0],
        LiveFormat::AirplayMirror { audio: false }
    );
    let opened = driver
        .connect(receiver.clone(), None)
        .await
        .expect("connect");
    let (conn, mut events) = (opened.handle, opened.events);
    assert!(conn.features().mirror);
    let want = MirrorFormat {
        width: 1280,
        height: 720,
        ..WANT
    };
    let mut link = conn.open_mirror(want, false).await.expect("mirror");
    stream(&mut link, 6);
    until("pictures", 4000, || mock.state().pictures.len() == 6).await;
    assert!(mock.state().errors.is_empty(), "{:?}", mock.state().errors);
    link.sink.close().await;
    assert_eq!(mock.state().teardowns, 1);
    // The connection stays usable: mirror again.
    let mut again = conn.open_mirror(WANT, false).await.expect("mirror again");
    stream(&mut again, 1);
    until("picture of the second session", 4000, || {
        mock.state().pictures.len() == 7
    })
    .await;
    conn.close().await;
    assert_eq!(mock.state().teardowns, 2);
    let mut closed = Vec::new();
    while let Some(e) = events.try_recv() {
        if let ConnectionEvent::Closed {
            by_receiver,
            reason,
        } = e
        {
            closed.push((by_receiver, reason));
        }
    }
    assert_eq!(closed, [(false, "closed".to_owned())]);

    // A receiver that refuses mirroring: the error surfaces and HLS is offered from then on.
    mock.refuse_control_setup(500);
    let conn2 = driver
        .connect(receiver.clone(), None)
        .await
        .expect("connect");
    match conn2.handle.open_mirror(WANT, false).await {
        Err(e) => assert_eq!(e.code, ErrorCode::Rejected, "{e:?}"),
        Ok(_) => panic!("mirroring should be refused"),
    }
    conn2.handle.close().await;
    assert!(matches!(
        driver.live_formats(&receiver, video)[0],
        LiveFormat::Hls { .. }
    ));
}

// ---- sound --------------------------------------------------------------------------------------

/// A quiet tone on both channels, s16 stereo, starting at sample `from`.
fn tone(frames: usize, from: usize) -> Vec<i16> {
    let mut out = Vec::with_capacity(frames * 2);
    for i in 0..frames {
        let t = (from + i) as f64 / 44100.0;
        out.push((f64::sin(2.0 * std::f64::consts::PI * 440.0 * t) * LEFT).round() as i16);
        out.push((f64::sin(2.0 * std::f64::consts::PI * 660.0 * t) * RIGHT).round() as i16);
    }
    out
}

fn tone_bytes(frames: usize, from: usize) -> Vec<u8> {
    tone(frames, from)
        .iter()
        .flat_map(|s| s.to_le_bytes())
        .collect()
}

fn block(from: usize) -> PcmBlock {
    PcmBlock {
        samples: tone(352, from).into(),
        first_frame: from as u64,
        silent: false,
        captured: media_now(),
    }
}

/// Feeds `blocks` blocks of 352 frames in real time from a thread of its own, as a capture does
/// (a block once its last sample is in); returns the writer, the Unix ms of each write and when
/// the first sample was due.
async fn feed_tone(
    mut writer: Box<dyn PcmWriter>,
    blocks: usize,
    from: usize,
) -> (Box<dyn PcmWriter>, Vec<f64>, Instant) {
    tokio::task::spawn_blocking(move || {
        let start = Instant::now();
        let mut written = Vec::new();
        for i in 0..blocks {
            let due = start + Duration::from_secs_f64((i + 1) as f64 * 352.0 / 44100.0);
            while Instant::now() < due {
                std::thread::yield_now();
            }
            writer.write(block(from + i * 352));
            written.push(unix_ms());
        }
        (writer, written, start)
    })
    .await
    .expect("feeder")
}

#[tokio::test(flavor = "local")]
async fn sound_fairplay_receiver_alac_in_aes_cbc_sync_lines_sound_up_with_the_picture() {
    let mock = MirrorMock::start(MockOptions::default());
    let audio = Extra {
        audio: true,
        ..Extra::default()
    };
    let Opened { mut link, wire, .. } = open_on(&mock, audio).await;
    let mut writer = link.sound.take().expect("sound").writer;
    {
        let s = mock.state();
        let d = &streams(&s.setups[1].1)[0];
        let values = ["type", "ct", "spf", "sr", "audioFormat", "latencyMax"].map(|k| d.num(k));
        let expected = [96.0, 2.0, 352.0, 44100.0, 262_144.0, 6615.0].map(Some);
        assert_eq!(values, expected);
        assert_eq!(d.bool("usingScreen"), Some(true));
        assert!(d.get("shk").is_none());
    }
    // Nothing before the first picture.
    (writer, _, _) = feed_tone(writer, 2, 0).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(mock.state().audio.is_empty());
    stream(&mut link, 1);
    until("picture", 4000, || mock.state().pictures.len() == 1).await;
    let (written, fed);
    (writer, written, fed) = feed_tone(writer, 40, 352 * 2).await;
    until("sound packets", 4000, || mock.state().audio.len() == 40).await;
    let first_rtp = {
        let s = mock.state();
        assert!(s.errors.is_empty(), "{:?}", s.errors);
        // Lossless: what the receiver decodes is exactly the tone.
        let pcm: Vec<u8> = s.audio.iter().flat_map(|a| a.pcm.clone()).collect();
        assert_eq!(pcm, tone_bytes(40 * 352, 352 * 2));
        let seqs: Vec<u16> = s.audio.iter().map(|a| a.seq).collect();
        assert_eq!(seqs, (1..=40).collect::<Vec<u16>>());
        let rtps: Vec<u32> = s.audio.iter().map(|a| a.rtp).collect();
        assert_eq!(rtps, (0..40).map(|i| 352 + i * 352).collect::<Vec<u32>>());
        // The first sync packet (0x90) comes before the sound and maps its first sample.
        let sync = &s.syncs[0];
        assert!(sync.first);
        assert_eq!(sync.kind, 0xd4);
        assert_eq!(sync.rtp_now.wrapping_sub(sync.playhead), 6615);
        s.audio[0].rtp
    };
    // A sample sounds when a picture captured at the same moment shows: capture + 150 ms.
    let captured_first = written[0] - 352.0 * 1000.0 / 44100.0;
    let plays = mock.audio_play_ms(first_rtp).expect("an NTP sync");
    let after = plays - captured_first;
    assert!(
        (after - 150.0).abs() < 15.0,
        "sound plays {after} ms after capture"
    );
    // A/V: a picture and the last sample of a sound block captured at the same moment are due at
    // the same time on the receiver. The block counts its samples as a capture does, by the
    // time gone by: a later block with the next index would be sound captured earlier.
    let at = unix_ms();
    let index = 352 * 2 + (fed.elapsed().as_secs_f64() * 44100.0) as usize - 352;
    link.video.write(picture(false, 300));
    writer.write(block(index));
    until("picture and sound of one moment", 4000, || {
        let s = mock.state();
        s.pictures.len() == 2 && s.audio.len() == 41
    })
    .await;
    let (shows, last_rtp) = {
        let s = mock.state();
        (timestamp_ms(s.pictures[1].timestamp), s.audio[40].rtp)
    };
    let sounds = mock.audio_play_ms(last_rtp + 352).expect("sync");
    assert!(
        (shows - sounds).abs() < 15.0,
        "picture due {} ms, sound {} ms after capture",
        shows - at,
        sounds - at
    );
    // Retransmission: the receiver asks for packets 3 to 5 and gets the same datagrams back.
    mock.request_resend(3, 3);
    until("retransmissions", 4000, || mock.state().resent.len() == 3).await;
    {
        let s = mock.state();
        let seqs: Vec<u16> = s
            .resent
            .iter()
            .map(|p| u16::from_be_bytes([p[2], p[3]]))
            .collect();
        assert_eq!(seqs, [3, 4, 5]);
    }
    // One that is gone is answered as gone.
    mock.request_resend(900, 1);
    until("gone", 4000, || !mock.state().resend_gone.is_empty()).await;
    assert_eq!(mock.state().resend_gone, [900]);
    until("periodic sync", 2500, || mock.state().syncs.len() >= 2).await;
    assert!(!mock.state().syncs[1].first);
    link.sink.close().await;
    wire.close("done");
}

#[tokio::test(flavor = "local")]
async fn sound_coreutils_receiver_chacha_with_the_descriptor_key_ptp_sync_on_the_time_line() {
    let mut secret = vec![0u8; 64];
    system_random(&mut secret);
    let mock = MirrorMock::start(MockOptions {
        secret: Some(secret),
        ptp: true,
        ..MockOptions::default()
    });
    let audio = Extra {
        audio: true,
        ..Extra::default()
    };
    let Opened { mut link, wire, .. } = open_on(&mock, audio).await;
    let writer = link.sound.take().expect("sound").writer;
    let shk = mock
        .state()
        .audio_setup
        .as_ref()
        .and_then(|d| d.data("shk").map(<[u8]>::len));
    assert_eq!(shk, Some(32));
    stream(&mut link, 1);
    until("picture", 4000, || mock.state().pictures.len() == 1).await;
    let _ = feed_tone(writer, 10, 0).await;
    until("sound packets", 4000, || mock.state().audio.len() == 10).await;
    {
        let s = mock.state();
        assert!(s.errors.is_empty(), "{:?}", s.errors);
        let pcm: Vec<u8> = s.audio.iter().flat_map(|a| a.pcm.clone()).collect();
        assert_eq!(pcm, tone_bytes(3520, 0));
        let sync = &s.syncs[0];
        assert_eq!(sync.kind, 0xd7);
        assert_eq!(sync.timeline, mock.clock_id());
        // The playhead is written twice in this layout.
        assert_eq!(sync.rtp_now, sync.playhead);
        // Nanoseconds on the receiver's time line, close to its "now".
        let sync_ms = sync.network_time as f64 / 1e6;
        let remote_now = mock.remote_now_ms();
        assert!(
            (sync_ms - remote_now).abs() < 1000.0,
            "sync at {sync_ms}, receiver now {remote_now}"
        );
    }
    link.sink.close().await;
    wire.close("done");
}

#[tokio::test(flavor = "local")]
async fn sound_not_asked_for_or_no_alac_on_screen_gives_a_picture_only_session() {
    let aac = MirrorMock::start(MockOptions {
        screen_formats: Some(0x100_0000),
        ..MockOptions::default()
    });
    let audio = Extra {
        audio: true,
        ..Extra::default()
    };
    let o = open_on(&aac, audio).await;
    assert!(o.link.sound.is_none(), "AAC-ELD only");
    o.link.sink.close().await;
    o.wire.close("done");

    let alac = MirrorMock::start(MockOptions {
        screen_formats: Some(0x104_0000),
        ..MockOptions::default()
    });
    let o = open_on(&alac, audio).await;
    assert!(o.link.sound.is_some(), "ALAC offered");
    o.link.sink.close().await;
    o.wire.close("done");

    let mock = MirrorMock::start(MockOptions::default());
    let Opened { mut link, wire, .. } = open_on(&mock, Extra::default()).await;
    assert!(link.sound.is_none());
    stream(&mut link, 1);
    until("picture", 4000, || mock.state().pictures.len() == 1).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(mock.state().audio.is_empty());
    link.sink.close().await;
    wire.close("done");
}

// ---- acceptance: a playable H.264 file and the right PCM ----------------------------------------

fn tool(name: &str) -> Option<PathBuf> {
    let found = Command::new(name).arg("-version").output().ok()?;
    found.status.success().then(|| PathBuf::from(name))
}

/// Access units of an Annex B stream made with `aud=1`: each starts at its delimiter.
fn access_units(data: &[u8]) -> Vec<Vec<u8>> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 4 <= data.len() {
        if data[i..i + 3] == [0, 0, 1] && data[i + 3] & 0x1f == 9 {
            let start = if i > 0 && data[i - 1] == 0 { i - 1 } else { i };
            starts.push(start);
            i += 3;
        } else {
            i += 1;
        }
    }
    starts.push(data.len());
    starts
        .windows(2)
        .map(|w| data[w[0]..w[1]].to_vec())
        .collect()
}

fn nal_units(unit: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= unit.len() {
        if unit[i..i + 3] == [0, 0, 1] {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::new();
    for (n, s) in starts.iter().enumerate() {
        let mut end = starts.get(n + 1).map_or(unit.len(), |next| next - 3);
        while end > *s && unit[end - 1] == 0 {
            end -= 1;
        }
        out.push(&unit[*s..end]);
    }
    out
}

fn probe(ffprobe: &Path, file: &Path) -> String {
    let out = Command::new(ffprobe)
        .args([
            "-v",
            "error",
            "-count_frames",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=codec_name,width,height,nb_read_frames",
            "-of",
            "csv=p=0",
        ])
        .arg(file)
        .output()
        .expect("ffprobe");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

#[tokio::test(flavor = "local")]
#[ignore = "needs ffmpeg and ffprobe"]
async fn mirror_mock_writes_a_playable_h264_file_and_the_right_pcm() {
    let (Some(ffmpeg), Some(ffprobe)) = (tool("ffmpeg"), tool("ffprobe")) else {
        panic!("ffmpeg and ffprobe must be on PATH");
    };
    let dir = std::env::temp_dir().join(format!("farscreen-mirror-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("folder");
    let source = dir.join("source.h264");
    let made = Command::new(&ffmpeg)
        .args([
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=320x240:rate=30",
            "-frames:v",
            "60",
            "-c:v",
            "libx264",
            "-profile:v",
            "high",
            "-pix_fmt",
            "yuv420p",
            "-x264-params",
            "aud=1:keyint=30:bframes=0",
        ])
        .arg(&source)
        .status()
        .expect("ffmpeg");
    assert!(made.success());
    let data = std::fs::read(&source).expect("source");
    let units = access_units(&data);
    assert_eq!(units.len(), 60);
    let nal = |kind: u8| {
        units
            .iter()
            .flat_map(|u| nal_units(u))
            .find(|n| n[0] & 0x1f == kind)
            .map(<[u8]>::to_vec)
            .expect("parameter set")
    };
    let config = Arc::new(H264Config {
        sps: nal(7).into(),
        pps: nal(8).into(),
        width: 320,
        height: 240,
    });

    let out = dir.join("received.h264");
    let pcm = dir.join("received.pcm");
    let mock = MirrorMock::start(MockOptions {
        out: Some(out.clone()),
        pcm: Some(pcm.clone()),
        ..MockOptions::default()
    });
    let audio = Extra {
        audio: true,
        ..Extra::default()
    };
    let Opened { mut link, wire, .. } = open_on(&mock, audio).await;
    let writer = link.sound.take().expect("sound").writer;
    for unit in &units {
        let key = nal_units(unit).iter().any(|n| n[0] & 0x1f == 5);
        let now = media_now();
        link.video.write(EncodedPicture {
            annex_b: unit.clone().into(),
            config: config.clone(),
            key,
            captured: now,
            encoded: now,
        });
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    until("pictures", 8000, || mock.state().pictures.len() == 60).await;
    let _ = feed_tone(writer, 50, 0).await;
    until("sound", 4000, || mock.state().audio.len() == 50).await;
    assert!(mock.state().errors.is_empty(), "{:?}", mock.state().errors);
    link.sink.close().await;
    wire.close("done");
    mock.stop();
    drop(mock);

    assert_eq!(probe(&ffprobe, &out), "h264,320,240,60");
    let decoded = Command::new(&ffmpeg)
        .args(["-v", "error", "-i"])
        .arg(&out)
        .args(["-f", "null", "-"])
        .output()
        .expect("ffmpeg");
    assert!(decoded.status.success());
    assert!(
        decoded.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&decoded.stderr)
    );
    assert_eq!(std::fs::read(&pcm).expect("pcm"), tone_bytes(50 * 352, 0));
    // Kept for a look when an assertion above failed; removed once all passed.
    let _ = std::fs::remove_dir_all(&dir);
}
