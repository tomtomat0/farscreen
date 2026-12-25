//! Sources that the desktop's own dialog picks, on Linux with Wayland. The dialog must open when the
//! user asked for something and at no other time.

use super::{World, connect, disconnect, select, until, wait};
use crate::SessionTimeouts;
use crate::manager::WENT_BACK;
use farscreen_core::testing::{ConnectionCall, PipelineCall, capture_sources, settle};
use farscreen_core::{
    ANSWER_LIMIT, EngineInput, LiveFormat, LiveStreamEvent, PipelineEvent, RtcLink, Shown,
};
use farscreen_model::{
    CaptureSource, Command, ErrorCode, FarscreenError, Notice, NoticeLevel, PortalSource,
    ReceiverFamily::*, SessionState, SourceSpec,
};
use std::rc::Rc;
use std::time::Duration;

pub(super) const DECLINED: &str = "Sharing the screen was declined.";

pub(super) fn portal(which: PortalSource) -> SourceSpec {
    SourceSpec::Display {
        source_id: which.id().into(),
        display_id: None,
    }
}

pub(super) fn world() -> World {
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

pub(super) fn state(w: &World, id: &str) -> Option<SessionState> {
    w.session(id).map(|s| s.state)
}

/// The source that the engine was asked for in its pipeline `n`.
pub(super) fn asked(w: &World, n: usize) -> String {
    match &*w.engine.pipelines.borrow()[n].input.borrow() {
        EngineInput::Desktop { source_id, .. } => source_id.clone(),
        other => panic!("{other:?}"),
    }
}

/// The picture of "page" ends, and trying again does not help.
pub(super) async fn fail_for_good(w: &World) {
    let text = "The encoder failed.";
    for _ in 0..SessionTimeouts::default().backoff.len() {
        w.engine.start_answers.fail(ErrorCode::Internal, text);
    }
    (w.engine.last().events).send(stopped(ErrorCode::Internal, text));
    until("it gives up", || {
        state(w, "page") == Some(SessionState::Error)
    })
    .await;
}

pub(super) fn stopped(code: ErrorCode, text: &str) -> PipelineEvent {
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

/// Whether it is said that sending has ended by itself. Not with Info on Linux: that is only seen in
/// the panel, which may be closed.
pub(super) fn is_told(w: &World, text: &str) -> bool {
    let level = match cfg!(target_os = "linux") {
        true => NoticeLevel::Warning,
        false => NoticeLevel::Info,
    };
    let told = |n: &Notice| n.text == text && n.level == level;
    w.notices().iter().any(told)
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
    assert!(is_told(&w, text));
    wait(120_000).await;
    assert_eq!(w.engine.pipelines.borrow().len(), 1);
    assert_eq!(
        w.sessions.selected_source(),
        Some(portal(PortalSource::Chosen))
    );
}

/// The error stays until somebody closes it, but not once the same device shows the picture.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "local", start_paused = true)]
async fn an_error_goes_when_the_next_try_works() {
    let w = world();
    let text = "Your desktop did not share the screen. Try again.";
    (w.engine.start_answers).fail(ErrorCode::Unsupported, text);
    let chosen = portal(PortalSource::Chosen);
    assert!(!w.run(connect("page", Some(chosen.clone()))).await.ok);
    until("the error", || w.errors() == 1).await;
    w.connect("other", Some(chosen.clone())).await;
    assert_eq!(w.errors(), 1, "another device says nothing about this one");
    w.connect("page", Some(chosen)).await;
    until("it works", || {
        state(&w, "page") == Some(SessionState::Active)
    })
    .await;
    assert_eq!(w.errors(), 0);
}

/// As before, where the picture was there once and the connection had to go.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "local", start_paused = true)]
async fn an_error_goes_when_the_device_is_chosen_again() {
    let w = world();
    let chosen = portal(PortalSource::Chosen);
    w.connect("page", Some(chosen.clone())).await;
    fail_for_good(&w).await;
    assert_eq!(w.errors(), 1);
    w.connect("page", Some(chosen)).await;
    assert_eq!(state(&w, "page"), Some(SessionState::Active));
    assert_eq!(w.errors(), 0);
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
    assert!(is_told(&w, text));
    wait(120_000).await;
    assert_eq!(w.engine.pipelines.borrow().len(), 2);
}

/// Bad Wi-Fi does not hide that the desktop has ended it.
#[tokio::test(flavor = "local", start_paused = true)]
async fn an_end_while_the_connection_is_unstable_is_told_as_well() {
    let w = world();
    w.connect("page", Some(portal(PortalSource::Chosen))).await;
    (w.engine.last().events).send(PipelineEvent::Link(RtcLink::Disconnected));
    until("it is unstable", || {
        state(&w, "page") == Some(SessionState::Reconnecting)
    })
    .await;
    let text = "The desktop stopped sharing.";
    (w.engine.last().events).send(stopped(ErrorCode::SourceGone, text));
    until("the session ended", || w.sessions.list().is_empty()).await;
    assert!(is_told(&w, text));
}

/// Somebody who starts it again after a failure and declines knows that nothing is sent.
#[tokio::test(flavor = "local", start_paused = true)]
async fn declining_after_a_failure_is_only_said_in_the_panel() {
    for id in ["page", "other"] {
        let w = world();
        let chosen = portal(PortalSource::Chosen);
        w.connect("page", Some(chosen.clone())).await;
        fail_for_good(&w).await;
        w.engine.start_answers.fail(ErrorCode::SourceGone, DECLINED);
        assert!(!w.run(connect(id, Some(chosen))).await.ok);
        until("the sessions ended", || w.sessions.list().is_empty()).await;
        let said = w.notices().into_iter().find(|n| n.text == DECLINED);
        assert_eq!(said.unwrap().level, NoticeLevel::Info, "{id}");
    }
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

/// Otherwise every later start would open the dialog.
#[tokio::test(flavor = "local", start_paused = true)]
async fn what_was_chosen_anew_is_sent_the_next_time() {
    let w = world();
    let new = portal(PortalSource::New);
    let selected = || w.sessions.selected_source().and_then(|s| s.portal());
    assert!(w.run(select(new.clone())).await.ok);
    // Somebody who declines has chosen nothing yet.
    w.engine.start_answers.fail(ErrorCode::SourceGone, DECLINED);
    assert!(!w.run(connect("page", None)).await.ok);
    until("the session ended", || w.sessions.list().is_empty()).await;
    assert_eq!(selected(), Some(PortalSource::New));

    w.connect("page", None).await;
    w.connect("other", None).await;
    assert!(w.run(disconnect("page")).await.ok);
    settle().await;
    assert_eq!(selected(), Some(PortalSource::New), "one still shows it");
    assert!(w.run(disconnect("other")).await.ok);
    until("both ended", || w.sessions.list().is_empty()).await;
    assert_eq!(selected(), Some(PortalSource::Chosen));
}

/// The warning about the end is out of date once something is sent again.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_new_start_takes_the_warning_about_the_last_end_away() {
    let w = world();
    let chosen = portal(PortalSource::Chosen);
    w.connect("page", Some(chosen.clone())).await;
    let text = "The desktop stopped sharing.";
    (w.engine.last().events).send(stopped(ErrorCode::SourceGone, text));
    until("the session ended", || w.sessions.list().is_empty()).await;
    assert!(is_told(&w, text));
    w.engine.start_answers.fail(ErrorCode::SourceGone, DECLINED);
    assert!(!w.run(connect("page", Some(chosen.clone()))).await.ok);
    assert!(is_told(&w, text), "nothing is sent yet");
    until("the session ended", || w.sessions.list().is_empty()).await;
    w.connect("page", Some(chosen)).await;
    assert!(!is_told(&w, text));
}

/// The next click must not send again without a question what was shared before.
#[tokio::test(flavor = "local", start_paused = true)]
async fn declining_something_new_is_no_choice_of_what_was_shown_before() {
    for before in [portal(PortalSource::Chosen), SourceSpec::Audio] {
        let w = world();
        let new = portal(PortalSource::New);
        w.connect("page", Some(before.clone())).await;
        fail_for_good(&w).await;
        assert!(w.run(select(new.clone())).await.ok);
        w.engine.start_answers.fail(ErrorCode::SourceGone, DECLINED);
        assert!(!w.run(connect("page", None)).await.ok);
        until("the session ended", || w.sessions.list().is_empty()).await;
        assert_eq!(w.sessions.selected_source(), Some(new), "{before:?}");
    }
}

/// The same when the user gives up while the dialog is open.
#[tokio::test(flavor = "local", start_paused = true)]
async fn leaving_while_the_dialog_is_open_is_no_choice_either() {
    let w = world();
    let new = portal(PortalSource::New);
    w.connect("page", Some(portal(PortalSource::Chosen))).await;
    fail_for_good(&w).await;
    assert!(w.run(select(new.clone())).await.ok);
    let before = w.engine.pipelines.borrow().len();
    let held = w.engine.start_answers.hold();
    let pending = w.start(connect("page", None));
    until("a start", || w.engine.pipelines.borrow().len() > before).await;
    assert!(w.run(disconnect("page")).await.ok);
    held.release();
    let _ = pending.await;
    until("the session ended", || w.sessions.list().is_empty()).await;
    assert_eq!(w.sessions.selected_source(), Some(new));
}

pub(super) const CHOSEN: PortalSource = PortalSource::Chosen;
pub(super) const NEW: PortalSource = PortalSource::New;
pub(super) const EXTRA: PortalSource = PortalSource::Virtual;

/// The desktop's dialog is over: the pipeline shows `now`, and not `declined`.
pub(super) fn shows(now: PortalSource, declined: Option<PortalSource>) -> Shown {
    Shown {
        source_id: now.id().into(),
        instead_of: declined.map(|which| which.id().into()),
    }
}

/// The user answers the dialog that pipeline `n` waits for.
async fn answer(w: &World, n: usize, shown: Shown) {
    let pipeline = w.engine.pipelines.borrow()[n].clone();
    pipeline.events.send(PipelineEvent::Shows(shown));
    settle().await;
}

/// The picture of pipeline `n` changes, and the dialog is open.
async fn change(w: &World, n: usize, to: PortalSource) {
    let pipeline = w.engine.pipelines.borrow()[n].clone();
    pipeline.asks.set(true);
    assert!(w.run(select(portal(to))).await.ok);
    until("the engine is asked", || asked(w, n) == to.id()).await;
    settle().await;
}

/// What the pages, the settings and the device `id` are said to show.
pub(super) fn named(w: &World, id: &str) -> [Option<PortalSource>; 3] {
    let state = w.base.state.snapshot();
    let stored = w.base.store.value("selectedSource");
    let stored = stored.map(|v| serde_json::from_value::<SourceSpec>(v).unwrap());
    let session = state.sessions.iter().find(|s| s.receiver_id == id);
    [
        state.selected_source.as_ref().and_then(SourceSpec::portal),
        stored.as_ref().and_then(SourceSpec::portal),
        session.and_then(|s| s.source.portal()),
    ]
}

pub(super) fn went_back(w: &World) -> usize {
    let told = |n: &&Notice| n.text == WENT_BACK && n.level == NoticeLevel::Warning;
    w.notices().iter().filter(told).count()
}

/// Everything names what is sent after the user has not agreed to a change, and so does the next start.
#[tokio::test(flavor = "local", start_paused = true)]
async fn after_a_declined_change_everything_names_what_is_sent() {
    for (before, wish, now) in [
        (CHOSEN, EXTRA, CHOSEN),
        (CHOSEN, NEW, CHOSEN),
        (NEW, EXTRA, CHOSEN),
        (EXTRA, NEW, EXTRA),
        (EXTRA, CHOSEN, EXTRA),
    ] {
        let case = format!("{before:?} to {wish:?}");
        let w = world();
        assert!(w.run(select(portal(before))).await.ok);
        w.connect("page", None).await;
        change(&w, 0, wish).await;
        let [panel, _, device] = named(&w, "page");
        assert_eq!([panel, device], [Some(before); 2], "{case}, being asked");
        assert_eq!(went_back(&w), 0);

        answer(&w, 0, shows(now, Some(wish))).await;
        assert_eq!(named(&w, "page"), [Some(now); 3], "{case}, declined");
        assert_eq!(state(&w, "page"), Some(SessionState::Active));
        assert_eq!(went_back(&w), 1, "{case}");

        assert!(w.run(disconnect("page")).await.ok);
        until("the session ended", || w.sessions.list().is_empty()).await;
        assert_eq!(went_back(&w), 0, "nothing is sent any more");
        w.connect("page", None).await;
        assert_eq!(asked(&w, 1), now.id(), "{case}, the next start");
    }
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn after_an_accepted_change_everything_names_the_new_source() {
    for (before, wish) in [(CHOSEN, EXTRA), (EXTRA, NEW), (EXTRA, CHOSEN)] {
        let w = world();
        assert!(w.run(select(portal(before))).await.ok);
        w.connect("page", None).await;
        change(&w, 0, wish).await;
        answer(&w, 0, shows(wish, None)).await;
        assert_eq!(named(&w, "page"), [Some(wish); 3]);
        assert_eq!(went_back(&w), 0);
    }
}

/// Presses the button that pauses or resumes.
pub(super) async fn pause(w: &World, id: &str, paused: bool) {
    let receiver_id = id.into();
    let command = match paused {
        true => Command::SessionPause { receiver_id },
        false => Command::SessionResume { receiver_id },
    };
    assert!(w.run(command).await.ok);
}

/// What pipeline `n` was told about pauses since the last look.
fn pauses(w: &World, n: usize) -> Vec<bool> {
    let calls = std::mem::take(&mut *w.engine.pipelines.borrow()[n].calls.borrow_mut());
    let paused = |call| match call {
        PipelineCall::Paused(paused) => Some(paused),
        _ => None,
    };
    calls.into_iter().filter_map(paused).collect()
}

/// Whoever pauses hides something. Something new shows up unpaused, but only once the desktop shares it.
#[tokio::test(flavor = "local", start_paused = true)]
async fn what_is_paused_stays_paused_when_a_change_is_declined() {
    for (before, wish, now) in [
        (CHOSEN, EXTRA, CHOSEN),
        (NEW, EXTRA, CHOSEN),
        (EXTRA, CHOSEN, EXTRA),
        (EXTRA, NEW, EXTRA),
    ] {
        for accepted in [false, true] {
            let case = format!("{before:?} to {wish:?}, {accepted}");
            let w = world();
            assert!(w.run(select(portal(before))).await.ok);
            w.connect("page", None).await;
            pause(&w, "page", true).await;
            assert_eq!(pauses(&w, 0).last(), Some(&true));
            change(&w, 0, wish).await;
            assert_eq!(
                state(&w, "page"),
                Some(SessionState::Paused),
                "{case}, being asked"
            );
            assert!(!pauses(&w, 0).contains(&false), "{case}, being asked");
            if accepted {
                answer(&w, 0, shows(wish, None)).await;
                assert_eq!(state(&w, "page"), Some(SessionState::Active), "{case}");
                assert_eq!(pauses(&w, 0), [false], "{case}");
                continue;
            }
            answer(&w, 0, shows(now, Some(wish))).await;
            answer(&w, 0, shows(now, None)).await;
            wait(5000).await;
            assert_eq!(state(&w, "page"), Some(SessionState::Paused), "{case}");
            assert!(!pauses(&w, 0).contains(&false), "{case}");
            assert_eq!(named(&w, "page"), [Some(now); 3], "{case}");
            pause(&w, "page", false).await;
            assert_eq!(pauses(&w, 0), [false]);
            assert_eq!(state(&w, "page"), Some(SessionState::Active));
        }
    }
}

/// What is sent already is nothing new, also by its other name and in place of a wish that waits for the
/// desktop.
#[tokio::test(flavor = "local", start_paused = true)]
async fn choosing_what_is_sent_already_ends_no_pause() {
    for (sent, wish, again) in [
        (NEW, None, CHOSEN),
        (CHOSEN, None, CHOSEN),
        (EXTRA, None, EXTRA),
        (NEW, Some(EXTRA), CHOSEN),
        (CHOSEN, Some(EXTRA), CHOSEN),
        (EXTRA, Some(NEW), EXTRA),
    ] {
        for id in ["page", "tv"] {
            let case = format!("{sent:?} {wish:?} {again:?} {id}");
            let w = world();
            w.add("tv", Cast);
            assert!(w.run(select(portal(sent))).await.ok);
            w.connect(id, None).await;
            pause(&w, id, true).await;
            let (told, told_tv);
            let calls = match id {
                "page" => {
                    told = w.engine.last();
                    told.asks.set(wish.is_some());
                    &told.calls
                }
                _ => {
                    told_tv = w.live.last();
                    told_tv.asks.set(wish.is_some());
                    &told_tv.calls
                }
            };
            calls.borrow_mut().clear();
            if let Some(wish) = wish {
                assert!(w.run(select(portal(wish))).await.ok);
                settle().await;
            }
            assert!(w.run(select(portal(again))).await.ok);
            settle().await;
            if wish.is_some() {
                let shown = shows(again, None);
                match id {
                    "page" => (w.engine.last().events).send(PipelineEvent::Shows(shown)),
                    _ => (w.live.last().events).send(LiveStreamEvent::Shows(shown)),
                };
            }
            wait(5000).await;
            assert_eq!(state(&w, id), Some(SessionState::Paused), "{case}");
            let goes_on = PipelineCall::Paused(false);
            assert!(!calls.borrow().contains(&goes_on), "{case}");
            assert_eq!(named(&w, id)[..2], [Some(again); 2], "{case}");
            // Also not with the click on the device.
            w.connect(id, None).await;
            assert_eq!(state(&w, id), Some(SessionState::Paused), "{case}");
            if wish.is_none() {
                // Another pipeline or source would not have the picture of the pause.
                assert!(calls.borrow().is_empty(), "{case}");
            }

            pause(&w, id, false).await;
            assert_eq!(state(&w, id), Some(SessionState::Active), "{case}");
            assert_eq!(calls.borrow().last(), Some(&goes_on), "{case}");
        }
    }
}

/// After a reconnect it has the name of what was chosen last already.
#[tokio::test(flavor = "local", start_paused = true)]
async fn choosing_what_a_reconnect_took_up_ends_no_pause() {
    let w = world();
    w.connect("page", Some(portal(NEW))).await;
    (w.engine.last().events).send(stopped(ErrorCode::Internal, "The encoder failed."));
    until("another pipeline", || {
        w.engine.pipelines.borrow().len() == 2 && state(&w, "page") == Some(SessionState::Active)
    })
    .await;
    pause(&w, "page", true).await;
    pauses(&w, 1);
    assert!(w.run(select(portal(CHOSEN))).await.ok);
    wait(5000).await;
    assert_eq!(state(&w, "page"), Some(SessionState::Paused));
    assert!(!pauses(&w, 1).contains(&false));
    // Something new is a question, and its answer ends the pause.
    change(&w, 1, NEW).await;
    assert_eq!(state(&w, "page"), Some(SessionState::Paused));
    answer(&w, 1, shows(NEW, None)).await;
    assert_eq!(state(&w, "page"), Some(SessionState::Active));
}

/// Two devices fetch one stream, and the paused one keeps its last picture by itself. After a yes that would
/// be another source than the one that is named.
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_picture_from_before_goes_also_beside_another_device() {
    for (accepted, now) in [(true, EXTRA), (false, CHOSEN)] {
        let w = world();
        w.add("tv", Cast);
        w.add("tv2", Cast);
        assert!(w.run(select(portal(CHOSEN))).await.ok);
        w.connect("tv", None).await;
        w.connect("tv2", None).await;
        let shared = w.live.last();
        shared.asks.set(true);
        assert!(w.run(select(portal(EXTRA))).await.ok);
        settle().await;
        pause(&w, "tv", true).await;
        let loads = |n: usize| {
            let calls = w.driver(Cast).connections.borrow()[n]
                .calls
                .borrow()
                .clone();
            let load = |c: &&ConnectionCall| matches!(c, ConnectionCall::Load(_));
            calls.iter().filter(load).count()
        };
        assert_eq!([loads(0), loads(1)], [1, 1]);
        let shown = shows(now, (!accepted).then_some(EXTRA));
        shared.events.send(LiveStreamEvent::Shows(shown));
        wait(5000).await;
        let new = usize::from(accepted);
        assert_eq!([loads(0), loads(1)], [1 + new, 1], "{accepted}");
        assert_eq!(w.live.streams.borrow().len(), 1 + new);
        // Black, as it starts paused.
        assert_eq!(w.live.last().request.paused, accepted);
        assert_eq!(state(&w, "tv"), Some(SessionState::Paused));
        assert_eq!(state(&w, "tv2"), Some(SessionState::Active));
        for id in ["tv", "tv2"] {
            assert_eq!(named(&w, id), [Some(now); 3]);
        }
        assert!(!shared.stopped.get());

        pause(&w, "tv", false).await;
        assert_eq!(state(&w, "tv"), Some(SessionState::Active));
        if accepted {
            let goes_on = PipelineCall::Paused(false);
            assert_eq!(w.live.last().calls.borrow().last(), Some(&goes_on));
        }
    }
}

/// Sound alone needs nobody's answer, so it is there again after a refusal, and paused if it was.
#[tokio::test(flavor = "local", start_paused = true)]
async fn after_a_refusal_the_sound_goes_on() {
    for paused in [false, true] {
        let w = world();
        w.add("tv", Cast);
        w.add("speaker", Airplay);
        assert!(w.run(select(SourceSpec::Audio)).await.ok);
        for id in ["page", "tv", "speaker"] {
            w.connect(id, None).await;
            if paused {
                pause(&w, id, true).await;
            }
        }
        let sending = match paused {
            true => SessionState::Paused,
            false => SessionState::Active,
        };
        let page = w.engine.start_answers.hold();
        let tv = w.live.create_answers.hold();
        let wish = w.start(select(portal(EXTRA)));
        settle().await;
        // Nothing is sent there, and that is said.
        assert_eq!(state(&w, "page"), Some(SessionState::Connecting));
        // The stream goes on until there is another.
        assert_eq!(state(&w, "tv"), Some(sending));
        assert_eq!(w.session("tv").unwrap().source, SourceSpec::Audio);
        assert!(!w.live.streams.borrow()[0].stopped.get());
        assert_eq!(w.sessions.selected_source(), Some(SourceSpec::Audio));

        for held in [page, tv] {
            held.fail(ErrorCode::SourceGone, DECLINED);
        }
        assert!(wish.await.unwrap().ok);
        settle().await;
        for id in ["page", "tv"] {
            assert_eq!(state(&w, id), Some(sending), "{id}");
        }
        for id in ["page", "tv", "speaker"] {
            assert_eq!(w.session(id).unwrap().source, SourceSpec::Audio, "{id}");
        }
        assert_eq!(*w.engine.last().input.borrow(), EngineInput::Audio);
        assert_eq!(w.engine.last().started_paused, paused);
        assert_eq!(w.sessions.selected_source(), Some(SourceSpec::Audio));
        let stored = w.base.store.value("selectedSource");
        assert_eq!(stored, serde_json::to_value(SourceSpec::Audio).ok());
        assert_eq!(went_back(&w), 1);
        assert!(w.notices().iter().all(|n| n.text != DECLINED));
        assert!(!w.engine.waits.get(), "nobody waits for the click any more");
    }
}

/// The same after a yes.
#[tokio::test(flavor = "local", start_paused = true)]
async fn after_a_yes_a_picture_comes_in_place_of_the_sound() {
    let w = world();
    w.connect("page", Some(SourceSpec::Audio)).await;
    pause(&w, "page", true).await;
    assert!(w.run(select(portal(EXTRA))).await.ok);
    settle().await;
    assert_eq!(state(&w, "page"), Some(SessionState::Active));
    assert_eq!(named(&w, "page"), [Some(EXTRA); 3]);
    assert!(!w.engine.last().started_paused);
    // That it has ended later is no refusal, after which the sound would come back.
    let text = "The desktop stopped sharing.";
    (w.engine.last().events).send(stopped(ErrorCode::SourceGone, text));
    until("the session ended", || w.sessions.list().is_empty()).await;
    assert!(is_told(&w, text));
}

/// The last word is that of the user, whatever the desktop says after it.
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_pause_made_while_the_desktop_asks_counts() {
    for (first, pressed) in [
        (false, &[true][..]),
        (true, &[false]),
        (true, &[false, true]),
        (true, &[true]),
    ] {
        for accepted in [false, true] {
            let w = world();
            assert!(w.run(select(portal(CHOSEN))).await.ok);
            w.connect("page", None).await;
            pause(&w, "page", first).await;
            change(&w, 0, EXTRA).await;
            for paused in pressed {
                pause(&w, "page", *paused).await;
            }
            let last = *pressed.last().unwrap();
            pauses(&w, 0);
            answer(
                &w,
                0,
                match accepted {
                    true => shows(EXTRA, None),
                    false => shows(CHOSEN, Some(EXTRA)),
                },
            )
            .await;
            wait(5000).await;
            assert!(
                !pauses(&w, 0).contains(&!last),
                "{first} {pressed:?} {accepted}"
            );
            let wanted = match last {
                true => SessionState::Paused,
                false => SessionState::Active,
            };
            assert_eq!(state(&w, "page"), Some(wanted));
        }
    }
}

/// The dialog goes with the connection, also where the receiver is paused and would get its picture back:
/// nobody would hear the answer, and what is sent later would go by the wrong name.
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_paused_stream_is_not_kept_while_the_desktop_asks() {
    for first in [false, true] {
        let w = world();
        w.add("tv", Cast);
        assert!(w.run(select(portal(CHOSEN))).await.ok);
        w.connect("tv", None).await;
        if first {
            pause(&w, "tv", true).await;
        }
        let real = w.live.last();
        real.asks.set(true);
        w.start(select(portal(EXTRA)));
        settle().await;
        pause(&w, "tv", true).await;
        let asking = w.live.create_answers.hold();
        w.conn(Cast).close(false, "gone");
        settle().await;
        assert!(real.stopped.get(), "the dialog is still open");
        // The user closes the dialog that is gone by now.
        real.events.send(LiveStreamEvent::Shows(Shown {
            source_id: CHOSEN.id().into(),
            instead_of: Some(EXTRA.id().into()),
        }));
        until("the desktop asks again", || {
            w.live.streams.borrow().len() == 2
        })
        .await;
        let next = w.live.last();
        assert!(next.request.paused);
        let EngineInput::Desktop { source_id, .. } = &next.request.input else {
            panic!("{:?}", next.request.input);
        };
        assert_eq!(source_id, EXTRA.id());
        asking.release();
        until("it is paused", || {
            state(&w, "tv") == Some(SessionState::Paused)
        })
        .await;
        assert_eq!(named(&w, "tv"), [Some(EXTRA); 3]);
        pause(&w, "tv", false).await;
        assert_eq!(state(&w, "tv"), Some(SessionState::Active));
        assert_eq!(
            next.calls.borrow().last(),
            Some(&PipelineCall::Paused(false))
        );
        assert_eq!(w.live.streams.borrow().len(), 2);
    }
}

/// A change of the sound needs another pipeline, and the dialog would go with the one that waits for it.
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_change_of_the_sound_waits_for_the_answer() {
    for (accepted, now) in [(true, EXTRA), (false, CHOSEN)] {
        let w = world();
        w.store.change(|s| s.send_audio = false);
        assert!(w.run(select(portal(CHOSEN))).await.ok);
        w.connect("page", None).await;
        change(&w, 0, EXTRA).await;
        w.store.change(|s| s.send_audio = true);
        wait(5000).await;
        assert_eq!(w.engine.pipelines.borrow().len(), 1, "{now:?}");
        assert!(!w.engine.last().stopped.get());
        answer(&w, 0, shows(now, (!accepted).then_some(EXTRA))).await;
        until("the sound", || w.engine.pipelines.borrow().len() == 2).await;
        assert!(w.engine.last().audio.get().is_some());
        assert_eq!(asked(&w, 1), now.id());
        settle().await;
        assert_eq!(state(&w, "page"), Some(SessionState::Active));
        assert_eq!(named(&w, "page"), [Some(now); 3]);
    }
}

/// Once more with a pause, which hides the screen also after the dialog.
#[tokio::test(flavor = "local", start_paused = true)]
async fn after_a_declined_change_the_sound_waits_for_the_end_of_the_pause() {
    let w = world();
    w.store.change(|s| s.send_audio = false);
    assert!(w.run(select(portal(CHOSEN))).await.ok);
    w.connect("page", None).await;
    pause(&w, "page", true).await;
    change(&w, 0, EXTRA).await;
    w.store.change(|s| s.send_audio = true);
    answer(&w, 0, shows(CHOSEN, Some(EXTRA))).await;
    wait(5000).await;
    assert_eq!(w.engine.pipelines.borrow().len(), 1);
    assert!(!pauses(&w, 0).contains(&false));
    assert_eq!(state(&w, "page"), Some(SessionState::Paused));
    pause(&w, "page", false).await;
    until("the sound", || w.engine.pipelines.borrow().len() == 2).await;
    assert!(w.engine.last().audio.get().is_some());
    assert!(!w.engine.last().started_paused);
    assert_eq!(asked(&w, 1), CHOSEN.id());
}

/// The page was loaded again: the dialog went with the connection, and is still what the user wants.
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_receiver_that_comes_back_while_the_desktop_asks_has_it_ask_again() {
    let w = world();
    let told = || std::mem::take(&mut *w.engine.chosen.borrow_mut());
    assert!(w.run(select(portal(CHOSEN))).await.ok);
    w.connect("page", None).await;
    w.connect("other", None).await;
    for n in 0..2 {
        w.engine.pipelines.borrow()[n].asks.set(true);
    }
    assert!(w.run(select(portal(EXTRA))).await.ok);
    until("both ask", || {
        asked(&w, 0) == EXTRA.id() && asked(&w, 1) == EXTRA.id()
    })
    .await;
    settle().await;
    told();
    // The dialog is still open for the other one, which this joins.
    let lose = |n: usize| {
        let pipeline = w.engine.pipelines.borrow()[n].clone();
        pipeline.events.send(PipelineEvent::Link(RtcLink::Closed));
    };
    lose(0);
    until("another start", || w.engine.pipelines.borrow().len() == 3).await;
    assert!(told().is_empty());
    settle().await;
    // A page that is loaded again closes its connection, here both at once.
    for page in w.driver(Browser).connections.take() {
        page.close(false, "gone");
    }
    // What showed the dialog has to end first, or it would open another one.
    settle().await;
    assert!(told().is_empty());
    until("starts with one dialog", || {
        w.engine.pipelines.borrow().len() == 5
    })
    .await;
    assert_eq!([asked(&w, 3), asked(&w, 4)], [EXTRA.id(); 2]);
    assert_eq!(told(), [portal(EXTRA)]);
}

/// A receiver may ask for a code first. Whoever gives up then has not chosen anything for a later start.
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_choice_ends_with_the_last_receiver_that_waits_for_it() {
    let w = world();
    let held = w.engine.start_answers.hold();
    let pending = w.start(connect("page", Some(portal(CHOSEN))));
    until("a start", || w.engine.pipelines.borrow().len() == 1).await;
    assert!(w.engine.waits.get());
    assert!(w.run(disconnect("page")).await.ok);
    until("the session ended", || w.sessions.list().is_empty()).await;
    assert!(!w.engine.waits.get());
    drop((held, pending));
}

/// A receiver that needs no picture, or never gets there, has no use for the click. Another one that comes
/// back by itself must not take it: the user may have stopped the share in the desktop meanwhile.
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_choice_does_not_wait_for_a_receiver_that_comes_back() {
    for speaker in [true, false] {
        let w = world();
        w.connect("page", Some(portal(CHOSEN))).await;
        (w.engine.last().events).send(stopped(ErrorCode::Internal, "The picture stopped."));
        until("it is taken up again", || {
            state(&w, "page") == Some(SessionState::Reconnecting)
        })
        .await;
        let id = match speaker {
            true => {
                w.add("speaker", Airplay);
                "speaker"
            }
            false => {
                w.browser
                    .connect_answers
                    .fail(ErrorCode::Unreachable, "It is off.");
                "other"
            }
        };
        let done = w.run(connect(id, Some(portal(CHOSEN)))).await;
        assert_eq!(done.ok, speaker);
        settle().await;
        assert!(!w.engine.waits.get(), "{speaker}");
    }
}

/// The dialog goes away with the sending, and was no choice. What was chosen last could be a screen that
/// was shared some time before the extra one.
#[tokio::test(flavor = "local", start_paused = true)]
async fn stopping_while_the_desktop_asks_never_leads_to_an_earlier_screen() {
    for (wish, next) in [(NEW, NEW), (CHOSEN, EXTRA)] {
        let w = world();
        assert!(w.run(select(portal(EXTRA))).await.ok);
        w.connect("page", None).await;
        change(&w, 0, wish).await;
        assert!(w.run(disconnect("page")).await.ok);
        until("the session ended", || w.sessions.list().is_empty()).await;
        assert_eq!(named(&w, "page")[..2], [Some(next); 2], "{wish:?}");
        w.connect("page", None).await;
        assert_eq!(asked(&w, 1), next.id(), "{wish:?}");
    }
}

/// The same when the receiver has gone meanwhile.
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_failure_while_the_desktop_asks_does_not_lead_to_an_earlier_screen() {
    let w = world();
    assert!(w.run(select(portal(EXTRA))).await.ok);
    w.connect("page", None).await;
    change(&w, 0, NEW).await;
    (w.engine.last().events).send(stopped(ErrorCode::Internal, "The capture failed."));
    until("another start", || w.engine.pipelines.borrow().len() == 2).await;
    assert_eq!(asked(&w, 1), NEW.id());
}

/// Another wish while the dialog is open for the one before.
#[tokio::test(flavor = "local", start_paused = true)]
async fn an_answer_to_an_earlier_question_is_not_taken_for_the_newer_wish() {
    let w = world();
    assert!(w.run(select(portal(CHOSEN))).await.ok);
    w.connect("page", None).await;
    change(&w, 0, EXTRA).await;
    change(&w, 0, NEW).await;
    // They were on their way already. The desktop asks about the newer one next.
    answer(&w, 0, shows(CHOSEN, Some(EXTRA))).await;
    assert_eq!(named(&w, "page")[2], Some(CHOSEN));
    assert_eq!(went_back(&w), 0);
    answer(&w, 0, shows(EXTRA, None)).await;
    let [panel, _, device] = named(&w, "page");
    assert_eq!([panel, device], [Some(EXTRA); 2]);

    answer(&w, 0, shows(EXTRA, Some(NEW))).await;
    assert_eq!(named(&w, "page"), [Some(EXTRA); 3]);
    assert_eq!(went_back(&w), 1);
}

/// The answer to one wish crosses the same wish made anew.
#[tokio::test(flavor = "local", start_paused = true)]
async fn what_the_engine_shows_in_the_end_is_named_in_any_case() {
    let w = world();
    assert!(w.run(select(portal(CHOSEN))).await.ok);
    w.connect("page", None).await;
    change(&w, 0, EXTRA).await;
    answer(&w, 0, shows(CHOSEN, Some(EXTRA))).await;
    answer(&w, 0, shows(EXTRA, None)).await;
    assert_eq!(named(&w, "page"), [Some(EXTRA); 3]);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn what_was_declined_can_be_chosen_again() {
    let w = world();
    assert!(w.run(select(portal(CHOSEN))).await.ok);
    w.connect("page", None).await;
    change(&w, 0, EXTRA).await;
    answer(&w, 0, shows(CHOSEN, Some(EXTRA))).await;
    let chosen = w.engine.chosen.borrow().len();
    change(&w, 0, EXTRA).await;
    assert_eq!(went_back(&w), 0, "the user is asked anew");
    assert_eq!(w.engine.chosen.borrow()[chosen..], [portal(EXTRA)]);
    answer(&w, 0, shows(EXTRA, None)).await;
    assert_eq!(named(&w, "page"), [Some(EXTRA); 3]);
}

/// "Something new" once more for a picture that is there: the engine asks without the session.
#[tokio::test(flavor = "local", start_paused = true)]
async fn declining_another_new_choice_keeps_the_last_one() {
    let w = world();
    assert!(w.run(select(portal(NEW))).await.ok);
    w.connect("page", None).await;
    assert!(w.run(select(portal(NEW))).await.ok);
    answer(&w, 0, shows(CHOSEN, Some(NEW))).await;
    assert_eq!(named(&w, "page"), [Some(CHOSEN); 3]);
    assert_eq!(went_back(&w), 1);
}

/// Every device has a pipeline of its own here, and all wait for one dialog.
#[tokio::test(flavor = "local", start_paused = true)]
async fn devices_with_the_same_picture_go_back_together() {
    let w = world();
    w.add("speaker", Airplay);
    assert!(w.run(select(portal(EXTRA))).await.ok);
    w.connect("page", None).await;
    w.connect("other", None).await;
    w.connect("speaker", None).await;
    w.engine.pipelines.borrow()[1].asks.set(true);
    change(&w, 0, NEW).await;
    answer(&w, 0, shows(EXTRA, Some(NEW))).await;
    assert_eq!(named(&w, "page"), [Some(EXTRA); 3]);
    answer(&w, 1, shows(EXTRA, Some(NEW))).await;
    assert_eq!(named(&w, "other"), [Some(EXTRA); 3]);
    // It only gets the sound, and has nothing to go back to.
    assert_eq!(named(&w, "speaker"), [Some(EXTRA); 3]);
    assert_eq!(went_back(&w), 1);
}

/// No name fits all of them, so the next start has to ask.
#[tokio::test(flavor = "local", start_paused = true)]
async fn devices_that_go_back_to_different_pictures_leave_a_choice_that_asks() {
    let w = world();
    assert!(w.run(select(portal(CHOSEN))).await.ok);
    w.connect("page", None).await;
    w.connect("other", Some(portal(EXTRA))).await;
    w.engine.pipelines.borrow()[1].asks.set(true);
    change(&w, 0, NEW).await;
    answer(&w, 0, shows(CHOSEN, Some(NEW))).await;
    answer(&w, 1, shows(EXTRA, Some(NEW))).await;
    assert_eq!(named(&w, "page"), [Some(NEW), Some(NEW), Some(CHOSEN)]);
    assert_eq!(named(&w, "other")[2], Some(EXTRA));
}

/// One that joins while the desktop asks has shown nothing yet, and ends with the refusal.
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_device_that_only_joined_the_question_does_not_end_the_others() {
    let w = world();
    assert!(w.run(select(portal(CHOSEN))).await.ok);
    w.connect("page", None).await;
    change(&w, 0, EXTRA).await;
    let held = w.engine.start_answers.hold();
    let joining = w.start(connect("other", None));
    until("a start", || w.engine.pipelines.borrow().len() == 2).await;
    assert_eq!(asked(&w, 1), EXTRA.id());
    held.fail(ErrorCode::SourceGone, DECLINED);
    assert!(!joining.await.unwrap().ok);
    until("it ended", || w.session("other").is_none()).await;
    assert_eq!(state(&w, "page"), Some(SessionState::Active));
    answer(&w, 0, shows(CHOSEN, Some(EXTRA))).await;
    assert_eq!(named(&w, "page"), [Some(CHOSEN); 3]);
}

/// Devices that fetch the same stream.
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_shared_stream_goes_back_for_all_its_devices() {
    let w = world();
    w.add("tv", Cast);
    w.add("tv2", Cast);
    assert!(w.run(select(portal(CHOSEN))).await.ok);
    w.connect("tv", None).await;
    w.connect("tv2", None).await;
    let stream = w.live.last();
    stream.asks.set(true);
    assert!(w.run(select(portal(EXTRA))).await.ok);
    settle().await;
    assert_eq!(w.live.streams.borrow().len(), 1);
    assert_eq!(named(&w, "tv2")[2], Some(CHOSEN));

    // Whoever comes now does not get the picture that is still repeated.
    w.add("tv3", Cast);
    let held = w.live.create_answers.hold();
    let joining = w.start(connect("tv3", None));
    until("a stream of its own", || w.live.streams.borrow().len() == 2).await;
    held.fail(ErrorCode::SourceGone, DECLINED);
    assert!(!joining.await.unwrap().ok);

    let shown = LiveStreamEvent::Shows(shows(CHOSEN, Some(EXTRA)));
    stream.events.send(shown);
    settle().await;
    for id in ["tv", "tv2"] {
        assert_eq!(named(&w, id), [Some(CHOSEN); 3]);
    }
    assert_eq!(went_back(&w), 1);
    // It is known as what it shows, so that others can share it again.
    w.connect("tv3", None).await;
    assert_eq!(w.live.streams.borrow().len(), 2);
}

/// Nobody is asked for a receiver that only gets sound, so it is no reason to take the wish for a choice.
#[tokio::test(flavor = "local", start_paused = true)]
async fn sound_alone_is_no_answer_to_the_desktop() {
    for (wish, next) in [(NEW, NEW), (CHOSEN, EXTRA)] {
        for order in [["page", "speaker"], ["speaker", "page"]] {
            for at_once in [true, false] {
                let case = format!("{wish:?} {order:?} {at_once}");
                let w = world();
                w.add("speaker", Airplay);
                assert!(w.run(select(portal(EXTRA))).await.ok);
                for id in order {
                    w.connect(id, None).await;
                }
                let n = usize::from(order[0] == "speaker");
                change(&w, n, wish).await;
                if at_once {
                    assert!(w.run(farscreen_model::Command::SessionsStopAll).await.ok);
                } else {
                    for id in order {
                        assert!(w.run(disconnect(id)).await.ok);
                    }
                }
                until("they ended", || w.sessions.list().is_empty()).await;
                assert_eq!(named(&w, "page")[..2], [Some(next); 2], "{case}");
                w.connect("page", None).await;
                assert_eq!(asked(&w, 2), next.id(), "{case}");
            }
        }
    }
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_choice_that_was_made_for_sound_alone_still_has_to_be_made() {
    let w = world();
    w.add("speaker", Airplay);
    assert!(w.run(select(portal(EXTRA))).await.ok);
    w.connect("speaker", None).await;
    assert!(w.run(select(portal(NEW))).await.ok);
    settle().await;
    assert_eq!(named(&w, "speaker"), [Some(NEW); 3]);

    // The wish of now, as the first picture may come long after the speaker.
    let told = w.engine.chosen.borrow().len();
    w.connect("page", None).await;
    assert_eq!(asked(&w, 1), NEW.id());
    assert_eq!(w.engine.chosen.borrow()[told..], [portal(NEW)]);

    // That was the choice, and it ends with the picture.
    assert!(w.run(disconnect("page")).await.ok);
    settle().await;
    assert_eq!(named(&w, "speaker"), [Some(CHOSEN); 3]);

    assert!(w.run(select(portal(NEW))).await.ok);
    assert!(w.run(disconnect("speaker")).await.ok);
    until("it ended", || w.sessions.list().is_empty()).await;
    assert_eq!(named(&w, "page")[..2], [Some(NEW); 2]);
}

/// The list is short until the desktop's portal has answered, and while its part for the desktop is away.
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_portal_that_is_away_for_a_moment_changes_no_choice() {
    for stored in [EXTRA, NEW] {
        let w = world();
        assert!(w.run(select(portal(stored))).await.ok);
        let all = farscreen_core::SourcesService::list(&*w.sources);
        w.sources.set(all[..1].to_vec());
        settle().await;
        assert_eq!(named(&w, "page")[..2], [Some(stored); 2]);
        w.connect("page", None).await;
        assert_eq!(asked(&w, 0), stored.id());
        assert!(w.run(disconnect("page")).await.ok);
    }
    // On an X11 desktop there is no portal to wait for.
    let w = world();
    assert!(w.run(select(portal(EXTRA))).await.ok);
    w.sources.set(capture_sources());
    settle().await;
    assert_eq!(named(&w, "page")[..2], [None; 2]);
}

/// Somebody who declines to share something more has not stopped what is sent already.
#[tokio::test(flavor = "local", start_paused = true)]
async fn declining_for_one_device_leaves_the_others_alone() {
    // Sound that plays, and the picture of a device that has come back once.
    for (id, wish) in [("speaker", EXTRA), ("page", NEW)] {
        let w = world();
        w.add("speaker", Airplay);
        assert!(w.run(select(portal(wish))).await.ok);
        w.connect(id, None).await;
        if id == "page" {
            (w.engine.last().events).send(stopped(ErrorCode::Internal, "The encoder failed."));
            until("another pipeline", || {
                w.engine.pipelines.borrow().len() == 2
                    && state(&w, id) == Some(SessionState::Active)
            })
            .await;
        }
        w.engine.start_answers.fail(ErrorCode::SourceGone, DECLINED);
        assert!(!w.run(connect("other", None)).await.ok);
        until("it ended", || w.session("other").is_none()).await;
        settle().await;
        assert_eq!(state(&w, id), Some(SessionState::Active), "{id}");
        let said = w.notices().into_iter().find(|n| n.text == DECLINED);
        assert_eq!(said.unwrap().level, NoticeLevel::Info);
    }
}

/// Stopped with the button of the desktop. Each device hears that about its own share, and what is sent
/// besides goes with the last one.
#[tokio::test(flavor = "local", start_paused = true)]
async fn the_sound_ends_with_the_last_picture_that_the_desktop_shared() {
    let w = world();
    w.add("speaker", Airplay);
    w.connect("page", Some(portal(CHOSEN))).await;
    w.connect("other", Some(portal(CHOSEN))).await;
    w.connect("speaker", Some(portal(CHOSEN))).await;
    let text = "The desktop stopped sharing.";
    let end = |n: usize| {
        let pipeline = w.engine.pipelines.borrow()[n].clone();
        pipeline.events.send(stopped(ErrorCode::SourceGone, text));
    };
    end(0);
    until("the page ended", || w.session("page").is_none()).await;
    settle().await;
    assert_eq!(state(&w, "other"), Some(SessionState::Active));
    assert_eq!(state(&w, "speaker"), Some(SessionState::Active));
    end(1);
    until("all ended", || w.sessions.list().is_empty()).await;
    assert!(is_told(&w, text));
}

/// It would share again what the user has just stopped.
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_device_that_is_away_ends_with_what_the_desktop_stopped() {
    let w = world();
    w.connect("page", Some(portal(CHOSEN))).await;
    w.connect("other", Some(portal(CHOSEN))).await;
    w.engine.start_answers.fail(ErrorCode::Internal, "Not yet.");
    let first = w.engine.pipelines.borrow()[0].clone();
    (first.events).send(stopped(ErrorCode::Internal, "The encoder failed."));
    until("it waits", || {
        state(&w, "page") == Some(SessionState::Reconnecting)
    })
    .await;
    let text = "The desktop stopped sharing.";
    let second = w.engine.pipelines.borrow()[1].clone();
    second.events.send(stopped(ErrorCode::SourceGone, text));
    until("both ended", || w.sessions.list().is_empty()).await;
    let started = w.engine.pipelines.borrow().len();
    wait(120_000).await;
    assert_eq!(w.engine.pipelines.borrow().len(), started);
}
