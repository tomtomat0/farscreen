//! Sources that the desktop's own dialog picks, on Linux with Wayland. The dialog must open when the
//! user asked for something and at no other time.

use super::{World, connect, select, until, wait};
use farscreen_core::testing::{capture_sources, settle};
use farscreen_core::{ANSWER_LIMIT, EngineInput, LiveFormat, PipelineEvent};
use farscreen_model::{
    CaptureSource, ErrorCode, FarscreenError, NoticeLevel, PortalSource, ReceiverFamily::*,
    SessionState, SourceSpec,
};
use std::rc::Rc;
use std::time::Duration;

const DECLINED: &str = "Sharing the screen was declined.";

fn portal(which: PortalSource) -> SourceSpec {
    SourceSpec::Display {
        source_id: which.id().into(),
        display_id: None,
    }
}

fn world() -> World {
    let w = World::new();
    w.auto_rtc();
    let listed = PortalSource::ALL.iter().map(|which| CaptureSource {
        source_id: which.id().into(),
        display_id: None,
        ..capture_sources()[0].clone()
    });
    w.sources.set(listed.collect());
    w.add("page", Browser);
    w.add("other", Browser);
    w
}

fn state(w: &World, id: &str) -> Option<SessionState> {
    w.session(id).map(|s| s.state)
}

/// The source that the engine was asked for in its pipeline `n`.
fn asked(w: &World, n: usize) -> String {
    match &*w.engine.pipelines.borrow()[n].input.borrow() {
        EngineInput::Desktop { source_id, .. } => source_id.clone(),
        other => panic!("{other:?}"),
    }
}

fn stopped(code: ErrorCode, text: &str) -> PipelineEvent {
    PipelineEvent::Stopped(Some(Rc::new(FarscreenError::new(code, text))))
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_refusal_ends_the_session_with_its_reason_and_asks_nobody_again() {
    let w = world();
    for which in PortalSource::ALL {
        let before = w.engine.pipelines.borrow().len();
        (w.engine.start_answers).fail(ErrorCode::SourceGone, DECLINED);
        let result = w.run(connect("page", Some(portal(*which)))).await;
        assert_eq!(result.error.as_deref(), Some(DECLINED));
        until("the session ended", || w.sessions.list().is_empty()).await;
        let notices = w.notices();
        assert!(notices.iter().all(|n| n.level == NoticeLevel::Info));
        assert!(notices.iter().any(|n| n.text == DECLINED));
        wait(120_000).await;
        assert_eq!(w.engine.pipelines.borrow().len(), before + 1);
    }
}

/// Stopped with the button of the desktop, or the shared window closed.
#[tokio::test(flavor = "local", start_paused = true)]
async fn what_the_desktop_stopped_sharing_is_not_shared_again() {
    let w = world();
    w.run(select(portal(PortalSource::Chosen))).await;
    w.connect("page", None).await;
    let text = "The desktop stopped sharing.";
    (w.engine.last().events).send(stopped(ErrorCode::SourceGone, text));
    until("the session ended", || w.sessions.list().is_empty()).await;
    assert_eq!(w.errors(), 0);
    assert!(w.notices().iter().any(|n| n.text == text));
    wait(120_000).await;
    assert_eq!(w.engine.pipelines.borrow().len(), 1);
    assert_eq!(
        w.sessions.selected_source(),
        Some(portal(PortalSource::Chosen))
    );
}

/// A driver that offers another format after a failure is no reason for a second dialog.
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_refusal_while_mirroring_starts_does_not_try_the_next_format() {
    let w = world();
    *w.airplay.formats.borrow_mut() = vec![LiveFormat::AirplayMirror { audio: false }];
    w.add("atv", Airplay);
    let held = w.engine.start_answers.hold();
    let pending = w.start(connect("atv", Some(portal(PortalSource::Chosen))));
    until("a start", || w.engine.pipelines.borrow().len() == 1).await;
    *w.airplay.formats.borrow_mut() = vec![LiveFormat::WebRtc];
    held.fail(ErrorCode::SourceGone, DECLINED);
    assert!(!pending.await.unwrap().ok);
    until("the session ended", || w.sessions.list().is_empty()).await;
    assert_eq!(w.engine.pipelines.borrow().len(), 1);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn the_user_gets_time_to_answer() {
    let w = world();
    let held = w.engine.start_answers.hold();
    let pending = w.start(connect("page", Some(portal(PortalSource::New))));
    until("a start", || w.engine.pipelines.borrow().len() == 1).await;
    // Longer than any other start may take, and the engine still has time for the first picture.
    tokio::time::sleep(ANSWER_LIMIT + Duration::from_secs(30)).await;
    assert!(!pending.is_finished());
    held.release();
    assert!(pending.await.unwrap().ok);
    assert_eq!(state(&w, "page"), Some(SessionState::Active));
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn choosing_something_new_once_more_is_told_to_the_engine() {
    let w = world();
    let new = portal(PortalSource::New);
    let told = || {
        w.engine
            .chosen
            .borrow()
            .iter()
            .filter(|s| **s == new)
            .count()
    };
    w.connect("page", Some(new.clone())).await;
    let before = told();
    // The engine asks again for the pipeline that runs; the session has nothing to do.
    assert!(w.run(select(new.clone())).await.ok);
    settle().await;
    assert_eq!(told(), before + 1);
    assert_eq!(w.engine.pipelines.borrow().len(), 1);
    assert_eq!(state(&w, "page"), Some(SessionState::Active));
}

/// What was shared is gone, and only the user can open the dialog.
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_reconnect_that_would_have_to_ask_ends_the_session() {
    let w = world();
    w.connect("page", Some(portal(PortalSource::Chosen))).await;
    let text = "The desktop has to ask again.";
    w.engine.start_answers.fail(ErrorCode::SourceGone, text);
    (w.engine.last().events).send(stopped(ErrorCode::Internal, "The encoder failed."));
    until("the session ended", || w.sessions.list().is_empty()).await;
    assert!(w.notices().iter().any(|n| n.text == text));
    wait(120_000).await;
    assert_eq!(w.engine.pipelines.borrow().len(), 2);
}

/// The engine keeps what was shared for some seconds, for a receiver that comes back. Somebody who
/// stops and starts something new meanwhile has to be asked all the same.
#[tokio::test(flavor = "local", start_paused = true)]
async fn starting_something_new_asks_unless_another_receiver_shows_it() {
    let w = world();
    let new = portal(PortalSource::New);
    let told = || {
        w.engine
            .chosen
            .borrow()
            .iter()
            .filter(|s| **s == new)
            .count()
    };
    w.connect("page", Some(new.clone())).await;
    assert_eq!(told(), 1);
    // The same picture for one more.
    w.connect("other", Some(new.clone())).await;
    assert_eq!(told(), 1);
    assert!(w.run(farscreen_model::Command::SessionsStopAll).await.ok);
    until("nothing is sent", || w.sessions.list().is_empty()).await;
    w.connect("page", Some(new.clone())).await;
    assert_eq!(told(), 2);
    // The one that was chosen last needs no question.
    w.connect("other", Some(portal(PortalSource::Chosen))).await;
    assert_eq!(told(), 2);
}

/// A receiver that was away gets back what it showed. Its user is not at the computer, perhaps.
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_reconnect_takes_what_was_chosen_and_the_next_choice_asks_again() {
    let w = world();
    let new = portal(PortalSource::New);
    w.connect("page", Some(new.clone())).await;
    assert_eq!(asked(&w, 0), "screen:portal-new");
    for n in 1..3 {
        (w.engine.last().events).send(stopped(ErrorCode::Internal, "The encoder failed."));
        until("another pipeline", || {
            w.engine.pipelines.borrow().len() == n + 1
                && state(&w, "page") == Some(SessionState::Active)
        })
        .await;
        assert_eq!(asked(&w, n), "screen:portal");
        assert_eq!(w.session("page").unwrap().source, new);
    }
    // None of that was a wish of the user, for which the dialog could open.
    assert_eq!(*w.engine.chosen.borrow(), std::slice::from_ref(&new));
    // Another receiver is a wish of its own.
    w.connect("other", Some(new.clone())).await;
    assert_eq!(asked(&w, 3), "screen:portal-new");

    assert!(w.run(select(new)).await.ok);
    until("the source changed", || asked(&w, 2) == "screen:portal-new").await;
    assert_eq!(w.engine.pipelines.borrow().len(), 4);
}
