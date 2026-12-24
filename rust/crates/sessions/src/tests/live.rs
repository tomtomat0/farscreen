//! Ported from `test/sessions/live.test.ts`, plus the new cases of work package 20.

use super::{World, connect, disconnect, select, until, wait};
use crate::SessionTimeouts;
use farscreen_core::testing::{
    ConnectionCall, PipelineCall, capture_sources, receiver, screen, settle, window,
};
use farscreen_core::{
    ConnectionEvent, EngineInput, LiveContainer, LiveFormat, LiveStreamEvent, PipelineEvent,
    PipelineOutput, RtcChannelEvent, RtcLink,
};
use farscreen_model::{
    AuthPrompt, AuthPromptKind, CaptureSource, CaptureSourceKind, Command, CommandOrigin,
    ErrorCode, FarscreenError, LatencyClass, NoticeLevel, PlaybackState, PlaybackStatus,
    QualityPreset, Receiver, ReceiverAuth, ReceiverFamily::*, RtcSignal, SessionState,
    SessionStats, SourceSpec, TransportKind,
};
use std::collections::BTreeMap;
use std::net::IpAddr;
use std::rc::Rc;
use std::time::Duration;

fn loads(calls: &[ConnectionCall]) -> usize {
    calls
        .iter()
        .filter(|c| matches!(c, ConnectionCall::Load(_)))
        .count()
}

fn status(state: PlaybackState) -> ConnectionEvent {
    ConnectionEvent::Playback(PlaybackStatus {
        state,
        ..PlaybackStatus::IDLE
    })
}

fn gone(kind: ErrorCode, text: &str) -> PipelineEvent {
    PipelineEvent::Stopped(Some(Rc::new(FarscreenError::new(kind, text))))
}

fn with_host(id: &str, family: farscreen_model::ReceiverFamily, host: &str) -> Receiver {
    Receiver {
        host: host.into(),
        ..receiver(id, family)
    }
}

fn state(w: &World, id: &str) -> Option<SessionState> {
    w.session(id).map(|s| s.state)
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn live_stream_to_a_cast_device_connect_stats_volume_disconnect() {
    let w = World::new();
    w.add("tv", Cast);
    let held = w.cast.connect_answers.hold();
    let pending = w.start(connect("tv", None));
    settle().await;
    assert_eq!(state(&w, "tv"), Some(SessionState::Connecting));
    held.release();
    assert!(pending.await.unwrap().ok);
    assert_eq!(state(&w, "tv"), Some(SessionState::Active));
    // Falls back to the primary display.
    assert_eq!(w.sessions.selected_source(), Some(screen()));
    let conn = w.conn(Cast);
    let first = conn.calls.borrow()[0].clone();
    let ConnectionCall::Load(load) = first else {
        panic!("not loaded")
    };
    assert!(load.live);
    assert_eq!(load.title, "Study PC");
    let input = w.live.last().request.input.clone();
    let expected = EngineInput::Desktop {
        source_id: "screen:1a2b".into(),
        audio: true,
    };
    assert_eq!(input, expected);
    assert_eq!(
        w.session("tv").unwrap().transport,
        Some(TransportKind::LiveHttp)
    );
    let stats = SessionStats {
        fps: Some(30.0),
        ..SessionStats::default()
    };
    w.live.last().events.send(LiveStreamEvent::Stats(stats));
    settle().await;
    assert_eq!(w.session("tv").unwrap().stats.unwrap().fps, Some(30.0));
    conn.events.send(ConnectionEvent::Volume {
        level: Some(0.5),
        muted: false,
    });
    settle().await;
    assert_eq!(w.session("tv").unwrap().volume, Some(0.5));

    let slow = conn.volume_answers.hold();
    let moves: Vec<_> = [0.1, 0.2, 0.3, 0.4]
        .map(|level| {
            w.start(Command::ReceiverSetVolume {
                receiver_id: "tv".into(),
                level,
            })
        })
        .into();
    settle().await;
    slow.release();
    for result in moves {
        assert!(result.await.unwrap().ok);
    }
    let sent: Vec<f64> = (conn.calls.borrow().iter())
        .filter_map(|c| match c {
            ConnectionCall::Volume(v) => Some(*v),
            _ => None,
        })
        .collect();
    assert_eq!(sent.last(), Some(&0.4));
    assert!(
        sent.len() <= 2,
        "intermediate slider positions are skipped: {sent:?}"
    );
    assert!(w.in_use("tv"));

    assert!(w.run(disconnect("tv")).await.ok);
    settle().await;
    assert!(conn.calls.borrow().contains(&ConnectionCall::Close));
    assert!(w.live.last().stopped.get());
    assert!(w.sessions.list().is_empty());
    assert!(!w.in_use("tv"));
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn receivers_with_equal_needs_share_a_stream_and_a_source_switch_happens_in_place() {
    let w = World::new();
    w.add("a", Cast);
    w.add("bb", Cast);
    let (a, b) = (
        w.start(connect("a", Some(screen()))),
        w.start(connect("bb", Some(screen()))),
    );
    assert!(a.await.unwrap().ok && b.await.unwrap().ok);
    assert_eq!(w.live.streams.borrow().len(), 1);
    assert!(w.run(select(window())).await.ok);
    assert_eq!(w.live.streams.borrow().len(), 1);
    let updates = |n: usize| {
        let stream = w.live.streams.borrow()[n].clone();
        let calls = stream.calls.borrow();
        calls
            .iter()
            .filter(|c| matches!(c, PipelineCall::Update(_)))
            .count()
    };
    assert_eq!(updates(0), 1);
    let sources: Vec<SourceSpec> = w.sessions.list().into_iter().map(|s| s.source).collect();
    assert_eq!(sources, [window(), window()]);
    let all_loaded = |n| {
        w.cast
            .connections
            .borrow()
            .iter()
            .all(|c| loads(&c.calls.borrow()) == n)
    };
    assert!(all_loaded(1));
    // The new window has another size: the encoder says the receivers must load again.
    w.live.last().events.send(LiveStreamEvent::Reload(None));
    until("reload", || all_loaded(2)).await;
    assert!(!w.live.streams.borrow()[0].stopped.get());
    // Only one of them moves on: it gets a stream of its own.
    w.connect("a", Some(screen())).await;
    assert_eq!(w.live.streams.borrow().len(), 2);
    assert!(!w.live.streams.borrow()[0].stopped.get());
    assert!(w.run(disconnect("bb")).await.ok);
    settle().await;
    assert!(w.live.streams.borrow()[0].stopped.get());
    assert!(!w.live.streams.borrow()[1].stopped.get());
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn cancel_while_connecting_the_late_connection_is_closed_and_nothing_is_left() {
    let w = World::new();
    w.add("tv", Cast);
    let held = w.cast.connect_answers.hold();
    let pending = w.start(connect("tv", None));
    settle().await;
    assert_eq!(state(&w, "tv"), Some(SessionState::Connecting));
    let stopped = w.start(disconnect("tv"));
    settle().await;
    assert!(w.sessions.list().is_empty());
    assert_eq!(
        pending.await.unwrap().error_code,
        Some(ErrorCode::Cancelled)
    );
    // The attempt was given up, so a late answer finds nobody.
    assert!(held.is_cancelled());
    held.release();
    assert!(stopped.await.unwrap().ok);
    let again = w.start(connect("tv", None));
    assert!(again.await.unwrap().ok);
    assert_eq!(w.cast.connections.borrow().len(), 1);
    assert!(!w.conn(Cast).gone.get());
    assert_eq!(w.live.streams.borrow().len(), 1);
    assert!(w.notices().is_empty());
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn switching_quickly_only_the_last_source_is_shown() {
    let w = World::new();
    w.add("tv", Cast);
    w.connect("tv", Some(screen())).await;
    let conn = w.conn(Cast);
    let held: Vec<_> = (0..3).map(|_| conn.load_answers.hold()).collect();
    let results = [
        w.start(select(SourceSpec::Audio)),
        w.start(select(window())),
        w.start(select(SourceSpec::Audio)),
    ];
    settle().await;
    for h in held {
        h.release();
    }
    for result in results {
        assert!(result.await.unwrap().ok);
    }
    settle().await;
    assert_eq!(w.session("tv").unwrap().source, SourceSpec::Audio);
    let streams = w.live.streams.borrow();
    let live: Vec<_> = streams.iter().filter(|s| !s.stopped.get()).collect();
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].request.input, EngineInput::Audio);
    assert_eq!(live[0].request.video, None);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn webrtc_signalling_in_both_directions_in_place_switch_settings_pause() {
    let w = World::new();
    w.add("page", Browser);
    let pending = w.start(connect("page", Some(screen())));
    until("a channel", || {
        (w.browser.connections.borrow().first()).is_some_and(|c| !c.channels.borrow().is_empty())
    })
    .await;
    let channel = w.conn(Browser).channels.borrow()[0].clone();
    let early = RtcSignal::Answer {
        sdp: "early".into(),
    };
    // Before the pipeline is there.
    channel.events.send(RtcChannelEvent::Signal(early.clone()));
    until("a pipeline", || !w.engine.pipelines.borrow().is_empty()).await;
    settle().await;
    let p = w.engine.last();
    let offer = RtcSignal::Offer { sdp: "x".into() };
    p.events.send(PipelineEvent::Signal(offer.clone()));
    settle().await;
    assert_eq!(state(&w, "page"), Some(SessionState::Connecting));
    p.events.send(PipelineEvent::Link(RtcLink::Connected));
    assert!(pending.await.unwrap().ok);
    assert_eq!(*channel.sent.borrow(), [offer]);
    assert!(p.calls.borrow().contains(&PipelineCall::Signal(early)));
    let page = w.session("page").unwrap();
    assert_eq!(
        (page.state, page.latency),
        (SessionState::Active, Some(LatencyClass::Realtime))
    );
    let updates = || {
        let calls = p.calls.borrow();
        let all: Vec<_> = (calls.iter())
            .filter_map(|c| match c {
                PipelineCall::Update(u) => Some(u.clone()),
                _ => None,
            })
            .collect();
        all
    };
    assert!(w.run(select(window())).await.ok);
    assert_eq!(updates().len(), 1);
    w.store.change(|s| {
        s.quality = QualityPreset::Max;
        s.underscan_percent = 5.0;
    });
    wait(300).await;
    assert_eq!(updates().len(), 2);
    let video = updates()[1].video.flatten().unwrap();
    assert_eq!(video.underscan_percent, 5.0);
    let paused = |p: &farscreen_core::testing::FakePipeline| {
        let calls = p.calls.borrow();
        let all: Vec<bool> = (calls.iter())
            .filter_map(|c| match c {
                PipelineCall::Paused(v) => Some(*v),
                _ => None,
            })
            .collect();
        all
    };
    let pause = Command::SessionPause {
        receiver_id: "page".into(),
    };
    assert!(w.run(pause).await.ok);
    assert_eq!(paused(&p), [true]);
    assert_eq!(*channel.paused.borrow(), [true]);
    assert_eq!(state(&w, "page"), Some(SessionState::Paused));
    // A new source shows up unfrozen.
    assert!(w.run(select(screen())).await.ok);
    assert_eq!(paused(&p), [true, false]);
    assert_eq!(state(&w, "page"), Some(SessionState::Active));
    assert_eq!(w.engine.pipelines.borrow().len(), 1);
    w.sessions.stop_all(None).await;
    settle().await;
    assert!(p.stopped.get() && channel.closed.get());
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn send_audio_switched_off_needs_a_new_peer_connection() {
    let w = World::new();
    w.auto_rtc();
    w.add("page", Browser);
    w.connect("page", Some(screen())).await;
    w.store.change(|s| s.send_audio = false);
    until("a new pipeline", || w.engine.pipelines.borrow().len() == 2).await;
    settle().await;
    assert!(w.engine.pipelines.borrow()[0].stopped.get());
    assert_eq!(w.engine.pipelines.borrow()[1].audio.get(), None);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn webrtc_that_never_connects_fails_with_a_sentence_and_releases_everything() {
    let w = World::new();
    w.add("page", Browser);
    let result = w.run(connect("page", Some(screen()))).await;
    assert_eq!(result.error_code, Some(ErrorCode::Unreachable));
    settle().await;
    let conn = w.conn(Browser);
    assert!(w.engine.pipelines.borrow()[0].stopped.get());
    assert!(conn.calls.borrow().contains(&ConnectionCall::Close));
    assert!(conn.channels.borrow()[0].closed.get());
    assert_eq!(state(&w, "page"), Some(SessionState::Error));
    assert_eq!(w.notices().len(), 1);
    assert!(!w.in_use("page"));
    w.auto_rtc();
    w.connect("page", Some(screen())).await;
    assert_eq!(state(&w, "page"), Some(SessionState::Active));
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn airplay_speaker_gets_the_sound_of_the_screen_as_pcm() {
    let w = World::new();
    w.store.change(|s| s.send_audio = false);
    w.add("speaker", Airplay);
    w.connect("speaker", Some(screen())).await;
    let p = w.engine.last();
    assert_eq!(*p.input.borrow(), EngineInput::Audio);
    let format = match &*p.output.borrow() {
        PipelineOutput::Pcm(target) => Some((target.sample_rate, target.block_frames)),
        _ => None,
    };
    assert_eq!(format, Some((44_100, 352)));
    let sink = w.conn(Airplay).sinks.borrow()[0].clone();
    // Another window makes the same sound: nothing to do.
    assert!(w.run(select(window())).await.ok);
    assert!(
        !p.calls
            .borrow()
            .iter()
            .any(|c| matches!(c, PipelineCall::Update(_)))
    );
    let pause = Command::SessionPause {
        receiver_id: "speaker".into(),
    };
    assert!(w.run(pause).await.ok);
    assert!(p.calls.borrow().contains(&PipelineCall::Paused(true)));
    assert!(w.run(disconnect("speaker")).await.ok);
    settle().await;
    assert!(p.stopped.get() && sink.closed.get());
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn password_prompt_wrong_attempt_success_is_stored() {
    let w = World::new();
    w.add_receiver(Receiver {
        auth: ReceiverAuth::Password,
        ..receiver("tv", Cast)
    });
    w.registry.paired.borrow_mut().insert("tv".into());
    w.cast
        .connect_answers
        .fail(ErrorCode::AuthRequired, "needs password");
    w.cast
        .connect_answers
        .fail(ErrorCode::AuthFailed, "Wrong password.");
    assert!(w.run(connect("tv", None)).await.ok);
    let asked = AuthPrompt {
        receiver_id: "tv".into(),
        kind: AuthPromptKind::Password,
        error: None,
    };
    assert_eq!(w.sessions.auth_prompt(), Some(asked.clone()));
    let submit = |secret: &str| Command::ReceiverSubmitAuth {
        receiver_id: "tv".into(),
        secret: secret.into(),
    };
    let wrong = w.run(submit("nope")).await;
    assert_eq!(
        (wrong.ok, wrong.error_code),
        (false, Some(ErrorCode::AuthFailed))
    );
    let again = AuthPrompt {
        error: Some("Wrong password.".into()),
        ..asked
    };
    assert_eq!(w.sessions.auth_prompt(), Some(again));
    assert!(w.store.credentials.borrow().is_empty());
    assert!(w.run(submit("right")).await.ok);
    assert_eq!(w.sessions.auth_prompt(), None);
    assert_eq!(state(&w, "tv"), Some(SessionState::Active));
    let stored = w.store.credentials.borrow().get("tv").cloned().unwrap();
    assert_eq!(stored.password.as_deref(), Some("right"));
    let paired = farscreen_core::ReceiverRegistry::get(&*w.registry, "tv")
        .unwrap()
        .paired;
    assert!(paired);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn pin_pairing_new_code_after_a_wrong_one_cancel_ends_the_session() {
    let w = World::new();
    w.add_receiver(Receiver {
        auth: ReceiverAuth::Pin,
        ..receiver("atv", Airplay)
    });
    w.airplay
        .connect_answers
        .fail(ErrorCode::AuthRequired, "pair first");
    w.airplay
        .pairing_answers
        .fail(ErrorCode::AuthFailed, "That code was wrong.");
    let remote = w.run_as(connect("atv", None), CommandOrigin::Remote).await;
    assert_eq!(remote.error_code, Some(ErrorCode::AuthRequired));
    let submit = |secret: &str| Command::ReceiverSubmitAuth {
        receiver_id: "atv".into(),
        secret: secret.into(),
    };
    let wrong = w.run(submit("0000")).await;
    assert_eq!(wrong.error_code, Some(ErrorCode::AuthFailed));
    let error = w.sessions.auth_prompt().and_then(|p| p.error);
    assert_eq!(error.as_deref(), Some("That code was wrong."));
    assert!(w.run(submit(" 1234 ")).await.ok);
    assert_eq!(*w.airplay.codes.borrow(), ["0000", "1234"]);
    assert_eq!(state(&w, "atv"), Some(SessionState::Active));
    let stored = w.store.credentials.borrow().get("atv").cloned().unwrap();
    let pairing = BTreeMap::from([("code".to_owned(), "1234".to_owned())]);
    assert_eq!(stored.pairing, Some(pairing));
    w.sessions.stop_all(None).await;

    w.store.credentials.borrow_mut().clear();
    w.airplay
        .connect_answers
        .fail(ErrorCode::AuthRequired, "pair first");
    assert!(w.run(connect("atv", None)).await.ok);
    let cancel = Command::ReceiverCancelAuth {
        receiver_id: "atv".into(),
    };
    assert!(w.run(cancel).await.ok);
    settle().await;
    assert!(w.sessions.list().is_empty());
    assert_eq!(w.sessions.auth_prompt(), None);
    assert!(w.notices().is_empty());
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn network_loss_reconnects_then_gives_up_after_several_attempts() {
    let timeouts = SessionTimeouts {
        healthy: Duration::from_secs(10),
        ..SessionTimeouts::default()
    };
    let w = World::with(Vec::new(), timeouts);
    w.add("tv", Cast);
    w.connect("tv", Some(screen())).await;
    w.conn(Cast).close(false, "ECONNRESET");
    settle().await;
    assert_eq!(state(&w, "tv"), Some(SessionState::Reconnecting));
    assert!(w.live.streams.borrow()[0].stopped.get());
    until("reconnect", || {
        state(&w, "tv") == Some(SessionState::Active)
    })
    .await;
    assert_eq!(w.cast.connections.borrow().len(), 2);
    for _ in 0..10 {
        w.cast
            .connect_answers
            .fail(ErrorCode::Unreachable, "No answer.");
    }
    w.conn(Cast).close(false, "gone");
    until("giving up", || state(&w, "tv") == Some(SessionState::Error)).await;
    assert_eq!(
        w.session("tv").unwrap().error_code,
        Some(ErrorCode::Unreachable)
    );
    assert_eq!(w.errors(), 1);
    // Disappearing from the network clears the failed entry.
    farscreen_core::ReceiverRegistry::remove(&*w.registry, "tv");
    settle().await;
    assert!(w.sessions.list().is_empty());
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn receiver_back_online_ends_the_waiting_time_early_disconnect_cancels_it() {
    let timeouts = SessionTimeouts {
        backoff: vec![Duration::from_secs(60)],
        ..SessionTimeouts::default()
    };
    let w = World::with(Vec::new(), timeouts);
    w.add("tv", Cast);
    w.connect("tv", Some(screen())).await;
    w.conn(Cast).close(false, "");
    settle().await;
    let started = tokio::time::Instant::now();
    farscreen_core::ReceiverRegistry::mark_offline(&*w.registry, "tv");
    w.add("tv", Cast);
    until("early reconnect", || {
        state(&w, "tv") == Some(SessionState::Active)
    })
    .await;
    assert!(started.elapsed() < Duration::from_secs(1));
    w.conn(Cast).close(false, "");
    assert!(w.run(disconnect("tv")).await.ok);
    assert!(w.sessions.list().is_empty());
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn ended_by_the_receiver_no_reconnect() {
    let w = World::new();
    w.add("tv", Cast);
    w.connect("tv", Some(screen())).await;
    w.conn(Cast).close(true, "other sender");
    wait(20).await;
    assert!(w.sessions.list().is_empty());
    assert_eq!(w.cast.connections.borrow().len(), 1);
    assert_eq!(w.notices()[0].level, NoticeLevel::Info);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn receiver_stops_playing_or_falls_behind_the_stream_is_started_again() {
    let w = World::new();
    w.add("tv", Cast);
    w.connect("tv", Some(screen())).await;
    let conn = w.conn(Cast);
    // A leftover of whatever played before.
    conn.events.send(status(PlaybackState::Ended));
    wait(10).await;
    assert_eq!(loads(&conn.calls.borrow()), 1);
    conn.events.send(status(PlaybackState::Playing));
    conn.events.send(status(PlaybackState::Error));
    until("a second load", || loads(&conn.calls.borrow()) == 2).await;
    assert!(!conn.calls.borrow().contains(&ConnectionCall::Close));
    until("active", || state(&w, "tv") == Some(SessionState::Active)).await;
    let stream = w.live.streams.borrow()[1].clone();
    stream
        .events
        .send(LiveStreamEvent::Reload(Some("10.9.9.9".parse().unwrap())));
    wait(10).await;
    assert_eq!(loads(&conn.calls.borrow()), 2);
    stream
        .events
        .send(LiveStreamEvent::Reload(Some("10.0.0.9".parse().unwrap())));
    until("a third load", || loads(&conn.calls.borrow()) == 3).await;
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn engine_failure_is_retried_a_closed_window_ends_its_sessions() {
    let w = World::new();
    w.auto_rtc();
    w.add("page", Browser);
    w.add("tv", Cast);
    w.connect("page", Some(window())).await;
    w.connect("tv", Some(screen())).await;
    let pipeline = |n: usize| w.engine.pipelines.borrow()[n].clone();
    pipeline(0)
        .events
        .send(gone(ErrorCode::Internal, "GPU process crashed"));
    settle().await;
    assert_eq!(state(&w, "page"), Some(SessionState::Reconnecting));
    until("active", || state(&w, "page") == Some(SessionState::Active)).await;
    // The capture ended although the window is still listed: try again.
    pipeline(1)
        .events
        .send(gone(ErrorCode::SourceGone, "The window is gone."));
    until("a third pipeline", || {
        w.engine.pipelines.borrow().len() == 3 && state(&w, "page") == Some(SessionState::Active)
    })
    .await;
    let displays: Vec<CaptureSource> = (capture_sources().into_iter())
        .filter(|s| s.kind == CaptureSourceKind::Display)
        .collect();
    w.sources.set(displays);
    pipeline(2)
        .events
        .send(gone(ErrorCode::SourceGone, "The window is gone."));
    until("one session left", || w.sessions.list().len() == 1).await;
    assert_eq!(w.sessions.list()[0].receiver_id, "tv");
    assert!(
        w.notices()
            .iter()
            .any(|n| n.text == "The window you were sending was closed.")
    );
}

fn display(id: &str, name: &str, display_id: &str, primary: bool) -> CaptureSource {
    CaptureSource {
        display_id: Some(display_id.into()),
        source_id: id.into(),
        name: name.into(),
        primary: primary.then_some(true),
        ..capture_sources()[0].clone()
    }
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_screen_whose_position_another_monitor_took_is_disconnected_one_that_keeps_ending_is_given_up()
 {
    let w = World::new();
    w.auto_rtc();
    let builtin = display("screen:0:0", "Built-in", "1", true);
    w.sources.set(vec![
        builtin.clone(),
        display("screen:1:0", "Dell", "2", false),
    ]);
    w.add("page", Browser);
    let dell = SourceSpec::Display {
        source_id: "screen:1:0".into(),
        display_id: Some("2".into()),
    };
    w.connect("page", Some(dell)).await;
    // The Dell is unplugged and a projector shows up as screen:1:0.
    w.sources.set(vec![
        builtin,
        display("screen:1:0", "Projector", "3", false),
    ]);
    w.engine
        .last()
        .events
        .send(gone(ErrorCode::SourceGone, "gone"));
    until("no session", || w.sessions.list().is_empty()).await;
    assert_eq!(
        w.engine.pipelines.borrow().len(),
        1,
        "the projector was not captured instead"
    );
    let text = "The screen you were sending was disconnected.";
    assert!(w.notices().iter().any(|n| n.text == text));

    // Still listed with the same monitor: captured again, but not for ever.
    let first = SourceSpec::Display {
        source_id: "screen:0:0".into(),
        display_id: Some("1".into()),
    };
    w.connect("page", Some(first)).await;
    for i in 0..3 {
        let n = w.engine.pipelines.borrow().len();
        w.engine
            .last()
            .events
            .send(gone(ErrorCode::SourceGone, "gone"));
        until(&format!("recapture {}", i + 1), || {
            w.engine.pipelines.borrow().len() == n + 1
                && state(&w, "page") == Some(SessionState::Active)
        })
        .await;
    }
    w.engine
        .last()
        .events
        .send(gone(ErrorCode::SourceGone, "gone"));
    until("no session", || w.sessions.list().is_empty()).await;
    assert!(
        w.notices()
            .iter()
            .any(|n| n.text.contains("keeps stopping"))
    );
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_source_that_ends_while_its_capture_starts_is_captured_again_when_still_listed_else_the_session_ends()
 {
    let w = World::new();
    w.auto_rtc();
    w.add("page", Browser);
    // The window closes while the engine starts.
    w.engine
        .start_answers
        .fail(ErrorCode::Closed, "The capture ended.");
    let _ = w.run(connect("page", Some(window()))).await;
    // Still listed: tried again, not shown as an error.
    until("captured again", || {
        state(&w, "page") == Some(SessionState::Active)
    })
    .await;
    assert_eq!(w.engine.pipelines.borrow().len(), 2);
    assert_eq!(w.errors(), 0);

    // Its capture ends while it is still listed; while starting again it closes for good.
    let held = w.engine.start_answers.hold();
    w.engine
        .last()
        .events
        .send(gone(ErrorCode::SourceGone, "gone"));
    until("a new start", || w.engine.pipelines.borrow().len() == 3).await;
    let displays: Vec<CaptureSource> = (capture_sources().into_iter())
        .filter(|s| s.kind == CaptureSourceKind::Display)
        .collect();
    w.sources.set(displays);
    held.fail(ErrorCode::Closed, "The capture ended.");
    until("the session ended", || w.sessions.list().is_empty()).await;
    assert_eq!(
        w.engine.pipelines.borrow().len(),
        3,
        "one more start was tried"
    );
    assert!(
        w.notices()
            .iter()
            .any(|n| n.text == "The window you were sending was closed.")
    );
    assert_eq!(w.errors(), 0, "no engine error shown");
}

/// The limits of the engine and the streams live in their crates: these are the numbers of
/// `client.ts` (start: 37 s plus 5 s, boot 20 s) and `streams/index.ts` (init 15 s).
#[test]
fn capture_start_limits_exceed_the_engines_and_the_streams_own_so_their_errors_reach_the_user() {
    let t = SessionTimeouts::default();
    assert!(t.capture_start > Duration::from_secs(37 + 5 + 15));
    assert!(t.engine_ready > Duration::from_secs(20));
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_frozen_receiver_does_not_freeze_others_that_share_its_stream() {
    let w = World::new();
    w.add("a", Cast);
    w.add("bb", Cast);
    let (a, b) = (
        w.start(connect("a", Some(screen()))),
        w.start(connect("bb", Some(screen()))),
    );
    assert!(a.await.unwrap().ok && b.await.unwrap().ok);
    let of = |id: &str| {
        let all = w.cast.connections.borrow();
        all.iter().find(|c| c.receiver.id == id).unwrap().clone()
    };
    let (a, b) = (of("a"), of("bb"));
    let kinds = |c: &farscreen_core::testing::FakeConnection| {
        let calls = c.calls.borrow();
        calls
            .iter()
            .map(|c| {
                format!("{c:?}")
                    .split([' ', '('])
                    .next()
                    .unwrap_or("")
                    .to_owned()
            })
            .collect::<Vec<_>>()
    };
    assert!(
        w.run(Command::SessionPause {
            receiver_id: "a".into()
        })
        .await
        .ok
    );
    assert_eq!(kinds(&a), ["Load", "Pause"]);
    assert_eq!(kinds(&b), ["Load"]);
    assert!(
        !w.live
            .last()
            .calls
            .borrow()
            .iter()
            .any(|c| matches!(c, PipelineCall::Paused(_)))
    );
    assert!(
        w.run(Command::SessionResume {
            receiver_id: "a".into()
        })
        .await
        .ok
    );
    assert_eq!(kinds(&a), ["Load", "Pause", "Load"]);
    assert_eq!(state(&w, "a"), Some(SessionState::Active));
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_receiver_paused_on_its_own_that_is_dropped_for_not_reading_stays_paused() {
    let w = World::new();
    w.add_receiver(with_host("a", Dlna, "10.0.0.5"));
    w.add_receiver(with_host("bb", Dlna, "10.0.0.6"));
    let (a, b) = (
        w.start(connect("a", Some(screen()))),
        w.start(connect("bb", Some(screen()))),
    );
    assert!(a.await.unwrap().ok && b.await.unwrap().ok);
    let of = |id: &str| {
        let all = w.dlna.connections.borrow();
        all.iter().find(|c| c.receiver.id == id).unwrap().clone()
    };
    let (a, b) = (of("a"), of("bb"));
    assert_eq!(w.live.streams.borrow().len(), 1);
    a.events.send(status(PlaybackState::Playing));
    assert!(
        w.run(Command::SessionPause {
            receiver_id: "a".into()
        })
        .await
        .ok
    );
    // A paused TV stops reading; the shared stream drops it once it is too far behind.
    let host: IpAddr = "10.0.0.5".parse().unwrap();
    w.live
        .last()
        .events
        .send(LiveStreamEvent::Reload(Some(host)));
    // What a TV reports when its connection is cut while paused.
    a.events.send(status(PlaybackState::Error));
    wait(30).await;
    assert_eq!(w.dlna.connections.borrow().len(), 2);
    assert_eq!(a.calls.borrow().len(), 2);
    assert!(a.calls.borrow().contains(&ConnectionCall::Pause));
    assert_eq!(loads(&b.calls.borrow()), 1);
    assert_eq!(b.calls.borrow().len(), 1);
    assert_eq!(state(&w, "a"), Some(SessionState::Paused));
    assert!(!w.live.last().stopped.get());
    assert!(
        w.run(Command::SessionResume {
            receiver_id: "a".into()
        })
        .await
        .ok
    );
    assert_eq!(loads(&a.calls.borrow()), 2);
    assert_eq!(state(&w, "a"), Some(SessionState::Active));
    // Once it plays again, falling behind is a real problem and starts it over.
    w.live.streams.borrow()[0]
        .events
        .send(LiveStreamEvent::Reload(Some(host)));
    until("a reload after resuming", || {
        loads(&a.calls.borrow()) == 3 || w.dlna.connections.borrow().len() == 3
    })
    .await;
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn unsupported_source_keeps_the_connection_stop_all_during_start_leaves_nothing_behind() {
    let w = World::new();
    w.add("tv", Cast);
    w.connect("tv", Some(screen())).await;
    let formats = w.cast.formats.replace(Vec::new());
    let result = w.run(select(window())).await;
    assert_eq!(
        (result.ok, result.error_code),
        (false, Some(ErrorCode::Unsupported))
    );
    assert_eq!(state(&w, "tv"), Some(SessionState::Error));
    assert!(!w.conn(Cast).gone.get());
    *w.cast.formats.borrow_mut() = formats;
    assert!(w.run(select(screen())).await.ok);
    assert_eq!(w.cast.connections.borrow().len(), 1);

    w.add("page", Browser);
    w.add("speaker", Airplay);
    let held = [w.engine.start_answers.hold(), w.engine.start_answers.hold()];
    let pending = [
        w.start(connect("page", None)),
        w.start(connect("speaker", None)),
    ];
    until("both captures starting", || {
        w.engine.pipelines.borrow().len() == 2
    })
    .await;
    w.sessions.stop_all(None).await;
    for p in pending {
        assert!(!p.await.unwrap().ok);
    }
    drop(held);
    wait(10).await;
    assert!(w.sessions.list().is_empty());
    assert!(w.engine.pipelines.borrow().iter().all(|p| p.stopped.get()));
    assert!(w.live.streams.borrow().iter().all(|s| s.stopped.get()));
    for driver in [&w.browser, &w.cast, &w.dlna, &w.airplay] {
        assert!(driver.connections.borrow().iter().all(|c| c.gone.get()));
    }
    w.sessions.close().await;
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn nobody_fetches_the_stream_the_user_is_told_about_the_firewall() {
    let w = World::new();
    w.add("tv", Cast);
    w.connect("tv", Some(screen())).await;
    // Another device fetching the same stream says nothing about this receiver's firewall path.
    w.live
        .last()
        .events
        .send(LiveStreamEvent::Fetched("10.0.0.99".parse().unwrap()));
    until("a warning", || {
        w.notices().iter().any(|n| n.text.contains("firewall"))
    })
    .await;
    w.add_receiver(with_host("tv2", Cast, "10.0.0.3"));
    w.connect("tv2", Some(window())).await;
    assert_eq!(w.live.streams.borrow().len(), 2);
    // The stream server writes IPv4-mapped addresses without the prefix; both must match.
    w.live
        .last()
        .events
        .send(LiveStreamEvent::Fetched("::ffff:10.0.0.3".parse().unwrap()));
    wait(20_000).await;
    let tv2 = w
        .notices()
        .into_iter()
        .filter(|n| n.receiver_id.as_deref() == Some("tv2"));
    assert_eq!(tv2.count(), 0);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn commands_reject_nonsense() {
    let w = World::new();
    w.add("tv", Cast);
    let wrong = SourceSpec::Display {
        source_id: "window:1:0".into(),
        display_id: None,
    };
    assert_eq!(
        w.run(select(wrong)).await.error_code,
        Some(ErrorCode::Invalid)
    );
    let ghost = w.run(connect("ghost", None)).await;
    assert_eq!(ghost.error_code, Some(ErrorCode::Unreachable));
    let volume = Command::ReceiverSetVolume {
        receiver_id: "tv".into(),
        level: 1.0,
    };
    assert_eq!(w.run(volume).await.error_code, Some(ErrorCode::Invalid));
    let submit = Command::ReceiverSubmitAuth {
        receiver_id: "tv".into(),
        secret: "x".into(),
    };
    assert_eq!(w.run(submit).await.error_code, Some(ErrorCode::Invalid));
}

// ---- new cases of work package 20 -----------------------------------------------------------------

/// The source changes while the user types a PIN: the new one is shown once paired.
#[tokio::test(flavor = "local", start_paused = true)]
async fn the_source_changes_while_a_pin_is_asked_for() {
    let w = World::new();
    w.add_receiver(Receiver {
        auth: ReceiverAuth::Pin,
        ..receiver("tv", Cast)
    });
    w.cast
        .connect_answers
        .fail(ErrorCode::AuthRequired, "pair first");
    assert!(w.run(connect("tv", Some(screen()))).await.ok);
    assert!(w.sessions.auth_prompt().is_some());
    assert!(w.run(select(SourceSpec::Audio)).await.ok);
    // The question stays.
    assert_eq!(
        w.sessions.auth_prompt().map(|p| p.kind),
        Some(AuthPromptKind::Pin)
    );
    let submit = Command::ReceiverSubmitAuth {
        receiver_id: "tv".into(),
        secret: "1234".into(),
    };
    assert!(w.run(submit).await.ok);
    assert_eq!(w.cast.connections.borrow().len(), 1);
    assert_eq!(w.live.streams.borrow().len(), 1);
    assert_eq!(w.live.last().request.input, EngineInput::Audio);
    assert_eq!(state(&w, "tv"), Some(SessionState::Active));
    assert_eq!(w.session("tv").unwrap().source, SourceSpec::Audio);
}

/// A volume change does not wait for a 30 s `prepare` of a file.
#[tokio::test(flavor = "local", start_paused = true)]
async fn volume_during_a_long_prepare_goes_out_at_once() {
    let w = World::with(
        vec![farscreen_core::testing::media_item("film")],
        SessionTimeouts::default(),
    );
    w.add("tv", Cast);
    w.connect("tv", Some(screen())).await;
    let preparing = w.media.prepare_answers.hold();
    let playing = w.start(Command::MediaPlay { item_id: None });
    settle().await;
    assert_eq!(w.media.prepared.borrow().len(), 1);
    let volume = Command::ReceiverSetVolume {
        receiver_id: "tv".into(),
        level: 0.3,
    };
    let started = tokio::time::Instant::now();
    assert!(w.run(volume).await.ok);
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(
        w.conn(Cast)
            .calls
            .borrow()
            .contains(&ConnectionCall::Volume(0.3))
    );
    assert!(!preparing.is_cancelled());
    preparing.release();
    assert!(playing.await.unwrap().ok);
}

/// A pause asked for while a new source loads applies to the new source.
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_pause_is_not_lost_by_a_new_source() {
    let w = World::new();
    w.add("tv", Cast);
    w.connect("tv", Some(screen())).await;
    let conn = w.conn(Cast);
    let loading = conn.load_answers.hold();
    let switching = w.start(select(SourceSpec::Audio));
    until("a second stream", || w.live.streams.borrow().len() == 2).await;
    settle().await;
    let pause = Command::SessionPause {
        receiver_id: "tv".into(),
    };
    assert!(w.run(pause).await.ok);
    loading.release();
    assert!(switching.await.unwrap().ok);
    settle().await;
    assert_eq!(state(&w, "tv"), Some(SessionState::Paused));
    let stream = w.live.last();
    assert_eq!(stream.request.input, EngineInput::Audio);
    assert!(!stream.stopped.get());
    assert_eq!(
        stream.calls.borrow().last(),
        Some(&PipelineCall::Paused(true))
    );
}

/// The other order: a new source after a pause shows up unpaused.
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_new_source_after_a_pause_shows_up_unpaused() {
    let w = World::new();
    w.add("tv", Cast);
    w.connect("tv", Some(screen())).await;
    let pause = Command::SessionPause {
        receiver_id: "tv".into(),
    };
    assert!(w.run(pause).await.ok);
    assert_eq!(state(&w, "tv"), Some(SessionState::Paused));
    assert!(w.run(select(SourceSpec::Audio)).await.ok);
    assert_eq!(state(&w, "tv"), Some(SessionState::Active));
    assert!(
        !w.live
            .last()
            .calls
            .borrow()
            .contains(&PipelineCall::Paused(true))
    );
}

fn pause_tv(paused: bool) -> Command {
    let receiver_id = "tv".into();
    match paused {
        true => Command::SessionPause { receiver_id },
        false => Command::SessionResume { receiver_id },
    }
}

/// Whoever pauses hides what is on the screen from then on, also from a receiver that was away meanwhile.
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_receiver_that_comes_back_gets_the_picture_at_which_it_was_paused() {
    let w = World::new();
    w.add("tv", Cast);
    w.connect("tv", Some(screen())).await;
    assert!(w.run(pause_tv(true)).await.ok);
    let stream = w.live.last();
    // It fails to load once more before it works.
    w.conn(Cast).close(false, "gone");
    until("a new connection", || {
        w.cast.connections.borrow().len() == 2
    })
    .await;
    w.conn(Cast)
        .load_answers
        .fail(ErrorCode::Closed, "Gone again.");
    until("it is paused again", || {
        state(&w, "tv") == Some(SessionState::Paused) && loads(&w.conn(Cast).calls.borrow()) > 0
    })
    .await;
    assert_eq!(w.live.streams.borrow().len(), 1);
    assert!(!stream.stopped.get());
    assert!(!stream.calls.borrow().contains(&PipelineCall::Paused(false)));
    assert!(w.run(pause_tv(false)).await.ok);
    let calls = stream.calls.borrow().clone();
    assert_eq!(calls.last(), Some(&PipelineCall::Paused(false)));
    assert_eq!(state(&w, "tv"), Some(SessionState::Active));
    assert_eq!(w.live.streams.borrow().len(), 1);
}

/// Nothing keeps a paused stream when nobody comes back for it, and none that the user no longer wants.
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_paused_picture_goes_with_its_session_and_with_another_wish() {
    for wish in [None, Some(window())] {
        let w = World::new();
        w.add("tv", Cast);
        w.connect("tv", Some(screen())).await;
        assert!(w.run(pause_tv(true)).await.ok);
        let text = "It is off.";
        for _ in 0..SessionTimeouts::default().backoff.len() {
            w.cast.connect_answers.fail(ErrorCode::Unreachable, text);
        }
        w.conn(Cast).close(false, "gone");
        settle().await;
        let stream = w.live.last();
        assert!(!stream.stopped.get());
        if let Some(wish) = wish {
            w.start(select(wish));
            until("it is stopped", || stream.stopped.get()).await;
            continue;
        }
        until("it gives up", || {
            state(&w, "tv") == Some(SessionState::Error)
        })
        .await;
        settle().await;
        assert!(stream.stopped.get());
    }
}

/// Where the picture goes with the connection, black stands in for it.
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_paused_page_that_comes_back_starts_paused() {
    let w = World::new();
    w.auto_rtc();
    w.add("tv", Browser);
    w.connect("tv", Some(screen())).await;
    assert!(!w.engine.last().started_paused);
    assert!(w.run(pause_tv(true)).await.ok);
    w.conn(Browser).close(false, "gone");
    until("a new picture", || w.engine.pipelines.borrow().len() == 2).await;
    settle().await;
    let p = w.engine.last();
    assert!(p.started_paused);
    assert_eq!(state(&w, "tv"), Some(SessionState::Paused));
    assert!(w.run(pause_tv(false)).await.ok);
    let calls = p.calls.borrow().clone();
    assert_eq!(calls.last(), Some(&PipelineCall::Paused(false)));
}

/// It was only paused at the receiver, because another one shows the same stream live.
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_paused_receiver_that_comes_back_does_not_join_a_live_one() {
    let w = World::new();
    w.add("tv", Cast);
    w.add("other", Cast);
    w.connect("tv", Some(screen())).await;
    w.connect("other", None).await;
    assert_eq!(w.live.streams.borrow().len(), 1);
    assert!(w.run(pause_tv(true)).await.ok);
    let conn = w.cast.connections.borrow()[0].clone();
    conn.close(false, "gone");
    until("a stream of its own", || w.live.streams.borrow().len() == 2).await;
    assert!(w.live.last().request.paused);
    assert!(!w.live.streams.borrow()[0].stopped.get());
}

/// The stream goes on live for the other receiver, so it is not loaded before the pause ends, whatever
/// becomes of the stream.
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_receiver_paused_on_its_own_loads_nothing_when_the_format_changes() {
    let w = World::new();
    w.add("tv", Cast);
    w.add("other", Cast);
    w.connect("tv", Some(screen())).await;
    w.connect("other", None).await;
    let conns = w.cast.connections.borrow().clone();
    let count = |n: usize| loads(&conns[n].calls.borrow());
    assert!(w.run(pause_tv(true)).await.ok);
    let stream = w.live.last();
    let new_format = || stream.events.send(LiveStreamEvent::Reload(None));
    new_format();
    wait(5000).await;
    assert_eq!((count(0), count(1)), (1, 2));
    // Also when the settings make it look at the stream once more.
    new_format();
    w.store.change(|s| s.quality = QualityPreset::DataSaver);
    wait(5000).await;
    assert_eq!((count(0), count(1)), (1, 3));
    assert_eq!(state(&w, "tv"), Some(SessionState::Paused));
    assert!(w.run(pause_tv(false)).await.ok);
    assert_eq!((count(0), count(1)), (2, 3));
    assert_eq!(w.live.streams.borrow().len(), 1);
}

/// Its stream has gone on since the pause, also when nobody else is left.
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_receiver_paused_on_its_own_never_gets_a_later_picture() {
    let w = World::new();
    w.add("tv", Cast);
    w.add("other", Cast);
    w.connect("tv", Some(screen())).await;
    w.connect("other", None).await;
    assert!(w.run(pause_tv(true)).await.ok);
    assert!(w.run(disconnect("other")).await.ok);
    // Once more, as the panel and the shortcut can both do it.
    assert!(w.run(pause_tv(true)).await.ok);
    let stream = w.live.last();
    let stood_still = |call: &PipelineCall| *call == PipelineCall::Paused(true);
    assert!(!stream.calls.borrow().iter().any(stood_still));
    let conn = w.cast.connections.borrow()[0].clone();
    conn.close(false, "gone");
    until("a stream of its own", || w.live.streams.borrow().len() == 2).await;
    assert!(w.live.last().request.paused);
    assert!(stream.stopped.get());
}

/// Some TVs refuse to pause a live stream, or do not answer. They go on playing it, so they need the next
/// format like everybody else, and once they are alone the stream itself can stand still.
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_receiver_that_refuses_to_pause_goes_on_live() {
    for answers in [true, false] {
        let w = World::new();
        w.add("tv", Cast);
        w.add("other", Cast);
        w.connect("tv", Some(screen())).await;
        w.connect("other", None).await;
        let conns = w.cast.connections.borrow().clone();
        let count = |n: usize| loads(&conns[n].calls.borrow());
        let stream = w.live.last();
        let mut held = None;
        match answers {
            true => (conns[0].control_answers).fail(ErrorCode::Rejected, "Not while live."),
            false => held = Some(conns[0].control_answers.hold()),
        }
        assert!(!w.run(pause_tv(true)).await.ok);
        assert_eq!(state(&w, "tv"), Some(SessionState::Active));
        stream.events.send(LiveStreamEvent::Reload(None));
        wait(5000).await;
        assert_eq!((count(0), count(1)), (2, 2));
        // It does not claim later what did not work, and does not ask again by itself.
        assert_eq!(state(&w, "tv"), Some(SessionState::Active));
        let asked = |call: &&ConnectionCall| **call == ConnectionCall::Pause;
        assert_eq!(conns[0].calls.borrow().iter().filter(asked).count(), 1);

        assert!(w.run(disconnect("other")).await.ok);
        assert!(w.run(pause_tv(true)).await.ok);
        assert_eq!(state(&w, "tv"), Some(SessionState::Paused));
        assert_eq!(conns[0].calls.borrow().iter().filter(asked).count(), 1);
        let calls = stream.calls.borrow().clone();
        assert_eq!(calls.last(), Some(&PipelineCall::Paused(true)));
        drop(held);
    }
}

/// The format changes before the receiver refuses.
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_receiver_that_refuses_to_pause_gets_the_format_it_has_missed() {
    let w = World::new();
    w.add("tv", Cast);
    w.add("other", Cast);
    w.connect("tv", Some(screen())).await;
    w.connect("other", None).await;
    let conn = w.cast.connections.borrow()[0].clone();
    let answer = conn.control_answers.hold();
    let pausing = w.start(pause_tv(true));
    settle().await;
    w.live.last().events.send(LiveStreamEvent::Reload(None));
    wait(1000).await;
    assert_eq!(loads(&conn.calls.borrow()), 1);
    answer.fail(ErrorCode::Rejected, "Not while live.");
    assert!(!pausing.await.unwrap().ok);
    wait(1000).await;
    assert_eq!(loads(&conn.calls.borrow()), 2);
    assert_eq!(state(&w, "tv"), Some(SessionState::Active));
}

/// One that stands still already may refuse to be paused once more.
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_receiver_that_is_paused_stays_so_when_it_refuses_a_second_time() {
    let w = World::new();
    w.add("tv", Cast);
    w.add("other", Cast);
    w.connect("tv", Some(screen())).await;
    w.connect("other", None).await;
    let conn = w.cast.connections.borrow()[0].clone();
    assert!(w.run(pause_tv(true)).await.ok);
    (conn.control_answers).fail(ErrorCode::Rejected, "It is paused.");
    assert!(!w.run(pause_tv(true)).await.ok);
    w.live.last().events.send(LiveStreamEvent::Reload(None));
    wait(5000).await;
    assert_eq!(loads(&conn.calls.borrow()), 1);
    assert_eq!(state(&w, "tv"), Some(SessionState::Paused));
}

/// Settings that come back to those of a paused stream are no reason to load another one.
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_live_receiver_goes_on_beside_a_paused_stream_like_its_own() {
    let w = World::new();
    w.add("tv", Cast);
    w.add("other", Cast);
    w.connect("tv", Some(screen())).await;
    assert!(w.run(pause_tv(true)).await.ok);
    w.connect("other", None).await;
    let before = w.store.settings.borrow().quality;
    for quality in [QualityPreset::DataSaver, before] {
        w.store.change(|s| s.quality = quality);
        wait(5000).await;
    }
    let other = w.cast.connections.borrow()[1].clone();
    assert_eq!(loads(&other.calls.borrow()), 1);
    assert_eq!(w.live.streams.borrow().len(), 2);
}

/// Another pipeline would show what is on the screen now.
#[tokio::test(flavor = "local", start_paused = true)]
async fn what_the_settings_change_waits_for_the_end_of_a_pause() {
    for family in [Cast, Browser] {
        let w = World::new();
        w.auto_rtc();
        w.add("tv", family);
        w.connect("tv", Some(screen())).await;
        let count = || w.engine.pipelines.borrow().len() + w.live.streams.borrow().len();
        assert!(w.run(pause_tv(true)).await.ok);
        w.store.change(|s| s.send_audio = false);
        wait(5000).await;
        assert_eq!(count(), 1, "{family:?}");
        assert_eq!(state(&w, "tv"), Some(SessionState::Paused));

        assert!(w.run(pause_tv(false)).await.ok);
        until("the change", || count() == 2).await;
        until("it goes on", || {
            state(&w, "tv") == Some(SessionState::Active)
        })
        .await;
        let paused = match family {
            Cast => w.live.last().request.paused,
            _ => w.engine.last().started_paused,
        };
        assert!(!paused, "{family:?}");
    }
}

/// A receiver whose driver no longer offers mirroring after a failed start gets HLS.
#[tokio::test(flavor = "local", start_paused = true)]
async fn live_formats_without_mirroring_fall_back_to_hls() {
    let w = World::new();
    let hls = LiveFormat::Hls {
        segments: LiveContainer::MpegTs,
        video: true,
        audio: true,
    };
    *w.airplay.formats.borrow_mut() = vec![hls.clone()];
    let mut tv = receiver("atv", Airplay);
    tv.capabilities.live_video = true;
    // Fast when it mirrors; HLS is seconds behind all the same.
    tv.capabilities.live_latency = LatencyClass::Realtime;
    w.add_receiver(tv);
    w.connect("atv", Some(screen())).await;
    let session = w.session("atv").unwrap();
    assert_eq!(
        (session.transport, session.latency),
        (Some(TransportKind::Hls), Some(LatencyClass::Seconds))
    );
    let conn = w.conn(Airplay);
    *w.airplay.formats.borrow_mut() = vec![LiveFormat::AirplayMirror { audio: true }, hls.clone()];
    let opening = conn.open_answers.hold();
    let switching = w.start(select(window()));
    until("a mirror request", || {
        conn.calls
            .borrow()
            .iter()
            .any(|c| matches!(c, ConnectionCall::OpenMirror { .. }))
    })
    .await;
    // The driver stops offering mirroring after the failed start.
    *w.airplay.formats.borrow_mut() = vec![hls];
    opening.fail(ErrorCode::Rejected, "The receiver refused mirroring.");
    assert!(switching.await.unwrap().ok);
    assert_eq!(loads(&conn.calls.borrow()), 2);
    assert_eq!(w.live.streams.borrow().len(), 2);
    let session = w.session("atv").unwrap();
    assert_eq!(
        (session.state, session.transport),
        (SessionState::Active, Some(TransportKind::Hls))
    );
    assert_eq!(w.errors(), 0);
}
