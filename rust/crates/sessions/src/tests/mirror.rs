//! Ported from `test/sessions/mirror.test.ts`, for mirroring that is one pipeline: picture and
//! sound go to one sink.

use super::{World, connect, disconnect, select, until};
use farscreen_core::testing::{
    ConnectionCall, PipelineCall, capture_sources, receiver, screen, settle, window,
};
use farscreen_core::{
    EngineInput, LiveContainer, LiveFormat, MirrorEvent, PipelineEvent, PipelineOutput,
};
use farscreen_model::{
    CaptureSource, CaptureSourceKind, Command, ErrorCode, LatencyClass, ReceiverFamily::*,
    SessionState, TransportKind,
};

/// An Apple TV that mirrors.
fn mirroring(audio: bool) -> World {
    let w = World::new();
    *w.airplay.formats.borrow_mut() = vec![LiveFormat::AirplayMirror { audio }];
    let mut tv = receiver("atv", Airplay);
    tv.capabilities.live_video = true;
    tv.capabilities.live_latency = LatencyClass::Realtime;
    w.add_receiver(tv);
    w
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn mirroring_with_sound_one_pipeline_feeds_picture_and_sound_to_one_sink() {
    let w = mirroring(true);
    w.connect("atv", Some(screen())).await;
    assert_eq!(w.engine.pipelines.borrow().len(), 1);
    let p = w.engine.last();
    let output = match &*p.output.borrow() {
        PipelineOutput::Mirror {
            sound,
            key_frame_every,
            ..
        } => Some((sound.is_some(), key_frame_every.as_secs())),
        _ => None,
    };
    assert_eq!(output, Some((true, 10)));
    assert!(p.audio.get().is_some());
    let conn = w.conn(Airplay);
    let asked = conn.calls.borrow().iter().find_map(|c| match c {
        ConnectionCall::OpenMirror { want, audio } => Some((*want, *audio)),
        _ => None,
    });
    let (want, audio) = asked.unwrap();
    assert!(audio);
    // The picture stays within what the receiver accepted.
    assert!(p.video.get().unwrap().max_width <= want.width);
    let s = w.session("atv").unwrap();
    assert_eq!(
        (s.transport, s.latency, s.with_sound),
        (
            Some(TransportKind::AirplayMirror),
            Some(LatencyClass::Realtime),
            Some(true)
        )
    );
    // A receiver that lost data asks for a key frame.
    let sink = conn.sinks.borrow()[0].clone();
    sink.mirror
        .borrow()
        .as_ref()
        .unwrap()
        .send(MirrorEvent::KeyFrameWanted);
    settle().await;
    assert!(p.calls.borrow().contains(&PipelineCall::KeyFrame));

    assert!(
        w.run(Command::SessionPause {
            receiver_id: "atv".into()
        })
        .await
        .ok
    );
    assert!(p.calls.borrow().contains(&PipelineCall::Paused(true)));
    assert!(
        w.run(Command::SessionResume {
            receiver_id: "atv".into()
        })
        .await
        .ok
    );

    // Another window: switched in place.
    assert!(w.run(select(window())).await.ok);
    assert_eq!(w.engine.pipelines.borrow().len(), 1);
    let calls = p.calls.borrow().clone();
    let update = calls.iter().rev().find_map(|c| match c {
        PipelineCall::Update(u) => Some(u.clone()),
        _ => None,
    });
    let input = update.unwrap().input.unwrap();
    assert_eq!(
        input,
        EngineInput::Desktop {
            source_id: "window:7".into(),
            audio: true
        }
    );

    assert!(w.run(disconnect("atv")).await.ok);
    settle().await;
    assert!(p.stopped.get() && sink.closed.get());
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn without_sound_or_when_the_receiver_does_not_take_it_the_session_says_so() {
    let off = mirroring(false);
    off.store.change(|s| s.send_audio = false);
    off.connect("atv", Some(screen())).await;
    assert_eq!(off.engine.pipelines.borrow().len(), 1);
    let asked = off
        .conn(Airplay)
        .calls
        .borrow()
        .iter()
        .any(|c| matches!(c, ConnectionCall::OpenMirror { audio: false, .. }));
    assert!(asked);
    assert_eq!(off.session("atv").unwrap().with_sound, Some(false));

    // A receiver that takes no sound: first a stream, to get at the connection.
    let deaf = mirroring(true);
    let hls = LiveFormat::Hls {
        segments: LiveContainer::MpegTs,
        video: true,
        audio: true,
    };
    *deaf.airplay.formats.borrow_mut() = vec![hls];
    deaf.connect("atv", Some(screen())).await;
    deaf.conn(Airplay).silent_mirror.set(true);
    *deaf.airplay.formats.borrow_mut() = vec![LiveFormat::AirplayMirror { audio: true }];
    assert!(deaf.run(select(window())).await.ok);
    let p = deaf.engine.last();
    let sound = match &*p.output.borrow() {
        PipelineOutput::Mirror { sound, .. } => Some(sound.is_some()),
        _ => None,
    };
    assert_eq!(
        sound,
        Some(false),
        "no sound for a receiver that takes none"
    );
    assert_eq!(p.audio.get(), None);
    assert_eq!(deaf.session("atv").unwrap().with_sound, Some(false));

    // The sound capture cannot start: the picture still goes, without sound.
    let broken = mirroring(true);
    broken.connect("atv", Some(screen())).await;
    let p = broken.engine.last();
    p.events.send(PipelineEvent::Running {
        width: 1280,
        height: 720,
        sound: false,
    });
    settle().await;
    let s = broken.session("atv").unwrap();
    assert_eq!((s.state, s.with_sound), (SessionState::Active, Some(false)));
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_window_that_closes_while_its_mirroring_capture_starts_goes_to_the_manager_not_to_the_next_format()
 {
    let w = mirroring(false);
    w.store.change(|s| s.send_audio = false);
    let starting = w.engine.start_answers.hold();
    let pending = w.start(connect("atv", Some(window())));
    until("a capture starting", || {
        !w.engine.pipelines.borrow().is_empty()
    })
    .await;
    let displays: Vec<CaptureSource> = (capture_sources().into_iter())
        .filter(|s| s.kind == CaptureSourceKind::Display)
        .collect();
    w.sources.set(displays);
    starting.fail(ErrorCode::Closed, "The capture ended.");
    let _ = pending.await;
    until("the session ended", || w.sessions.list().is_empty()).await;
    assert!(
        w.notices()
            .iter()
            .any(|n| n.text == "The window you were sending was closed.")
    );
    assert_eq!(w.errors(), 0, "no engine error shown");
}
