//! Engine, receivers, streams and the queue.

use super::*;
use farscreen_model::{DiscoverySource, MediaItem, PlaybackState, Receiver, RepeatMode, RtcSignal};

const WANT: Want = Want {
    video: true,
    audio: true,
};
const VIDEO: VideoParams = VideoParams {
    max_width: 1920,
    max_height: 1080,
    max_fps: 30,
    bitrate_kbps: 4500,
    motion: false,
    underscan_percent: 0.0,
};

fn desktop() -> PipelineSpec {
    PipelineSpec {
        paused: false,
        input: EngineInput::Desktop {
            source_id: SCREEN.into(),
            audio: true,
        },
        video: Some(VIDEO),
        audio: None,
        output: PipelineOutput::Rtc,
    }
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn the_engine_starts_changes_and_stops_pipelines() {
    let fake = FakeEngine::new();
    let engine: Rc<dyn EngineClient> = fake.clone();
    assert_eq!(engine.known_capabilities(), None);
    assert!(engine.capabilities().await.video);
    assert!(engine.known_capabilities().is_some());

    let mut opened = engine.start(desktop()).await.unwrap();
    let pipeline = fake.last();
    opened.handle.update(PipelineChange {
        input: Some(EngineInput::Audio),
        video: Some(None),
        ..Default::default()
    });
    opened.handle.set_paused(true);
    opened.handle.request_key_frame();
    opened.handle.signal(RtcSignal::EndOfCandidates);
    opened.handle.player(PlayerAction::Seek(3.0));
    assert_eq!(*pipeline.input.borrow(), EngineInput::Audio);
    assert_eq!(pipeline.video.get(), None);
    let connected = PipelineEvent::Link(RtcLink::Connected);
    pipeline.events.send(connected);
    opened.handle.stop().await;
    assert_eq!(pipeline.calls.borrow().len(), 6);
    let events = drain(&mut opened.events);
    assert!(matches!(
        events[..],
        [PipelineEvent::Link(_), PipelineEvent::Stopped(None)]
    ));

    // The caller gives up while the pipeline starts. It must not stay behind.
    let held = fake.start_answers.hold();
    let start = tokio::time::timeout(Duration::from_secs(1), engine.start(desktop()));
    assert!(start.await.is_err());
    assert!(held.is_cancelled());
    assert_eq!(fake.running(), 0);
    fake.start_answers
        .fail(ErrorCode::SourceGone, "The window was closed.");
    let error = engine.start(desktop()).await.err().unwrap();
    assert_eq!(error.code, ErrorCode::SourceGone);

    // Standby refuses from the call on, not from the await.
    let kept = engine.start(desktop()).await.unwrap();
    let stopping = engine.stop_all();
    assert!(engine.start(desktop()).await.is_err());
    stopping.await;
    assert_eq!(fake.running(), 0);
    engine.allow_start();
    let again = engine.start(desktop()).await.unwrap();
    assert_eq!(fake.running(), 1);
    drop((kept, again));
    assert_eq!(fake.running(), 0);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn previews_thumbnails_and_sources_are_announced() {
    let fake = FakeEngine::new();
    let engine: Rc<dyn EngineClient> = fake.clone();
    let mut previews = engine.previews().subscribe();
    engine.set_preview_sources(&[SCREEN.into()], Duration::from_secs(1), 480);
    assert_eq!(*fake.preview_sources.borrow(), [SCREEN]);
    for _ in 0..3 {
        fake.set_preview(SCREEN, Bytes::from_static(b"jpeg"));
    }
    fake.set_preview(WINDOW, Bytes::new());
    let versions: Vec<_> = drain(&mut previews).iter().map(|p| p.version).collect();
    assert_eq!(versions, [3, 1]);
    assert_eq!(engine.preview(SCREEN).unwrap().0, "jpeg");

    let fake = FakeSources::new(capture_sources());
    let sources: Rc<dyn SourcesService> = fake.clone();
    let mut changes = sources.events().subscribe();
    sources.set_watching(true);
    assert!(fake.watching.get());
    assert_eq!(sources.refresh().await.len(), 2);
    fake.set(Vec::new());
    assert_eq!(drain(&mut changes), [()]);
    assert!(sources.list().is_empty());
    let jpeg = Bytes::from_static(b"t");
    fake.thumbnails.borrow_mut().insert(WINDOW.into(), jpeg);
    assert_eq!(sources.thumbnail(WINDOW).unwrap(), "t");
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn the_registry_tells_who_comes_and_goes() {
    let fake = FakeRegistry::new();
    let registry: Rc<dyn ReceiverRegistry> = fake.clone();
    let mut events = registry.events().subscribe();
    let draft = receiver_draft("tv", ReceiverFamily::Cast);
    registry.upsert(draft, DiscoverySource::Mdns);
    registry.mark_offline("tv");
    registry.set_in_use("tv", true);
    fake.paired.borrow_mut().insert("tv".into());
    registry.refresh_paired("tv");
    let tv = registry.get("tv").unwrap();
    assert!(tv.paired && !tv.online && fake.in_use.borrow().contains("tv"));
    registry.remove("tv");
    assert!(registry.list().is_empty());
    use RegistryEvent::{Changed, Offline, Online};
    let events = drain(&mut events);
    let expected = matches!(events[..], [Online(_), Offline(_), Changed]);
    assert!(expected, "{events:?}");
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn drivers_find_pair_and_connect() {
    let cast = FakeDriver::new(ReceiverFamily::Cast);
    let drivers = Drivers {
        browser: FakeDriver::new(ReceiverFamily::Browser),
        cast: cast.clone(),
        dlna: FakeDriver::new(ReceiverFamily::Dlna),
        airplay: FakeDriver::new(ReceiverFamily::Airplay),
    };
    for family in ReceiverFamily::ALL {
        assert_eq!(drivers.get(*family).family(), *family);
    }
    assert_eq!(drivers.all().len(), 4);
    let driver = drivers.get(ReceiverFamily::Cast).clone();
    let tv = receiver("tv", ReceiverFamily::Cast);

    let service = MdnsService {
        kind: driver.mdns_types()[0].into(),
        name: "TV".into(),
        host: "tv.local".into(),
        addresses: Vec::new(),
        port: 1,
        txt: [("id".into(), "tv".into())].into(),
    };
    assert_eq!(driver.draft_from_mdns(&service, None).unwrap().id, "tv");
    assert_eq!(driver.id_from_mdns("_x._tcp.local", "TV"), None);
    assert!(driver.ssdp_targets().is_empty());
    let draft = receiver_draft("tv", ReceiverFamily::Cast);
    cast.probed.borrow_mut().push(draft);
    assert_eq!(driver.probe("10.0.0.9".into()).await.unwrap().len(), 1);
    let device = SsdpDevice {
        address: VISITOR,
        location: String::new(),
        target: String::new(),
        usn: String::new(),
        server: String::new(),
        headers: Default::default(),
    };
    assert!(driver.draft_from_ssdp(device).await.unwrap().is_some());

    let sound = Want {
        video: false,
        ..WANT
    };
    let sound_only = LiveFormat::Http {
        container: LiveContainer::Mp4,
        video: false,
        audio: true,
    };
    assert_eq!(driver.live_formats(&tv, sound), [sound_only]);
    assert_eq!(driver.live_limits(&tv), None);
    let support = driver.media_support(&tv, &media_item("a"));
    assert!(matches!(support, MediaSupport::Direct { .. }));

    cast.pairing_answers
        .fail(ErrorCode::AuthFailed, "That code is wrong.");
    let mut credential = None;
    for code in ["1111", "2222"] {
        let flow = driver.begin_pairing(tv.clone()).await.unwrap();
        credential = flow.submit(code.into()).await.ok();
    }
    assert!(credential.is_some());
    assert_eq!(*cast.codes.borrow(), ["1111", "2222"]);
    cast.connect_answers
        .fail(ErrorCode::Unreachable, "The TV does not answer.");
    assert!(driver.connect(tv.clone(), None).await.is_err());
    let opened = driver.connect(tv, credential.clone()).await.unwrap();
    assert_eq!(*cast.credentials.borrow(), [None, credential]);
    driver.dispose();
    drop(opened);
    assert!(cast.last().gone.get());
}

async fn connect(driver: &Rc<FakeDriver>) -> Opened<dyn ReceiverConnection, ConnectionEvent> {
    let receiver = receiver("tv", driver.family());
    driver.connect(receiver, None).await.unwrap()
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn connections_play_files_and_tell_what_happens() {
    let driver = FakeDriver::new(ReceiverFamily::Dlna);
    let mut opened = connect(&driver).await;
    let (tv, fake) = (opened.handle, driver.last());
    assert!(tv.features().subtitle);
    let request = load_request(&media_item("a"), 5.0);
    fake.load_answers
        .fail(ErrorCode::Rejected, "The TV refused the file.");
    assert!(tv.load(request.clone()).await.is_err());
    tv.load(request.clone()).await.unwrap();
    let controls = [
        tv.play(),
        tv.pause(),
        tv.seek(7.0),
        tv.set_subtitle(Some(1)),
        tv.stop(),
    ];
    for control in controls {
        control.await.unwrap();
    }
    use ConnectionCall::{Load, Muted, Pause, Play, Seek, Stop, Subtitle, Volume};
    let load = Load(Box::new(request));
    assert_eq!(fake.calls.take()[..2], [load.clone(), load]);

    // Volume does not wait for anything else.
    let held = fake.control_answers.hold();
    let play = tokio::task::spawn_local(tv.play());
    settle().await;
    tv.set_volume(0.5).await.unwrap();
    tv.set_muted(true).await.unwrap();
    held.release();
    play.await.unwrap().unwrap();
    assert_eq!(fake.calls.take(), [Play, Volume(0.5), Muted(true)]);
    for control in [tv.pause(), tv.seek(7.0), tv.set_subtitle(None), tv.stop()] {
        control.await.unwrap();
    }
    assert_eq!(fake.calls.take(), [Pause, Seek(7.0), Subtitle(None), Stop]);

    for (state, position) in [
        (PlaybackState::Playing, 1.0),
        (PlaybackState::Playing, 2.0),
        (PlaybackState::Ended, 100.0),
        (PlaybackState::Idle, 0.0),
    ] {
        let status = playback(state, position);
        fake.events.send(ConnectionEvent::Playback(status));
    }
    fake.close(true, "Somebody else took the TV.");
    let events = drain(&mut opened.events);
    assert_eq!(events.len(), 4, "{events:?}");
    assert!(events[3].is_last());
    assert_eq!(tv.play().await.unwrap_err().code, ErrorCode::Closed);
    tv.close().await;
    assert_eq!(opened.events.recv().await, None);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn live_links_carry_media_from_other_threads() {
    let driver = FakeDriver::new(ReceiverFamily::Airplay);
    let opened = connect(&driver).await;
    let (tv, fake) = (opened.handle, driver.last());

    let PcmLink { mut sound, sink } = tv.open_pcm(44_100, 352).await.unwrap();
    assert_eq!((sound.sample_rate, sound.block_frames), (44_100, 352));
    let thread = std::thread::spawn(move || {
        sound.writer.write(silence(0, 352));
        sound.writer.flush();
        sound.writer.write(silence(352, 352));
    });
    thread.join().unwrap();
    let written = fake.sinks.borrow()[0].written.take();
    assert_eq!((written.blocks.len(), written.flushes), (2, 1));
    assert_eq!(written.blocks[1].first_frame, 352);
    sink.close().await;
    assert!(fake.sinks.borrow()[0].closed.get());

    let want = MirrorFormat {
        width: 1920,
        height: 1080,
        fps: 60,
        max_video_kbps: 20_000,
    };
    fake.silent_mirror.set(true);
    let silent = tv.open_mirror(want, true).await.unwrap();
    assert!(silent.sound.is_none());
    fake.silent_mirror.set(false);
    let mut mirror = tv.open_mirror(want, true).await.unwrap();
    assert!(mirror.sound.is_some() && mirror.format == want);
    mirror.video.write(picture(true, MediaTime(0)));
    let sink = fake.sinks.borrow()[2].clone();
    assert!(sink.written.take().pictures[0].key);
    let wanted = MirrorEvent::KeyFrameWanted;
    sink.mirror.borrow().as_ref().unwrap().send(wanted);
    assert_eq!(mirror.events.recv().await, Some(wanted));
    mirror.sink.close().await;

    let mut channel = tv.open_rtc("s1".into(), WANT).await.unwrap();
    channel.handle.send(RtcSignal::EndOfCandidates);
    channel.handle.set_paused(true);
    let far = fake.channels.borrow()[0].clone();
    assert_eq!((far.sent.borrow().len(), far.paused.borrow().len()), (1, 1));
    let signal = RtcChannelEvent::Signal(RtcSignal::EndOfCandidates);
    far.events.send(signal);
    channel.handle.close();
    assert!(far.closed.get());
    assert_eq!(drain(&mut channel.events).len(), 2);
    assert_eq!(channel.events.recv().await, None);
}

/// A driver that can only connect: everything optional has an answer.
#[tokio::test(flavor = "local")]
async fn optional_methods_have_an_answer() {
    struct Plain;
    impl ReceiverDriver for Plain {
        fn family(&self) -> ReceiverFamily {
            ReceiverFamily::Dlna
        }
        fn live_formats(&self, _: &Receiver, _: Want) -> Vec<LiveFormat> {
            Vec::new()
        }
        fn media_support(&self, _: &Receiver, _: &MediaItem) -> MediaSupport {
            MediaSupport::Unsupported {
                reason: "No.".into(),
            }
        }
        fn connect(
            &self,
            _: Receiver,
            _: Option<StoredCredential>,
        ) -> Task<Result<Opened<dyn ReceiverConnection, ConnectionEvent>>> {
            unsupported()
        }
    }
    let driver: Rc<dyn ReceiverDriver> = Rc::new(Plain);
    let tv = receiver("tv", ReceiverFamily::Dlna);
    let error = driver.begin_pairing(tv.clone()).await.err().unwrap();
    assert_eq!(error.code, ErrorCode::Unsupported);
    assert!(driver.probe("x".into()).await.unwrap().is_empty());
    assert!(driver.connect(tv, None).await.is_err());
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn raop_opens_a_session_with_a_writer() {
    let fake = FakeRaop::new();
    let raop: Rc<dyn RaopClient> = fake.clone();
    let target = RaopTarget {
        host: "10.0.0.8".into(),
        port: 7000,
        name: "Kitchen".into(),
        txt: Default::default(),
        password: Some("hunter2".into()),
    };
    assert!(!format!("{target:?}").contains("hunter2"));
    assert!(raop.can_stream(&target.txt).is_ok());
    let needs = (RaopNeeds::Password, "It needs a password.".to_owned());
    *fake.needs.borrow_mut() = Some(needs.clone());
    assert_eq!(raop.can_stream(&target.txt), Err(needs));

    let opened = raop.open(target, 0.3, "Study PC".into()).await;
    let mut link = opened.unwrap();
    let speaker = fake.sessions.borrow()[0].clone();
    link.sound.writer.write(silence(0, 352));
    link.session.set_volume(0.6).await.unwrap();
    assert_eq!(*speaker.volumes.borrow(), [0.3, 0.6]);
    assert_eq!(speaker.written.take().blocks.len(), 1);
    let closed = RaopClosed {
        by_receiver: true,
        reason: "Somebody else plays.".into(),
    };
    speaker.events.send(closed.clone());
    assert_eq!(link.closed.recv().await, Some(closed));
    assert_eq!(link.closed.recv().await, None);
    link.session.close().await;
    assert!(speaker.closed.get());
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn live_streams_can_change_their_type() {
    let fake = FakeLive::new();
    let live: Rc<dyn LiveStreamService> = fake.clone();
    let hls = LiveFormat::Hls {
        segments: LiveContainer::MpegTs,
        video: true,
        audio: true,
    };
    let can = EngineCapabilities {
        video: true,
        system_audio: true,
    };
    let request = LiveStreamRequest {
        paused: false,
        format: live.pick_format(&[hls], &can).unwrap(),
        input: EngineInput::Audio,
        video: Some(VIDEO),
        audio: None,
    };
    let mut opened = live.create(request.clone()).await.unwrap();
    let (stream, far) = (opened.handle.clone(), fake.last());
    assert!(stream.is_hls() && stream.has_video());
    assert_ne!(stream.url_for(Some(VISITOR)), stream.url_for(None));
    assert_eq!(stream.mime(), "video/mp4");
    stream.update(PipelineChange {
        video: Some(None),
        ..Default::default()
    });
    *far.mime.borrow_mut() = "audio/mp4".into();
    assert_eq!(stream.mime(), "audio/mp4");
    assert!(!stream.has_video());
    stream.set_paused(true);
    stream.player(PlayerAction::Play);
    use LiveStreamEvent::{Clients, Ended, Fetched, Reload};
    for event in [
        Clients(1),
        Fetched(VISITOR),
        Reload(None),
        Clients(2),
        Fetched(VISITOR),
    ] {
        far.events.send(event);
    }
    stream.stop().await;
    let events = drain(&mut opened.events);
    let newest = matches!(
        events[..],
        [Reload(None), Clients(2), Fetched(_), Ended(None)]
    );
    assert!(newest, "{events:?}");
    assert!(stream.id() == "stream-1" && far.stopped.get());

    fake.create_answers.fail(ErrorCode::Internal, "No data.");
    assert!(live.create(request).await.is_err());
    assert!(fake.last().stopped.get());
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn the_queue_moves_on_and_prepares_files() {
    let fake = FakeMedia::new(vec![media_item("a")]);
    let media: Rc<dyn MediaLibrary> = fake.clone();
    let mut changes = media.events().subscribe();
    let paths = vec!["C:/b.mp4".into(), "C:/c.mkv".into()];
    assert_eq!(media.add(paths).await.unwrap()[1].id, "c");
    assert_eq!(drain(&mut changes), [()]);
    let next = |manual| media.next_item(manual).map(|i| i.id);
    media.set_current(Some("a"));
    assert_eq!(next(false).as_deref(), Some("b"));
    assert_eq!(media.previous_item(), None);
    media.set_repeat(RepeatMode::One);
    assert_eq!(next(false).as_deref(), Some("a"));
    assert_eq!(next(true).as_deref(), Some("b"));
    media.move_to("a", 9);
    media.remove("b");
    media.set_shuffle(true);
    media.set_subtitle(Some("s1"));
    let queue = media.queue();
    let ids: Vec<_> = queue.items.iter().map(|i| i.id.as_str()).collect();
    assert_eq!(ids, ["c", "a"]);
    assert!(queue.shuffle && queue.subtitle_id.is_some());
    assert_eq!(media.refresh_tools().await, media.tools());

    let tv = receiver("tv", ReceiverFamily::Dlna);
    let item = media.get("a").unwrap();
    let driver = FakeDriver::new(ReceiverFamily::Dlna);
    let prepare = || media.prepare(&item, &tv, driver.clone(), 12.0);
    let ready = prepare().await.unwrap();
    let PreparedMedia::Url { request, .. } = &ready else {
        panic!("{ready:?}")
    };
    assert_eq!(request.start_sec, Some(12.0));
    assert!(fake.prepared.borrow()[0].in_use);
    drop(ready);
    assert!(!fake.prepared.borrow()[0].in_use);
    *fake.how.borrow_mut() = Box::new(|item, _, start_sec| {
        let input = FileInput {
            path: item.path.clone().into(),
            ffmpeg: None,
            has_video: true,
            start_sec,
        };
        Some(PreparedMedia::Recapture { input })
    });
    let recapture = prepare().await.unwrap();
    assert!(matches!(recapture, PreparedMedia::Recapture { .. }));
    media.clear();
    assert!(media.queue().items.is_empty());
}
