use crate::codec::{CONNECTION, HEARTBEAT, MEDIA, RECEIVER};
use crate::mock_device::{Hook, MockDevice, Options};
use crate::{CastDriver, CastTimings, Client, probe};
use bytes::Bytes;
use farscreen_core::testing::{FileServer, fake_deps, receiver};
use farscreen_core::{
    ConnectionEvent, LoadRequest, LoadSubtitle, Opened, ReceiverConnection, ReceiverDriver,
};
use farscreen_model::{
    ErrorCode, MediaKind, PlaybackState, PlaybackStatus, Receiver, ReceiverFamily,
};
use serde_json::json;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::time::{Instant, sleep, timeout};

mod formats;
mod review;

const WAIT: Duration = Duration::from_secs(5);

fn timings() -> CastTimings {
    CastTimings {
        connect: Duration::from_secs(2),
        request: Duration::from_secs(2),
        launch: Duration::from_secs(2),
        launch_poll: Duration::from_millis(50),
        load: Duration::from_secs(3),
        load_accept: Duration::from_millis(650),
        tick: Duration::from_millis(60),
        sync: Duration::from_millis(190),
        ..CastTimings::default()
    }
}

fn driver(timings: CastTimings) -> CastDriver {
    let (base, _, _) = fake_deps();
    CastDriver {
        timings,
        ..CastDriver::new(base, Client::default())
    }
}

fn receiver_for(port: u16) -> Receiver {
    let mut receiver = receiver("cast:abc", ReceiverFamily::Cast);
    receiver.name = "Mock TV".into();
    receiver.host = "127.0.0.1".into();
    receiver.port = port;
    receiver.capabilities.subtitles = Some(true);
    receiver
}

type Open = Opened<dyn ReceiverConnection, ConnectionEvent>;

async fn setup(options: Options, timings: CastTimings) -> (MockDevice, FileServer, Open) {
    let peer = MockDevice::start(options).await;
    let files = FileServer::start(&[
        (
            "movie.mp4",
            "video/mp4",
            Bytes::from_static(include_bytes!("../data/movie.mp4")),
        ),
        (
            "live.mp4",
            "video/mp4",
            Bytes::from_static(include_bytes!("../data/live.mp4")),
        ),
    ])
    .await
    .unwrap();
    let opened = driver(timings)
        .connect(receiver_for(peer.port), None)
        .await
        .unwrap();
    (peer, files, opened)
}

fn request(url: String, live: bool) -> LoadRequest {
    LoadRequest {
        url,
        mime: "video/mp4; codecs=\"avc1.640028\"".into(),
        kind: MediaKind::Video,
        live,
        title: if live { "Screen" } else { "Holiday" }.into(),
        duration_sec: (!live).then_some(120.0),
        start_sec: None,
        size_bytes: None,
        seekable: !live,
        subtitles: Vec::new(),
        active_subtitle: None,
        art_url: None,
        width: None,
        height: None,
    }
}

async fn until(mut condition: impl FnMut() -> bool) {
    timeout(WAIT, async {
        while !condition() {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("test condition");
}

async fn event(opened: &mut Open, predicate: impl Fn(&ConnectionEvent) -> bool) -> ConnectionEvent {
    timeout(WAIT, async {
        loop {
            let event = opened.events.recv().await.expect("connection event");
            if predicate(&event) {
                return event;
            }
        }
    })
    .await
    .expect("event before timeout")
}

async fn playback(opened: &mut Open, state: PlaybackState) -> PlaybackStatus {
    let ConnectionEvent::Playback(status) = event(
        opened,
        |e| matches!(e, ConnectionEvent::Playback(p) if p.state == state),
    )
    .await
    else {
        unreachable!()
    };
    status
}

async fn closed(opened: &mut Open, by_receiver: bool, contains: &str) {
    let ConnectionEvent::Closed {
        by_receiver: actual,
        reason,
    } = event(opened, |e| matches!(e, ConnectionEvent::Closed { .. })).await
    else {
        unreachable!()
    };
    assert_eq!(actual, by_receiver);
    assert!(reason.contains(contains), "{reason}");
    assert!(opened.events.recv().await.is_none());
}

fn count(peer: &MockDevice, ns: &str, ty: &str) -> usize {
    peer.state()
        .received
        .iter()
        .filter(|m| m.ns == ns && m.body["type"] == ty)
        .count()
}

async fn request_line(socket: &mut tokio::net::TcpStream) -> String {
    let mut lines = BufReader::new(socket).lines();
    let first = lines.next_line().await.unwrap().unwrap();
    while lines
        .next_line()
        .await
        .unwrap()
        .is_some_and(|s| !s.is_empty())
    {}
    first
}

#[tokio::test(flavor = "local")]
async fn launches_and_plays_ranged_file_with_subtitles_and_controls() {
    let (peer, files, mut opened) = setup(
        Options {
            launch_after_poll: true,
            ..Options::default()
        },
        timings(),
    )
    .await;
    assert_eq!(count(&peer, RECEIVER, "LAUNCH"), 1);
    assert!(count(&peer, RECEIVER, "GET_STATUS") >= 2);
    assert_eq!(
        event(&mut opened, |e| matches!(e, ConnectionEvent::Volume { .. })).await,
        ConnectionEvent::Volume {
            level: Some(0.4),
            muted: false
        }
    );
    let subtitles = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let subtitle_url = format!("http://{}/sub.vtt", subtitles.local_addr().unwrap());
    let subtitle_http = tokio::task::spawn_local(async move {
        let (mut socket, _) = subtitles.accept().await.unwrap();
        assert_eq!(request_line(&mut socket).await, "GET /sub.vtt HTTP/1.1");
        socket.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: text/vtt\r\nAccess-Control-Allow-Origin: *\r\n\r\nWEBVTT\n\n00:00.000 --> 00:01.000\nHi\n").await.unwrap();
    });
    let mut movie = request(files.url("movie.mp4"), false);
    movie.subtitles = vec![LoadSubtitle {
        url: subtitle_url,
        label: "English".into(),
        language: Some("en".into()),
    }];
    movie.active_subtitle = Some(0);
    opened.handle.load(movie).await.unwrap();
    subtitle_http.await.unwrap();
    assert_eq!(
        playback(&mut opened, PlaybackState::Playing)
            .await
            .duration_sec,
        Some(120.0)
    );
    let state = peer.state();
    assert_eq!(
        state
            .fetched
            .iter()
            .find(|f| f.url.ends_with("/movie.mp4"))
            .unwrap()
            .status,
        206
    );
    assert!(
        state
            .fetched
            .iter()
            .any(|f| f.url.ends_with("/sub.vtt") && f.status == 200)
    );
    assert!(
        files
            .requests()
            .contains(&"GET /movie.mp4 bytes=0-".to_owned())
    );
    assert_eq!(state.media["activeTrackIds"], json!([1]));
    assert!(opened.handle.features().subtitle);

    opened.handle.pause().await.unwrap();
    playback(&mut opened, PlaybackState::Paused).await;
    opened.handle.play().await.unwrap();
    playback(&mut opened, PlaybackState::Playing).await;
    opened.handle.seek(42.0).await.unwrap();
    assert_eq!(peer.state().media["currentTime"].as_f64(), Some(42.0));
    opened.handle.set_subtitle(None).await.unwrap();
    assert_eq!(peer.state().media["activeTrackIds"], json!([]));
    assert!(
        opened
            .handle
            .set_subtitle(Some(3))
            .await
            .unwrap_err()
            .message
            .contains("not sent")
    );
    let progress = event(
        &mut opened,
        |e| matches!(e, ConnectionEvent::Playback(p) if p.position_sec > 42.01),
    )
    .await;
    assert!(matches!(progress, ConnectionEvent::Playback(p) if p.state == PlaybackState::Playing));
    until(|| count(&peer, MEDIA, "GET_STATUS") > 0).await;

    opened.handle.set_volume(0.7504).await.unwrap();
    opened.handle.set_muted(true).await.unwrap();
    assert_eq!(peer.state().level, 0.75);
    assert!(peer.state().muted);
    event(&mut opened, |e| {
        matches!(e, ConnectionEvent::Volume { muted: true, .. })
    })
    .await;
    peer.set(Hook::Player(
        "IDLE",
        json!({"idleReason": "FINISHED", "currentTime": 120}),
    ));
    assert_eq!(
        playback(&mut opened, PlaybackState::Ended)
            .await
            .position_sec,
        120.0
    );
    opened.handle.close().await;
    closed(&mut opened, false, "closed").await;
    until(|| count(&peer, CONNECTION, "CLOSE") == 2).await;
    assert!(peer.state().app.is_none());
    assert!(
        peer.state().protocol_errors.is_empty(),
        "{:?}",
        peer.state().protocol_errors
    );
}

#[tokio::test(flavor = "local")]
async fn plays_live_fmp4_then_handles_stop_remote_idle_and_playback_error() {
    let (peer, files, mut opened) = setup(Options::default(), timings()).await;
    let live = request(files.url("live.mp4"), true);
    opened.handle.load(live.clone()).await.unwrap();
    assert_eq!(
        playback(&mut opened, PlaybackState::Playing)
            .await
            .duration_sec,
        None
    );
    let state = peer.state();
    let load = state
        .received
        .iter()
        .find(|r| r.body["type"] == "LOAD")
        .unwrap();
    assert_eq!(load.body["media"]["streamType"], "LIVE");
    assert_eq!(load.body["media"]["contentType"], "video/mp4");
    assert!(load.body["media"]["duration"].is_null());
    let fetched = state
        .fetched
        .iter()
        .find(|f| f.url.ends_with("/live.mp4"))
        .unwrap();
    assert_eq!(fetched.status, 200);
    assert!(fetched.boxes.contains(b"moof") && fetched.boxes.contains(b"mdat"));
    assert!(
        opened
            .handle
            .seek(10.0)
            .await
            .unwrap_err()
            .message
            .contains("cannot be rewound")
    );
    opened.handle.stop().await.unwrap();
    playback(&mut opened, PlaybackState::Idle).await;
    assert!(peer.state().app.is_some());
    opened.handle.load(live.clone()).await.unwrap();
    playback(&mut opened, PlaybackState::Playing).await;
    peer.set(Hook::Player("IDLE", json!({"idleReason": "CANCELLED"})));
    playback(&mut opened, PlaybackState::Idle).await;
    opened.handle.load(live).await.unwrap();
    playback(&mut opened, PlaybackState::Playing).await;
    peer.set(Hook::Player("IDLE", json!({"idleReason": "ERROR"})));
    assert!(
        playback(&mut opened, PlaybackState::Error)
            .await
            .error
            .unwrap()
            .contains("live stream")
    );
    opened.handle.close().await;
    closed(&mut opened, false, "closed").await;
}

#[tokio::test(flavor = "local")]
async fn plays_fmp4_before_the_live_http_response_ends() {
    let (peer, _, mut opened) = setup(Options::default(), timings()).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/stream.mp4", listener.local_addr().unwrap());
    let (finish, hold_open) = tokio::sync::oneshot::channel();
    let http = tokio::task::spawn_local(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        assert_eq!(request_line(&mut socket).await, "GET /stream.mp4 HTTP/1.1");
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: video/mp4\r\n\r\n")
            .await
            .unwrap();
        socket
            .write_all(include_bytes!("../data/live.mp4"))
            .await
            .unwrap();
        hold_open.await.unwrap();
    });
    opened.handle.load(request(url, true)).await.unwrap();
    playback(&mut opened, PlaybackState::Playing).await;
    assert!(peer.state().fetched[0].boxes.contains(b"moof"));
    finish.send(()).unwrap();
    http.await.unwrap();
    opened.handle.close().await;
}

#[tokio::test(flavor = "local")]
async fn joins_existing_app_and_leaves_it_running_without_a_load() {
    let (peer, _, mut opened) = setup(
        Options {
            running: true,
            ..Options::default()
        },
        timings(),
    )
    .await;
    until(|| count(&peer, CONNECTION, "CONNECT") == 2).await;
    let state = peer.state();
    let addresses: Vec<_> = state
        .received
        .iter()
        .filter(|r| r.ns == CONNECTION && r.body["type"] == "CONNECT")
        .map(|r| r.dest.as_str())
        .collect();
    assert_eq!(addresses, ["receiver-0", "media-1"]);
    assert_eq!(count(&peer, RECEIVER, "LAUNCH"), 0);
    opened.handle.close().await;
    closed(&mut opened, false, "closed").await;
    assert!(peer.state().app.is_some());
}

#[tokio::test(flavor = "local")]
async fn joined_app_stops_on_close_after_a_load() {
    let (peer, files, opened) = setup(
        Options {
            running: true,
            ..Options::default()
        },
        timings(),
    )
    .await;
    opened
        .handle
        .load(request(files.url("movie.mp4"), false))
        .await
        .unwrap();
    opened.handle.close().await;
    assert!(peer.state().app.is_none());
}

#[tokio::test(flavor = "local")]
async fn app_stopped_by_tv_remote_closes_once() {
    let (peer, files, mut opened) = setup(Options::default(), timings()).await;
    opened
        .handle
        .load(request(files.url("movie.mp4"), false))
        .await
        .unwrap();
    peer.set(Hook::StopApp);
    closed(&mut opened, true, "stopped on Mock TV").await;
    assert_eq!(
        opened.handle.play().await.unwrap_err().code,
        ErrorCode::Closed
    );
    opened.handle.close().await;
}

#[tokio::test(flavor = "local")]
async fn another_sender_takes_over_by_interrupt_or_new_media_id() {
    for interrupt in [true, false] {
        let (peer, files, mut opened) = setup(Options::default(), timings()).await;
        opened
            .handle
            .load(request(files.url("movie.mp4"), false))
            .await
            .unwrap();
        playback(&mut opened, PlaybackState::Playing).await;
        peer.set(Hook::Takeover { interrupt });
        closed(&mut opened, true, "Another device").await;
        until(|| peer.state().disconnected).await;
        assert_eq!(count(&peer, RECEIVER, "STOP"), 0);
    }
}

#[tokio::test(flavor = "local")]
async fn another_app_closes_by_the_receiver() {
    let (peer, _, mut opened) = setup(Options::default(), timings()).await;
    peer.set(Hook::OtherApp);
    closed(&mut opened, true, "another app").await;
}

#[tokio::test(flavor = "local")]
async fn reconnects_app_transport_if_it_is_still_running() {
    let (peer, files, opened) = setup(Options::default(), timings()).await;
    until(|| count(&peer, CONNECTION, "CONNECT") == 2).await;
    peer.set(Hook::CloseTransport);
    until(|| count(&peer, CONNECTION, "CONNECT") == 3).await;
    opened
        .handle
        .load(request(files.url("movie.mp4"), false))
        .await
        .unwrap();
    opened.handle.close().await;
    assert!(peer.state().protocol_errors.is_empty());
}

#[tokio::test(flavor = "local")]
async fn newer_load_supersedes_an_unanswered_load_of_the_same_url() {
    let (peer, files, mut opened) = setup(
        Options {
            hold_load: true,
            ..Options::default()
        },
        timings(),
    )
    .await;
    let mut movie = request(files.url("movie.mp4"), false);
    let first = tokio::task::spawn_local(opened.handle.load(movie.clone()));
    until(|| peer.state().deferred == 1).await;
    movie.start_sec = Some(50.0);
    let second = tokio::task::spawn_local(opened.handle.load(movie));
    until(|| peer.state().deferred == 2).await;
    assert_eq!(first.await.unwrap().unwrap_err().code, ErrorCode::Cancelled);
    peer.set(Hook::Release);
    second.await.unwrap().unwrap();
    assert_eq!(
        playback(&mut opened, PlaybackState::Playing)
            .await
            .position_sec,
        50.0
    );
    assert_eq!(peer.state().media["currentTime"].as_f64(), Some(50.0));
    opened.handle.close().await;
    closed(&mut opened, false, "closed").await;
}

#[tokio::test(flavor = "local")]
async fn stopping_unanswered_load_stops_media_before_or_after_soft_acceptance() {
    for optimistic in [false, true] {
        let (peer, files, mut opened) = setup(
            Options {
                hold_load: true,
                ..Options::default()
            },
            timings(),
        )
        .await;
        let loading =
            tokio::task::spawn_local(opened.handle.load(request(files.url("movie.mp4"), false)));
        until(|| peer.state().deferred == 1).await;
        if optimistic {
            loading.await.unwrap().unwrap();
            opened.handle.stop().await.unwrap();
        } else {
            opened.handle.stop().await.unwrap();
            assert_eq!(
                loading.await.unwrap().unwrap_err().code,
                ErrorCode::Cancelled
            );
        }
        playback(&mut opened, PlaybackState::Idle).await;
        peer.set(Hook::Release);
        until(|| count(&peer, MEDIA, "STOP") == 1 && peer.state().media.is_null()).await;
        opened.handle.close().await;
        closed(&mut opened, false, "closed").await;
    }
}

#[tokio::test(flavor = "local")]
async fn late_answer_to_stopped_load_does_not_stop_new_load() {
    let (peer, files, mut opened) = setup(
        Options {
            hold_load: true,
            ..Options::default()
        },
        timings(),
    )
    .await;
    let mut movie = request(files.url("movie.mp4"), false);
    let first = tokio::task::spawn_local(opened.handle.load(movie.clone()));
    until(|| peer.state().deferred == 1).await;
    opened.handle.stop().await.unwrap();
    assert_eq!(first.await.unwrap().unwrap_err().code, ErrorCode::Cancelled);
    movie.start_sec = Some(30.0);
    let second = tokio::task::spawn_local(opened.handle.load(movie));
    until(|| peer.state().deferred == 2).await;
    peer.set(Hook::Release);
    second.await.unwrap().unwrap();
    assert_eq!(
        playback(&mut opened, PlaybackState::Playing)
            .await
            .position_sec,
        30.0
    );
    assert_eq!(count(&peer, MEDIA, "STOP"), 0);
    opened.handle.close().await;
}

#[tokio::test(flavor = "local")]
async fn slow_load_is_optimistically_accepted_and_later_reports_playing() {
    let timings = timings();
    let (peer, files, mut opened) = setup(
        Options {
            hold_load: true,
            ..Options::default()
        },
        timings,
    )
    .await;
    let started = Instant::now();
    opened
        .handle
        .load(request(files.url("movie.mp4"), false))
        .await
        .unwrap();
    assert!(started.elapsed() >= timings.load_accept);
    assert_eq!(peer.state().deferred, 1);
    playback(&mut opened, PlaybackState::Loading).await;
    peer.set(Hook::Release);
    playback(&mut opened, PlaybackState::Playing).await;
    opened.handle.close().await;
}

#[tokio::test(flavor = "local")]
async fn load_failed_and_missing_files_are_rejected_with_plain_errors() {
    let (peer, files, opened) = setup(Options::default(), timings()).await;
    let movie = request(files.url("movie.mp4"), false);
    peer.set(Hook::FailLoad);
    let error = opened.handle.load(movie.clone()).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::Rejected);
    assert!(error.message.contains("cannot play \"Holiday\""));
    let error = opened
        .handle
        .load(request(files.url("missing.mp4"), false))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Rejected);
    let unreachable = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/movie.mp4", unreachable.local_addr().unwrap());
    let reset = tokio::task::spawn_local(async move {
        let (mut socket, _) = unreachable.accept().await.unwrap();
        request_line(&mut socket).await;
    });
    let error = opened.handle.load(request(url, false)).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::Rejected);
    reset.await.unwrap();
    opened.handle.load(movie).await.unwrap();
    opened.handle.close().await;
}

#[tokio::test(flavor = "local")]
async fn heartbeat_ping_pong_and_silence_close_with_pending_request() {
    let mut timings = timings();
    timings.ping = Duration::from_millis(50);
    timings.dead = Duration::from_millis(350);
    let (peer, files, mut opened) = setup(Options::default(), timings).await;
    opened
        .handle
        .load(request(files.url("movie.mp4"), false))
        .await
        .unwrap();
    playback(&mut opened, PlaybackState::Playing).await;
    until(|| count(&peer, HEARTBEAT, "PING") > 0 && count(&peer, HEARTBEAT, "PONG") > 0).await;
    peer.set(Hook::Silent);
    let pending = tokio::task::spawn_local(opened.handle.pause());
    closed(&mut opened, false, "was lost").await;
    assert_eq!(pending.await.unwrap().unwrap_err().code, ErrorCode::Closed);
}

#[tokio::test(flavor = "local")]
async fn dropped_socket_closes_once_and_handle_drop_cuts_the_line() {
    let (peer, _, mut opened) = setup(Options::default(), timings()).await;
    peer.set(Hook::Drop);
    closed(&mut opened, false, "was lost").await;
    opened.handle.close().await;
    opened.handle.close().await;

    let (peer, _, opened) = setup(Options::default(), timings()).await;
    drop(opened.handle);
    until(|| peer.state().disconnected).await;
}

#[tokio::test(flavor = "local")]
async fn fixed_volume_and_unreachable_receiver_give_plain_errors() {
    let (peer, _, opened) = setup(
        Options {
            fixed_volume: true,
            ..Options::default()
        },
        timings(),
    )
    .await;
    assert!(
        opened
            .handle
            .set_volume(0.5)
            .await
            .unwrap_err()
            .message
            .contains("cannot be changed")
    );
    assert!(
        opened
            .handle
            .set_muted(true)
            .await
            .unwrap_err()
            .message
            .contains("cannot be changed")
    );
    assert_eq!(count(&peer, RECEIVER, "SET_VOLUME"), 0);
    opened.handle.close().await;
    let port = peer.port;
    drop(peer);
    let result = driver(timings()).connect(receiver_for(port), None).await;
    let Err(error) = result else {
        panic!("closed port accepted a connection")
    };
    assert_eq!(error.code, ErrorCode::Unreachable);
    assert!(error.message.contains("Mock TV could not be reached"));
}

#[tokio::test(flavor = "local")]
async fn probe_checks_cast_tls_and_reads_loopback_setup_info() {
    let peer = MockDevice::start(Options::default()).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let info_port = listener.local_addr().unwrap().port();
    let http = tokio::task::spawn_local(async move {
        for n in 0..2 {
            let (mut socket, _) = listener.accept().await.unwrap();
            if n == 0 {
                assert_eq!(
                    request_line(&mut socket).await,
                    "GET /setup/eureka_info?params=name,device_info HTTP/1.1"
                );
            } else {
                let mut hello = [0; 1024];
                assert!(socket.read(&mut hello).await.unwrap() > 0);
            }
            let body = r#"{"name":"Bedroom TV","ssdp_udn":"01234567-89ab-cdef-0123-456789abcdef","device_info":{"model_name":"Chromecast","manufacturer":"Google Inc.","capabilities":{"display_supported":true}}}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        }
    });
    let client = Client::default();
    let found = probe(&client, "127.0.0.1", peer.port, Some(info_port), timings())
        .await
        .unwrap();
    assert_eq!(found.id, "cast:0123456789abcdef0123456789abcdef");
    assert_eq!(found.name, "Bedroom TV");
    assert_eq!(found.kind, farscreen_model::ReceiverKind::Tv);
    assert_eq!(found.manufacturer.as_deref(), Some("Google Inc."));
    assert!(
        probe(&client, "127.0.0.1", info_port, Some(info_port), timings())
            .await
            .is_none()
    );
    http.await.unwrap();
    assert!(
        probe(&client, "127.0.0.1", info_port, Some(info_port), timings())
            .await
            .is_none()
    );
}

#[tokio::test(flavor = "local")]
async fn cancelled_connect_and_probe_release_their_sockets() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let driver = driver(timings());
    drop(driver.probe("127.0.0.1".into()));
    abort_after_client_hello(&listener, driver.connect(receiver_for(port), None)).await;
    abort_after_client_hello(&listener, async move {
        probe(&Client::default(), "127.0.0.1", port, Some(port), timings()).await
    })
    .await;
}

async fn abort_after_client_hello<T: 'static>(
    listener: &TcpListener,
    operation: impl Future<Output = T> + 'static,
) {
    let task = tokio::task::spawn_local(operation);
    let (mut socket, _) = timeout(WAIT, listener.accept()).await.unwrap().unwrap();
    let mut hello = [0; 4096];
    assert!(socket.read(&mut hello).await.unwrap() > 0);
    task.abort();
    assert!(matches!(task.await, Err(error) if error.is_cancelled()));
    let eof = timeout(WAIT, async {
        loop {
            match socket.read(&mut hello).await {
                Ok(0) => break true,
                Ok(_) => {}
                Err(error) => break error.kind() == std::io::ErrorKind::ConnectionReset,
            }
        }
    })
    .await
    .unwrap();
    assert!(eof);
}
