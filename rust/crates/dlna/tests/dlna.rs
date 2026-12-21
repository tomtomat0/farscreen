#![deny(clippy::await_holding_refcell_ref)]

mod peer;

use bytes::Bytes;
use farscreen_core::testing::{FakeRegistry, FileServer, media_item, receiver};
use farscreen_core::{
    ConnectionEvent, ConvertAudio, ConvertContainer, ConvertTarget, EventStream, LiveContainer,
    LiveFormat, LoadRequest, MediaSupport, Opened, ReceiverConnection, ReceiverDriver,
    ReceiverRegistry, SsdpDevice, SystemClock, Want,
};
use farscreen_dlna::DlnaDriver;
use farscreen_model::{
    DiscoverySource, ErrorCode, MediaKind, PlaybackState, PlaybackStatus, Receiver, ReceiverFamily,
    ReceiverKind,
};
use farscreen_net::Client;
use peer::{Fault, Gate, Peer};
use std::rc::Rc;
use std::time::Duration;
use tokio::time::timeout;

fn driver() -> impl ReceiverDriver {
    DlnaDriver::new(Client::default(), Rc::new(SystemClock))
        .with_poll_interval(Duration::from_millis(15))
}

fn ssdp(location: String) -> SsdpDevice {
    SsdpDevice {
        address: "127.0.0.1".parse().unwrap(),
        location,
        target: "urn:schemas-upnp-org:device:MediaRenderer:1".into(),
        usn: String::new(),
        server: String::new(),
        headers: Default::default(),
    }
}

async fn discover(driver: &impl ReceiverDriver, peer: &Peer) -> Receiver {
    let draft = driver
        .draft_from_ssdp(ssdp(peer.url("/desc.xml")))
        .await
        .unwrap()
        .unwrap();
    FakeRegistry::new().upsert(draft, DiscoverySource::Ssdp)
}

async fn connect(
    driver: &impl ReceiverDriver,
    peer: &Peer,
) -> Opened<dyn ReceiverConnection, ConnectionEvent> {
    driver
        .connect(discover(driver, peer).await, None)
        .await
        .unwrap()
}

fn request() -> LoadRequest {
    LoadRequest {
        url: "http://127.0.0.1:4820/a?x=1&y=2".into(),
        mime: "video/mp4; codecs=\"avc1.640028\"".into(),
        kind: MediaKind::Video,
        live: false,
        title: "A <b> & c".into(),
        duration_sec: Some(100.0),
        start_sec: None,
        size_bytes: Some(5),
        seekable: true,
        subtitles: Vec::new(),
        active_subtitle: None,
        art_url: None,
        width: None,
        height: None,
    }
}

async fn next_event(events: &mut EventStream<ConnectionEvent>) -> ConnectionEvent {
    timeout(Duration::from_secs(4), events.recv())
        .await
        .expect("event timed out")
        .expect("event stream closed")
}

async fn playback(
    events: &mut EventStream<ConnectionEvent>,
    matches: impl Fn(&PlaybackStatus) -> bool,
) -> PlaybackStatus {
    timeout(Duration::from_secs(4), async {
        loop {
            match events.recv().await.expect("event stream closed") {
                ConnectionEvent::Playback(status) if matches(&status) => return status,
                ConnectionEvent::Closed { reason, .. } => panic!("connection closed: {reason}"),
                _ => {}
            }
        }
    })
    .await
    .expect("playback status timed out")
}

async fn expect_closed(events: &mut EventStream<ConnectionEvent>, by_receiver: bool, reason: &str) {
    let event = timeout(Duration::from_secs(4), async {
        loop {
            match events.recv().await.expect("event stream closed") {
                event @ ConnectionEvent::Closed { .. } => return event,
                ConnectionEvent::Playback(status) => assert_ne!(status.state, PlaybackState::Ended),
                _ => {}
            }
        }
    })
    .await
    .expect("terminal event timed out");
    assert_eq!(
        event,
        ConnectionEvent::Closed {
            by_receiver,
            reason: reason.into()
        }
    );
    assert_eq!(events.recv().await, None);
}

#[tokio::test(flavor = "local")]
async fn describes_nested_renderer_and_refuses_foreign_description_and_redirects() {
    let m = Peer::start().await;
    let driver = driver();
    let receiver = discover(&driver, &m).await;
    assert_eq!(receiver.id, "dlna:abc-1");
    assert_eq!(receiver.name, "Den & Co TV");
    assert_eq!(receiver.meta["avUrl"], m.url("/ctl/AVTransport"));
    assert!(receiver.capabilities.live_video && receiver.capabilities.volume);
    assert_eq!(receiver.capabilities.subtitles, Some(true));
    let mut foreign = ssdp(m.url("/desc.xml"));
    foreign.address = "192.0.2.1".parse().unwrap();
    let requests = m.tv.borrow().requests.clone();
    assert!(driver.draft_from_ssdp(foreign).await.unwrap().is_none());
    assert_eq!(requests, m.tv.borrow().requests);
    assert!(
        driver
            .draft_from_ssdp(ssdp(m.url("/redirect")))
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(m.tv.borrow().requests.last().unwrap(), "/redirect");

    let mut mkv = media_item("film");
    mkv.mime = "video/x-matroska".into();
    mkv.video_codec = Some("h264".into());
    mkv.audio_codec = Some("ac3".into());
    assert_eq!(
        driver.media_support(&receiver, &mkv),
        MediaSupport::Direct {
            mime: "video/x-mkv".into()
        }
    );
    mkv.mime = "video/webm".into();
    mkv.video_codec = Some("vp9".into());
    assert!(matches!(
        driver.media_support(&receiver, &mkv),
        MediaSupport::Convert { .. }
    ));
    assert_eq!(
        driver.live_formats(
            &receiver,
            Want {
                video: true,
                audio: true
            }
        ),
        [LiveContainer::MpegTs, LiveContainer::Mp4].map(|container| LiveFormat::Http {
            container,
            video: true,
            audio: true
        })
    );
}

#[tokio::test(flavor = "local")]
async fn load_resumes_scales_volume_and_distinguishes_end_from_tv_stop() {
    let m = Peer::start().await;
    m.tv.borrow_mut().reject_metadata = true;
    let Opened { handle, mut events } = connect(&driver(), &m).await;
    assert_eq!(
        next_event(&mut events).await,
        ConnectionEvent::Volume {
            level: Some(0.5),
            muted: false
        }
    );
    handle.set_volume(1.0).await.unwrap();
    assert_eq!(m.tv.borrow().volume, 40);
    handle.set_muted(true).await.unwrap();
    assert!(m.tv.borrow().muted);
    let mut resume = request();
    resume.start_sec = Some(42.0);
    handle.load(resume).await.unwrap();
    assert_eq!(m.tv.borrow().uri, request().url);
    assert_eq!(m.tv.borrow().meta, "");
    assert!(m.tv.borrow().requests.windows(5).any(|window| window
        == [
            "SetAVTransportURI",
            "Stop",
            "SetAVTransportURI",
            "SetAVTransportURI",
            "Play"
        ]));
    playback(&mut events, |s| {
        s.state == PlaybackState::Playing && s.position_sec == 42.0
    })
    .await;
    assert_eq!(m.tv.borrow().pos, "0:00:42");
    handle.pause().await.unwrap();
    playback(&mut events, |s| s.state == PlaybackState::Paused).await;
    handle.play().await.unwrap();
    m.tv.borrow_mut().pos = "0:01:39".into();
    playback(&mut events, |s| s.position_sec == 99.0).await;
    m.tv.borrow_mut().state = "STOPPED";
    let ended = playback(&mut events, |s| s.state == PlaybackState::Ended).await;
    assert_eq!(ended.position_sec, 100.0);
    assert_eq!(ended.duration_sec, Some(100.0));

    m.tv.borrow_mut().pos = "0:00:10".into();
    handle.load(request()).await.unwrap();
    playback(&mut events, |s| s.state == PlaybackState::Playing).await;
    m.tv.borrow_mut().state = "STOPPED";
    expect_closed(&mut events, true, "Playback was stopped on the device.").await;
}

#[tokio::test(flavor = "local")]
async fn unknown_duration_stop_is_terminal_without_ended() {
    let m = Peer::start().await;
    m.tv.borrow_mut().duration = "0:00:00";
    let Opened { handle, mut events } = connect(&driver(), &m).await;
    let mut request = request();
    request.duration_sec = None;
    m.tv.borrow_mut().pos = "0:00:30".into();
    handle.load(request).await.unwrap();
    assert_eq!(
        playback(&mut events, |s| s.state == PlaybackState::Playing)
            .await
            .duration_sec,
        None
    );
    m.tv.borrow_mut().state = "STOPPED";
    expect_closed(&mut events, true, "Playback was stopped on the device.").await;
    handle.close().await;
}

#[tokio::test(flavor = "local")]
async fn vanished_device_is_reported_as_lost_and_close_is_idempotent() {
    let m = Peer::start().await;
    let Opened { handle, mut events } = connect(&driver(), &m).await;
    handle.load(request()).await.unwrap();
    m.tv.borrow_mut().gone = true;
    expect_closed(&mut events, false, "The device did not respond.").await;
    assert_eq!(m.tv.borrow().dropped_requests, 5);
    handle.close().await;
    handle.close().await;
}

#[test]
fn conversion_targets_follow_the_sink() {
    let driver = driver();
    let mut video = media_item("mkv");
    video.mime = "video/x-matroska".into();
    video.video_codec = Some("vp9".into());
    video.audio_codec = Some("opus".into());
    let mut audio = media_item("ape");
    audio.kind = MediaKind::Audio;
    audio.mime = "audio/x-ape".into();
    audio.audio_codec = Some("ape".into());
    let target = |sink, item| match driver.media_support(&renderer(sink), item) {
        MediaSupport::Convert { target, .. } => target,
        other => panic!("expected conversion, got {other:?}"),
    };
    assert_eq!(
        target("video/mp4,audio/mpeg,audio/mp4", &video).container,
        ConvertContainer::Mp4
    );
    for sink in ["video/mp4,video/mpeg,audio/mpeg", "video/mp2t", "video/*"] {
        assert_eq!(target(sink, &video).container, ConvertContainer::MpegTs);
    }
    assert_eq!(
        target("audio/mpeg,audio/mp4", &audio).container,
        ConvertContainer::Mp3
    );
    assert_eq!(
        target("audio/mp4,video/mp4", &audio).container,
        ConvertContainer::Mp4
    );
    assert_eq!(
        target("audio/mp4", &audio),
        ConvertTarget {
            container: ConvertContainer::Mp4,
            h264: false,
            audio: ConvertAudio::Aac,
            max_audio_channels: 2,
            max_height: 0,
            needs_ranges: false,
        }
    );
}

fn renderer(sink: &str) -> Receiver {
    let mut r = receiver("dlna:test", ReceiverFamily::Dlna);
    r.capabilities.live_video = true;
    r.capabilities.live_audio = true;
    r.capabilities.media_video = true;
    r.capabilities.media_audio = true;
    r.meta.insert("sink".into(), sink.into());
    r
}

#[test]
fn live_sound_uses_only_advertised_formats_or_the_assumed_fallback() {
    let driver = driver();
    let want = Want {
        video: false,
        audio: true,
    };
    let mp4 = LiveFormat::Http {
        container: LiveContainer::Mp4,
        video: false,
        audio: true,
    };
    let ts = LiveFormat::Http {
        container: LiveContainer::MpegTs,
        video: false,
        audio: true,
    };
    assert!(
        driver
            .live_formats(&renderer("audio/mpeg,audio/l16,audio/wav"), want)
            .is_empty()
    );
    assert_eq!(
        driver.live_formats(&renderer("audio/mp4,audio/mpeg"), want),
        std::slice::from_ref(&mp4)
    );
    assert_eq!(
        driver.live_formats(&renderer("video/mpeg,audio/mpeg"), want),
        std::slice::from_ref(&ts)
    );
    assert_eq!(driver.live_formats(&renderer("*"), want), [mp4.clone(), ts]);
    let mut assumed = renderer("video/mp4,video/mpeg,audio/mpeg,image/jpeg");
    assumed.meta.insert("sinkAssumed".into(), "1".into());
    assert_eq!(driver.live_formats(&assumed, want), [mp4]);
}

#[tokio::test(flavor = "local")]
async fn mp3_lpcm_wav_speaker_is_not_offered_live_sound() {
    let m = Peer::start().await;
    m.tv.borrow_mut().sink = "http-get:*:audio/mpeg:*,http-get:*:audio/L16;rate=44100;channels=2:*,http-get:*:audio/wav:*";
    let receiver = discover(&driver(), &m).await;
    assert_eq!(receiver.kind, ReceiverKind::Speaker);
    assert!(receiver.capabilities.media_audio);
    assert!(!receiver.capabilities.live_audio);
    assert_eq!(receiver.capabilities.subtitles, Some(false));
    assert_eq!(receiver.meta["sink"], "audio/mpeg,audio/l16,audio/wav");
}

#[tokio::test(flavor = "local")]
async fn peer_plays_mpeg_ts_and_mp4_from_file_server() {
    let ts = Bytes::from_static(include_bytes!("data/black.ts"));
    let mp4 = Bytes::from_static(include_bytes!("data/black.mp4"));
    let files = FileServer::start(&[
        ("black.ts", "video/mpeg", ts.clone()),
        ("black.mp4", "video/mp4", mp4.clone()),
    ])
    .await
    .unwrap();
    let m = Peer::start().await;
    m.tv.borrow_mut().fetch_on_play = true;
    let Opened { handle, mut events } = connect(&driver(), &m).await;
    for (name, mime, live) in [
        ("black.ts", "video/mp2t", true),
        ("black.mp4", "video/mp4", false),
    ] {
        let mut request = request();
        request.url = format!("{}?x=1&y=2", files.url(name));
        request.mime = mime.into();
        request.live = live;
        request.seekable = !live;
        handle.load(request).await.unwrap();
        let playing = playback(&mut events, |s| s.state == PlaybackState::Playing).await;
        assert_eq!(playing.duration_sec.is_none(), live);
        handle.stop().await.unwrap();
        playback(&mut events, |s| s.state == PlaybackState::Idle).await;
    }
    assert_eq!(
        m.tv.borrow().played,
        [("video/mpeg".into(), ts), ("video/mp4".into(), mp4)]
    );
    assert_eq!(
        files.requests(),
        ["GET /black.ts", "GET /black.mp4 bytes=0-"]
    );
    handle.close().await;
    expect_closed(&mut events, false, "closed").await;
}

#[tokio::test(flavor = "local")]
async fn soap_faults_keep_user_text_and_retry_transition() {
    let m = Peer::start().await;
    let Opened { handle, mut events } = connect(&driver(), &m).await;
    m.tv.borrow_mut().faults.push_back((
        "Play",
        Fault {
            status: 500,
            code: 701,
            description: "",
        },
    ));
    handle.load(request()).await.unwrap();
    playback(&mut events, |s| s.state == PlaybackState::Playing).await;
    assert_eq!(
        m.tv.borrow()
            .requests
            .iter()
            .filter(|action| *action == "Play")
            .count(),
        2
    );
    for (status, code, info, error_code, message) in [
        (
            500,
            704,
            "",
            ErrorCode::Rejected,
            "The device does not support this file format.",
        ),
        (
            200,
            714,
            "",
            ErrorCode::Rejected,
            "The device does not support this file format.",
        ),
        (
            500,
            716,
            "",
            ErrorCode::Rejected,
            "The device could not open the stream from this computer.",
        ),
        (
            500,
            705,
            "",
            ErrorCode::Busy,
            "The device refused the request (Pause: 705).",
        ),
        (
            500,
            402,
            "Other &amp; bad",
            ErrorCode::Rejected,
            "The device refused the request (Pause: Other & bad).",
        ),
    ] {
        m.tv.borrow_mut().faults.push_back((
            "Pause",
            Fault {
                status,
                code,
                description: info,
            },
        ));
        let error = handle.pause().await.unwrap_err();
        assert_eq!(error.code, error_code);
        assert_eq!(error.message, message);
    }
    for _ in 0..5 {
        m.tv.borrow_mut().faults.push_back((
            "Pause",
            Fault {
                status: 500,
                code: 701,
                description: "",
            },
        ));
    }
    let error = handle.pause().await.unwrap_err();
    assert_eq!(error.code, ErrorCode::Rejected);
    assert_eq!(error.message, "The device cannot do that right now.");
    handle.close().await;
    expect_closed(&mut events, false, "closed").await;
    assert_eq!(m.tv.borrow().state, "STOPPED");
}

#[tokio::test(flavor = "local")]
async fn cancelled_load_does_not_send_play_and_does_not_block_volume() {
    let m = Peer::start().await;
    let gate = Rc::new(Gate::default());
    m.tv.borrow_mut().hold = Some(("SetAVTransportURI", gate.clone()));
    let Opened { handle, mut events } = connect(&driver(), &m).await;
    let mut load = handle.load(request());
    tokio::select! {
        entered = timeout(Duration::from_secs(4), gate.entered.notified()) => entered.unwrap(),
        result = &mut load => panic!("load returned before the peer answered: {result:?}"),
    }
    handle.set_volume(0.25).await.unwrap();
    assert_eq!(m.tv.borrow().volume, 10);
    drop(load);
    gate.release.notify_one();
    let mut replacement = request();
    replacement.url = m.url("/replacement.mp4");
    handle.load(replacement.clone()).await.unwrap();
    assert_eq!(m.tv.borrow().uri, replacement.url);
    assert_eq!(
        m.tv.borrow()
            .requests
            .iter()
            .filter(|action| *action == "Play")
            .count(),
        1
    );
    handle.close().await;
    expect_closed(&mut events, false, "closed").await;
}

#[tokio::test(flavor = "local")]
async fn cancelled_load_still_polls_after_play_was_sent() {
    let m = Peer::start().await;
    let Opened { handle, mut events } = connect(&driver(), &m).await;
    let gate = Rc::new(Gate::default());
    m.tv.borrow_mut().hold = Some(("Play", gate.clone()));
    let mut load = handle.load(request());
    tokio::select! {
        entered = timeout(Duration::from_secs(2), gate.entered.notified()) => entered.unwrap(),
        result = &mut load => panic!("load returned before Play was answered: {result:?}"),
    }
    drop(load);
    gate.release.notify_one();
    playback(&mut events, |status| status.state == PlaybackState::Playing).await;
    handle.close().await;
    assert_eq!(m.tv.borrow().state, "STOPPED");
}

#[tokio::test(flavor = "local")]
async fn close_stops_playback_when_an_earlier_stop_is_still_waiting() {
    let m = Peer::start().await;
    let Opened { handle, mut events } = connect(&driver(), &m).await;
    handle.load(request()).await.unwrap();
    let gate = Rc::new(Gate::default());
    m.tv.borrow_mut().hold = Some(("Stop", gate.clone()));
    let mut stop = handle.stop();
    tokio::select! {
        entered = timeout(Duration::from_secs(2), gate.entered.notified()) => entered.unwrap(),
        result = &mut stop => panic!("Stop returned before the peer answered: {result:?}"),
    }
    assert_eq!(m.tv.borrow().state, "PLAYING");
    timeout(Duration::from_secs(3), handle.close())
        .await
        .unwrap();
    assert_eq!(m.tv.borrow().state, "STOPPED");
    expect_closed(&mut events, false, "closed").await;
    gate.release.notify_one();
}

#[tokio::test(flavor = "local")]
async fn html_error_page_with_doctype_is_a_upnp_failure() {
    let m = Peer::start().await;
    let Opened { handle, mut events } = connect(&driver(), &m).await;
    let page = "<!DOCTYPE html><html><body>Internal error</body></html>";
    m.tv.borrow_mut().reply = Some(("SetAVTransportURI", 500, page));
    handle.load(request()).await.unwrap();
    assert!(
        m.tv.borrow()
            .requests
            .windows(4)
            .any(|window| window == ["SetAVTransportURI", "Stop", "SetAVTransportURI", "Play"])
    );
    playback(&mut events, |status| status.state == PlaybackState::Playing).await;
    m.tv.borrow_mut().reply = Some(("Pause", 500, page));
    let error = handle.pause().await.unwrap_err();
    assert_eq!(error.code, ErrorCode::Rejected);
    assert_eq!(
        error.message,
        "The device refused the request (Pause: 500)."
    );
    handle.close().await;
    expect_closed(&mut events, false, "closed").await;
}

#[tokio::test(flavor = "local")]
async fn stop_after_reported_end_survives_the_tv_clearing_its_duration() {
    let m = Peer::start().await;
    let Opened { handle, mut events } = connect(&driver(), &m).await;
    let mut unknown = request();
    unknown.duration_sec = None;
    m.tv.borrow_mut().pos = "0:01:39".into();
    handle.load(unknown).await.unwrap();
    let playing = playback(&mut events, |status| status.state == PlaybackState::Playing).await;
    assert_eq!(playing.duration_sec, Some(100.0));
    {
        let mut tv = m.tv.borrow_mut();
        tv.state = "STOPPED";
        tv.duration = "0:00:00";
        tv.pos = "0:00:00".into();
    }
    let ended = playback(&mut events, |status| status.state == PlaybackState::Ended).await;
    assert_eq!(ended.duration_sec, Some(100.0));
    assert_eq!(ended.position_sec, 100.0);
}

#[tokio::test(flavor = "local")]
async fn hostile_xml_and_untrusted_cached_endpoint_are_rejected() {
    let m = Peer::start().await;
    let driver = driver();
    let error = driver
        .draft_from_ssdp(ssdp(m.url("/oversize")))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Unreachable);
    let error = driver
        .draft_from_ssdp(ssdp(m.url("/declaration")))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Rejected);
    let mut receiver = discover(&driver, &m).await;
    receiver
        .meta
        .insert("rcScpd".into(), "http://name@127.0.0.1/unused".into());
    let before = m.tv.borrow().requests.clone();
    let result = driver.connect(receiver, None).await;
    assert!(matches!(result, Err(error) if error.code == ErrorCode::Invalid));
    assert_eq!(m.tv.borrow().requests, before);
}
