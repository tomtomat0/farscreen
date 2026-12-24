//! Cases of `test/streams/service.test.ts`, with the fakes of core instead of sockets.

mod common;

use common::*;
use farscreen_core::testing::{
    FakeEngine, FakeHttp, PipelineCall, VISITOR, fake_deps, read_body, settle,
};
use farscreen_core::{
    AudioParams, Body, ByteStream, DlnaFeatures, EngineCapabilities, EngineInput, HttpReply,
    LiveContainer, LiveFormat, LiveStream, LiveStreamEvent, LiveStreamRequest, LiveStreamService,
    MediaPacket, Opened, PipelineChange, PipelineEvent, PipelineOutput, Shown, VideoParams,
};
use farscreen_model::{ErrorCode, FarscreenError};
use farscreen_streams::aac::AacConfig;
use farscreen_streams::fmp4::{self, Mp4Tracks};
use farscreen_streams::{LiveDeps, LiveOptions, LiveStreams};
use futures_util::{FutureExt, StreamExt};
use http::{HeaderMap, HeaderValue, Method, StatusCode};
use std::rc::Rc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::spawn_local;

struct Env {
    live: Rc<LiveStreams>,
    http: Rc<FakeHttp>,
    engine: Rc<FakeEngine>,
}

fn setup(options: LiveOptions) -> Env {
    let (base, _, _) = fake_deps();
    let (http, engine) = (FakeHttp::new(), FakeEngine::new());
    let deps = LiveDeps {
        base,
        http: http.clone(),
        engine: engine.clone(),
    };
    Env {
        live: LiveStreams::with_options(deps, options),
        http,
        engine,
    }
}

const MP4: LiveFormat = LiveFormat::Http {
    container: LiveContainer::Mp4,
    video: true,
    audio: true,
};
const TS: LiveFormat = LiveFormat::Http {
    container: LiveContainer::MpegTs,
    video: true,
    audio: true,
};
const HLS: LiveFormat = LiveFormat::Hls {
    segments: LiveContainer::Mp4,
    video: true,
    audio: true,
};

fn request(format: LiveFormat) -> LiveStreamRequest {
    LiveStreamRequest {
        paused: false,
        format,
        input: EngineInput::Desktop {
            source_id: "screen:0:0".into(),
            audio: true,
        },
        video: Some(VideoParams {
            max_width: 1920,
            max_height: 1080,
            max_fps: 30,
            bitrate_kbps: 4000,
            motion: false,
            underscan_percent: 0.0,
        }),
        audio: Some(AudioParams {
            bitrate_kbps: 128,
            mute_local: false,
        }),
    }
}

type Live = Opened<dyn LiveStream, LiveStreamEvent>;

struct Started {
    live: Live,
    to: mpsc::Sender<MediaPacket>,
    pipeline: Rc<farscreen_core::testing::FakePipeline>,
}

fn sender(env: &Env) -> mpsc::Sender<MediaPacket> {
    let pipeline = env.engine.last();
    let output = pipeline.output.borrow();
    match &*output {
        PipelineOutput::Packets {
            to,
            key_frame_every,
        } => {
            assert_eq!(*key_frame_every, Duration::from_secs(1));
            to.clone()
        }
        other => panic!("{other:?}"),
    }
}

async fn feed(to: &mpsc::Sender<MediaPacket>, packets: Vec<MediaPacket>) {
    for packet in packets {
        to.send(packet).await.unwrap();
    }
    settle().await;
}

/// Creates a stream and feeds it its first second.
async fn start(env: &Env, format: LiveFormat) -> Started {
    let pending = spawn_local(env.live.create(request(format)));
    settle().await;
    let to = sender(env);
    feed(&to, interleaved(0, true, true)).await;
    let live = pending.await.unwrap().unwrap();
    Started {
        live,
        to,
        pipeline: env.engine.last(),
    }
}

fn events(live: &mut Live) -> Vec<LiveStreamEvent> {
    farscreen_core::testing::drain(&mut live.events)
}

fn clients(events: &[LiveStreamEvent]) -> Vec<usize> {
    (events.iter())
        .filter_map(|e| match e {
            LiveStreamEvent::Clients(n) => Some(*n),
            _ => None,
        })
        .collect()
}

fn live_body(reply: HttpReply) -> ByteStream {
    match reply.body {
        Body::Live(body) => body,
        other => panic!("not live: {other:?}"),
    }
}

/// What the body has now, and whether it ended.
fn take_now(body: &mut ByteStream) -> (Vec<u8>, bool) {
    let mut data = Vec::new();
    loop {
        match body.next().now_or_never() {
            Some(Some(Ok(part))) => data.extend_from_slice(&part),
            Some(Some(Err(_)) | None) => return (data, true),
            None => return (data, false),
        }
    }
}

fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in pairs {
        map.insert(*name, HeaderValue::from_static(value));
    }
    map
}

fn header_text(reply: &HttpReply, name: &str) -> Option<String> {
    let value = reply.headers.get(name)?;
    Some(value.to_str().unwrap().to_owned())
}

fn tracks(video: bool, width: u32) -> Mp4Tracks {
    Mp4Tracks {
        video: video.then(|| (*config(width)).clone()),
        audio: Some(AacConfig::stereo(48000)),
    }
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn live_mp4_late_joiner_gets_header_and_latest_group_of_pictures_a_new_size_ends_it() {
    let env = setup(LiveOptions::default());
    let mut s = start(&env, MP4).await;
    let stream = s.live.handle.clone();
    assert_eq!(
        stream.mime(),
        "video/mp4; codecs=\"avc1.64002a, mp4a.40.2\""
    );
    feed(&s.to, interleaved(1, true, true)).await;
    let url = stream.url_for(Some(VISITOR));
    assert_ne!(url, stream.url_for(Some(VISITOR)));
    events(&mut s.live);
    let reply = (env.http)
        .request(Method::GET, &url, headers(&[("range", "bytes=0-")]))
        .await
        .unwrap();
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(header_text(&reply, "content-length"), None);
    assert_eq!(header_text(&reply, "transfer-encoding"), None);
    assert_eq!(
        header_text(&reply, "access-control-allow-origin").as_deref(),
        Some("*")
    );
    let mut body = live_body(reply);
    let (data, ended) = take_now(&mut body);
    assert!(!ended);
    let init = fmp4::init_segment(&tracks(true, 1920));
    assert!(data.starts_with(&init), "begins with the init segment");
    let first = &data[init.len()..];
    let size = u32_at(first, 0) as usize + u32_at(first, u32_at(first, 0) as usize) as usize;
    let (_, runs) = read_fragment(&first[..size]);
    assert_eq!(
        runs[0].base, 90000,
        "the kept group of pictures begins at one second"
    );
    assert!(runs[0].samples[0].1);
    let seen = events(&mut s.live);
    assert_eq!(clients(&seen), [1]);
    // Every request names who asked, so a session can tell its own receiver from others.
    assert!(
        seen.iter()
            .any(|e| matches!(e, LiveStreamEvent::Fetched(a) if *a == VISITOR))
    );

    // The same parameter sets go on in the same answer.
    feed(&s.to, interleaved(2, true, true)).await;
    let (more, ended) = take_now(&mut body);
    assert!(!more.is_empty() && !ended);

    // A changed picture size cannot be continued: the answer ends and sessions are told.
    feed(&s.to, second(3, true, true, 640, 300)).await;
    let (_, ended) = take_now(&mut body);
    assert!(ended);
    let seen = events(&mut s.live);
    assert!(
        seen.iter()
            .any(|e| matches!(e, LiveStreamEvent::Reload(None)))
    );
    assert_eq!(clients(&seen), [0]);
    stream.stop().await;
    assert!(s.pipeline.stopped.get());
    assert!(s.pipeline.calls.borrow().contains(&PipelineCall::Stop));
    assert_eq!(
        env.http.get(&url).await.unwrap().status,
        StatusCode::NOT_FOUND
    );
    assert!(matches!(
        events(&mut s.live).last(),
        Some(LiveStreamEvent::Ended(None))
    ));
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn live_endpoint_head_options_resumed_range_post() {
    let env = setup(LiveOptions::default());
    let s = start(&env, MP4).await;
    let url = s.live.handle.url_for(None);
    let call = |method: Method, pairs: &[(&'static str, &'static str)]| {
        let (http, url, headers) = (env.http.clone(), url.clone(), headers(pairs));
        async move { http.request(method, &url, headers).await.unwrap() }
    };
    let head = call(Method::HEAD, &[]).await;
    assert_eq!(head.status, StatusCode::OK);
    assert!(
        header_text(&head, "content-type")
            .unwrap()
            .starts_with("video/mp4")
    );
    assert!(matches!(head.body, Body::Empty));
    assert_eq!(
        call(Method::OPTIONS, &[]).await.status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        call(Method::POST, &[]).await.status,
        StatusCode::METHOD_NOT_ALLOWED
    );
    let resumed = call(Method::GET, &[("range", "bytes=500-")]).await;
    assert_eq!(resumed.status, StatusCode::RANGE_NOT_SATISFIABLE);
    let dlna = call(Method::HEAD, &[("getcontentfeatures.dlna.org", "1")]).await;
    let features = header_text(&dlna, "contentfeatures.dlna.org").unwrap();
    let live = DlnaFeatures {
        live: true,
        ..DlnaFeatures::default()
    };
    assert_eq!(features, live.header());
    assert!(features.starts_with("DLNA.ORG_OP=00;DLNA.ORG_CI=1;DLNA.ORG_FLAGS=0950"));
    assert_eq!(
        header_text(&dlna, "transfermode.dlna.org").as_deref(),
        Some("Streaming")
    );
    s.live.handle.stop().await;
    s.live.handle.stop().await;
    assert_eq!(call(Method::GET, &[]).await.status, StatusCode::NOT_FOUND);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_receiver_that_stops_reading_is_disconnected_and_reported() {
    let env = setup(LiveOptions::default());
    let mut s = start(&env, MP4).await;
    let reply = env.http.get(&s.live.handle.url_for(None)).await.unwrap();
    // Read nothing from it.
    let mut body = live_body(reply);
    events(&mut s.live);
    let mut reload = None;
    for n in 1..40 {
        feed(&s.to, second(n, true, true, 1920, 30_000)).await;
        let seen = events(&mut s.live);
        reload = seen
            .into_iter()
            .find(|e| matches!(e, LiveStreamEvent::Reload(_)));
        if reload.is_some() {
            break;
        }
    }
    assert!(matches!(reload, Some(LiveStreamEvent::Reload(Some(a))) if a == VISITOR));
    // The queue is gone at once; the server gets an error and cuts the connection.
    assert!(matches!(body.next().now_or_never(), Some(Some(Err(_)))));
    s.live.handle.stop().await;
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn mpeg_ts_over_http_starts_with_tables_and_parses() {
    let env = setup(LiveOptions::default());
    let s = start(&env, TS).await;
    assert_eq!(s.live.handle.mime(), "video/mp2t");
    for n in 1..3 {
        feed(&s.to, interleaved(n, true, true)).await;
    }
    let mut body = live_body(env.http.get(&s.live.handle.url_for(None)).await.unwrap());
    feed(&s.to, interleaved(3, true, true)).await;
    let (data, _) = take_now(&mut body);
    let ts = read_ts(&data).unwrap();
    assert_eq!(ts.first_pids[..2], [0, 0x1000]);
    assert!(ts.pes.len() > 60);
    s.live.handle.stop().await;
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn hls_waits_for_segments_serves_playlist_init_and_segments_marks_restarts() {
    let env = setup(LiveOptions::default());
    let s = start(&env, HLS).await;
    let url = s.live.handle.url_for(None);
    assert!(
        url.ends_with("/index.m3u8") && url.contains("/hls/"),
        "{url}"
    );
    assert_eq!(s.live.handle.mime(), "application/vnd.apple.mpegurl");
    let waiting = spawn_local({
        let (http, url) = (env.http.clone(), url.clone());
        async move { http.get(&url).await.unwrap() }
    });
    for n in 1..5 {
        feed(&s.to, interleaved(n, true, true)).await;
    }
    let list = waiting.await.unwrap();
    assert_eq!(list.status, StatusCode::OK);
    let text = read_body(list.body).await.unwrap();
    assert_eq!(
        String::from_utf8_lossy(&text),
        "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:3\n#EXT-X-MEDIA-SEQUENCE:0\n\
         #EXT-X-DISCONTINUITY-SEQUENCE:0\n#EXT-X-INDEPENDENT-SEGMENTS\n#EXT-X-MAP:URI=\"init.mp4\"\n\
         #EXTINF:2.000,\nseg-0.m4s\n#EXTINF:2.000,\nseg-1.m4s\n"
    );
    let file = |name: &str, pairs: &[(&'static str, &'static str)]| {
        let (http, headers) = (env.http.clone(), headers(pairs));
        let url = url.replace("index.m3u8", name);
        async move { http.request(Method::GET, &url, headers).await.unwrap() }
    };
    let init = file("init.mp4", &[]).await;
    assert_eq!(
        header_text(&init, "content-type").as_deref(),
        Some("video/mp4")
    );
    assert_eq!(
        read_body(init.body).await.unwrap(),
        fmp4::init_segment(&tracks(true, 1920))
    );
    let part = file("seg-1.m4s", &[("range", "bytes=0-1")]).await;
    assert_eq!(part.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(read_body(part.body).await.unwrap().len(), 2);
    assert_eq!(file("seg-9.m4s", &[]).await.status, StatusCode::NOT_FOUND);
    for n in 5..8 {
        feed(&s.to, second(n, true, true, 640, 300)).await;
    }
    let next = read_body(env.http.get(&url).await.unwrap().body)
        .await
        .unwrap();
    let next = String::from_utf8_lossy(&next);
    let tail = "seg-2.m4s\n#EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"init-1.mp4\"\n#EXTINF:2.000,\nseg-3.m4s\n";
    assert!(next.ends_with(tail), "{next}");
    let init = read_body(file("init-1.mp4", &[]).await.body).await.unwrap();
    assert_eq!(init, fmp4::init_segment(&tracks(true, 640)));
    s.live.handle.stop().await;
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn hls_a_receiver_that_loads_the_playlist_again_soon_after_is_reported_as_fetching() {
    let options = LiveOptions {
        playlist_wait: Duration::from_secs(5),
        ..LiveOptions::default()
    };
    let env = setup(options);
    let mut s = start(&env, HLS).await;
    for n in 1..5 {
        feed(&s.to, interleaved(n, true, true)).await;
    }
    events(&mut s.live);
    let began = tokio::time::Instant::now();
    let url = s.live.handle.url_for(Some(VISITOR));
    let mut counts = Vec::new();
    let mut fetches = 0;
    let mut get = async |url: &str, s: &mut Started| {
        env.http.get(url).await.unwrap();
        let seen = events(&mut s.live);
        counts.extend(clients(&seen));
        fetches += seen
            .iter()
            .filter(|e| matches!(e, LiveStreamEvent::Fetched(a) if *a == VISITOR))
            .count();
    };
    get(&url, &mut s).await;
    get(&url.replace("index.m3u8", "init.mp4"), &mut s).await;
    // Loaded again within the time it still counts as a client (a reconnect, a resume).
    s.live.handle.url_for(Some(VISITOR));
    get(&url, &mut s).await;
    get(&url, &mut s).await;
    assert_eq!(counts, [1, 1]);
    assert_eq!(fetches, 4);
    assert!(
        began.elapsed() < Duration::from_secs(4),
        "no playlist request waited"
    );
    s.live.handle.stop().await;
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn hls_playlist_waits_twelve_seconds_then_asks_to_retry_and_clients_expire() {
    let env = setup(LiveOptions::default());
    let mut s = start(&env, HLS).await;
    let url = s.live.handle.url_for(Some(VISITOR));
    let began = tokio::time::Instant::now();
    let reply = env.http.get(&url).await.unwrap();
    assert_eq!(began.elapsed(), Duration::from_secs(12));
    assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(header_text(&reply, "retry-after").as_deref(), Some("1"));
    assert_eq!(clients(&events(&mut s.live)), [1]);
    tokio::time::sleep(Duration::from_secs(21)).await;
    assert_eq!(clients(&events(&mut s.live)), [0]);
    s.live.handle.stop().await;
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn create_failures_timeout_close_while_starting() {
    let options = LiveOptions {
        init_timeout: Duration::from_millis(30),
        ..LiveOptions::default()
    };
    let env = setup(options);
    let error = env.live.create(request(MP4)).await.err().unwrap();
    assert_eq!(error.code, ErrorCode::Internal);
    assert!(env.engine.last().stopped.get());

    let gone = spawn_local(env.live.create(request(MP4)));
    settle().await;
    let cause = FarscreenError::new(ErrorCode::SourceGone, "The window is gone.");
    let pipeline = env.engine.last();
    pipeline
        .events
        .send(PipelineEvent::Stopped(Some(Rc::new(cause))));
    let error = gone.await.unwrap().err().unwrap();
    assert_eq!(
        error.code,
        ErrorCode::SourceGone,
        "the source ended while starting"
    );

    env.engine
        .start_answers
        .fail(ErrorCode::Busy, "No encoder.");
    let error = env.live.create(request(MP4)).await.err().unwrap();
    assert_eq!(
        (error.code, error.message.as_str()),
        (ErrorCode::Busy, "No encoder.")
    );

    let closed = spawn_local(env.live.create(request(MP4)));
    settle().await;
    env.live.close().await;
    let error = closed.await.unwrap().err().unwrap();
    assert_eq!(error.code, ErrorCode::Cancelled);
    assert!(env.engine.last().stopped.get());
    let error = env.live.create(request(MP4)).await.err().unwrap();
    assert_eq!(error.code, ErrorCode::Cancelled);
    assert_eq!(env.engine.running(), 0);

    let mut nothing = request(MP4);
    nothing.input = EngineInput::Audio;
    nothing.audio = None;
    let env = setup(LiveOptions::default());
    let error = env.live.create(nothing).await.err().unwrap();
    assert_eq!(error.code, ErrorCode::Invalid);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn ended_capture_closed_versus_failure_and_stop() {
    let env = setup(LiveOptions::default());
    let mut a = start(&env, MP4).await;
    events(&mut a.live);
    let gone = FarscreenError::new(ErrorCode::SourceGone, "gone");
    a.pipeline
        .events
        .send(PipelineEvent::Stopped(Some(Rc::new(gone))));
    settle().await;
    let seen = events(&mut a.live);
    assert!(
        matches!(&seen[..], [LiveStreamEvent::Ended(Some(e))] if e.code == ErrorCode::SourceGone)
    );
    assert_eq!(
        env.http
            .get(&a.live.handle.url_for(None))
            .await
            .unwrap()
            .status,
        StatusCode::NOT_FOUND
    );

    let mut b = start(&env, MP4).await;
    events(&mut b.live);
    let boom = FarscreenError::new(ErrorCode::Internal, "boom");
    b.pipeline
        .events
        .send(PipelineEvent::Stopped(Some(Rc::new(boom))));
    settle().await;
    let seen = events(&mut b.live);
    assert!(matches!(&seen[..], [LiveStreamEvent::Ended(Some(e))] if e.message == "boom"));

    let mut c = start(&env, MP4).await;
    events(&mut c.live);
    c.live.handle.stop().await;
    assert!(matches!(
        &events(&mut c.live)[..],
        [LiveStreamEvent::Ended(None)]
    ));
}

/// Whoever shows the stream has to name what is in it.
#[tokio::test(flavor = "local", start_paused = true)]
async fn what_the_desktop_shares_after_its_dialog_is_passed_on() {
    let env = setup(LiveOptions::default());
    let mut s = start(&env, MP4).await;
    events(&mut s.live);
    let shown = Shown {
        source_id: "screen:portal".into(),
        instead_of: Some("screen:portal-virtual".into()),
    };
    s.pipeline.events.send(PipelineEvent::Shows(shown.clone()));
    settle().await;
    let seen = events(&mut s.live);
    assert!(matches!(&seen[..], [LiveStreamEvent::Shows(now)] if *now == shown));
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn mime_follows_a_picture_that_goes() {
    let env = setup(LiveOptions::default());
    let mut s = start(&env, MP4).await;
    let stream = s.live.handle.clone();
    let mut body = live_body(env.http.get(&stream.url_for(None)).await.unwrap());
    feed(&s.to, interleaved(1, true, true)).await;
    assert!(!take_now(&mut body).0.is_empty());
    assert!(stream.has_video());
    events(&mut s.live);
    let change = PipelineChange {
        video: Some(None),
        ..PipelineChange::default()
    };
    stream.update(change.clone());
    assert_eq!(stream.mime(), "audio/mp4; codecs=\"mp4a.40.2\"");
    assert!(!stream.has_video());
    assert!(
        s.pipeline
            .calls
            .borrow()
            .contains(&PipelineCall::Update(change))
    );
    feed(&s.to, second(2, false, true, 1920, 300)).await;
    let (_, ended) = take_now(&mut body);
    assert!(ended, "a receiver that played the picture loads again");
    assert!(
        events(&mut s.live)
            .iter()
            .any(|e| matches!(e, LiveStreamEvent::Reload(None)))
    );
    let mut fresh = live_body(env.http.get(&stream.url_for(None)).await.unwrap());
    let (data, _) = take_now(&mut fresh);
    let init = fmp4::init_segment(&tracks(false, 0));
    assert!(data.starts_with(&init), "a new receiver gets sound alone");

    // The picture comes back with a new source.
    let input = EngineInput::Desktop {
        source_id: "window:1".into(),
        audio: true,
    };
    let back = PipelineChange {
        input: Some(input),
        video: Some(request(MP4).video),
        audio: None,
    };
    stream.update(back);
    assert!(stream.has_video());
    feed(&s.to, interleaved(3, true, true)).await;
    assert_eq!(
        stream.mime(),
        "video/mp4; codecs=\"avc1.64002a, mp4a.40.2\""
    );
    stream.stop().await;
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn pick_format_honours_the_order_of_the_driver_and_what_the_engine_can_make() {
    let env = setup(LiveOptions::default());
    let can = EngineCapabilities {
        video: true,
        system_audio: true,
    };
    let cannot = EngineCapabilities {
        video: false,
        system_audio: true,
    };
    let nothing = LiveFormat::Hls {
        segments: LiveContainer::Mp4,
        video: false,
        audio: false,
    };
    let sound = LiveFormat::Hls {
        segments: LiveContainer::MpegTs,
        video: false,
        audio: true,
    };
    let mirror = LiveFormat::AirplayMirror { audio: true };
    assert_eq!(
        env.live.pick_format(&[nothing.clone(), MP4], &can),
        Some(MP4)
    );
    assert_eq!(
        env.live.pick_format(&[MP4, TS, sound.clone()], &cannot),
        Some(sound)
    );
    assert_eq!(
        env.live.pick_format(std::slice::from_ref(&mirror), &cannot),
        None
    );
    assert_eq!(
        env.live.pick_format(&[mirror.clone(), TS], &can),
        Some(mirror)
    );
    assert_eq!(
        env.live.pick_format(&[LiveFormat::WebRtc], &cannot),
        Some(LiveFormat::WebRtc)
    );
    assert_eq!(env.live.pick_format(&[], &can), None);
}

/// Else the receiver would get the screen as it is while it loads.
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_stream_that_starts_paused_has_its_pipeline_do_so() {
    let env = setup(LiveOptions::default());
    for paused in [false, true] {
        let asked = LiveStreamRequest {
            paused,
            ..request(TS)
        };
        let pending = spawn_local(env.live.create(asked));
        settle().await;
        assert_eq!(env.engine.last().started_paused, paused);
        drop(pending);
    }
}
