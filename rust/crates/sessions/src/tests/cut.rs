//! Receivers that lose their connection while the desktop's dialog is open.

use super::portal::{
    CHOSEN, DECLINED, EXTRA, NEW, asked, fail_for_good, is_told, named, pause, portal, shows,
    state, stopped, went_back, world,
};
use super::{World, connect, disconnect, select, until, wait};
use farscreen_core::testing::{ConnectionCall, FakeStream, PipelineCall, settle};
use farscreen_core::{
    ANSWER_LIMIT, ConnectionEvent, EngineInput, LiveFormat, LiveStreamEvent, PipelineEvent, Shown,
};
use farscreen_model::{
    Command, ErrorCode, FarscreenError, PlaybackState, PlaybackStatus, PortalSource,
    ReceiverFamily, ReceiverFamily::*, SessionState, SourceSpec,
};
use std::rc::Rc;
use std::time::Duration;

/// "page" and "tv" get the same, "tv" is paused if so, and the dialog is open for a change to `wish`.
async fn asking(family: ReceiverFamily, before: PortalSource, wish: PortalSource) -> World {
    let w = world();
    w.add("tv", family);
    assert!(w.run(select(portal(before))).await.ok);
    w.connect("page", None).await;
    w.connect("tv", None).await;
    pause(&w, "tv", true).await;
    open_dialog(&w, wish).await;
    w
}

async fn open_dialog(w: &World, wish: PortalSource) {
    for pipeline in w.engine.pipelines.borrow().iter() {
        pipeline.asks.set(true);
    }
    for stream in w.live.streams.borrow().iter() {
        stream.asks.set(true);
    }
    assert!(w.run(select(portal(wish))).await.ok);
    settle().await;
}

/// What "tv" was told to load last, as the number of the stream.
fn loaded(w: &World, family: ReceiverFamily) -> Option<usize> {
    let calls = w.conn(family).calls.borrow().clone();
    let url = calls.iter().rev().find_map(|call| match call {
        ConnectionCall::Load(request) => Some(request.url.clone()),
        _ => None,
    })?;
    let id = url.split("stream-").nth(1)?.split('/').next()?;
    id.parse::<usize>().ok().map(|n| n - 1)
}

fn stream(w: &World, n: usize) -> Rc<FakeStream> {
    w.live.streams.borrow()[n].clone()
}

fn captures(w: &World, n: usize) -> String {
    match &*stream(w, n).input.borrow() {
        EngineInput::Desktop { source_id, .. } => source_id.clone(),
        other => panic!("{other:?}"),
    }
}

fn went_on(stream: &FakeStream) -> bool {
    (stream.calls.borrow()).contains(&PipelineCall::Paused(false))
}

/// The dialog of "page", and of every stream in `streams`, is over.
async fn answer(w: &World, streams: &[usize], shown: Shown) {
    let page = w.engine.pipelines.borrow()[0].clone();
    page.events.send(PipelineEvent::Shows(shown.clone()));
    for n in streams {
        let shown = LiveStreamEvent::Shows(shown.clone());
        stream(w, *n).events.send(shown);
    }
    settle().await;
}

/// The connection of "tv" is lost, and is there again after half a second.
async fn cut(w: &World, family: ReceiverFamily) {
    let before = w.driver(family).connections.borrow().len();
    w.conn(family).close(false, "gone");
    until("it is connected again", || {
        w.driver(family).connections.borrow().len() > before
    })
    .await;
    settle().await;
}

fn dialogs(w: &World, wish: PortalSource) -> usize {
    let wish = portal(wish);
    w.engine
        .chosen
        .borrow()
        .iter()
        .filter(|s| **s == wish)
        .count()
}

/// The picture at which it was paused is there again at once, and the answer counts as without the cut.
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_paused_device_has_its_old_picture_again_while_the_dialog_is_open() {
    for family in [Cast, Dlna] {
        for (before, wish, now) in [
            (CHOSEN, EXTRA, CHOSEN),
            (NEW, EXTRA, CHOSEN),
            (EXTRA, CHOSEN, EXTRA),
            (EXTRA, NEW, EXTRA),
            (NEW, NEW, CHOSEN),
        ] {
            for (accepted, cuts) in [(false, 1), (true, 1), (false, 2), (true, 2)] {
                let case = format!("{family:?} {before:?} to {wish:?} {accepted} {cuts}");
                let w = asking(family, before, wish).await;
                for _ in 0..cuts {
                    cut(&w, family).await;
                    assert_eq!(state(&w, "tv"), Some(SessionState::Paused), "{case}");
                    assert_eq!(loaded(&w, family), Some(0), "{case}");
                    assert_eq!(named(&w, "tv")[2], Some(before), "{case}");
                }
                assert_eq!(dialogs(&w, wish), 1 + usize::from(before == wish), "{case}");
                assert!(
                    !stream(&w, 0).stopped.get() && !went_on(&stream(&w, 0)),
                    "{case}"
                );

                if accepted {
                    answer(&w, &[0], shows(wish, None)).await;
                    assert_eq!(state(&w, "tv"), Some(SessionState::Active), "{case}");
                    assert_eq!(named(&w, "tv"), [Some(wish); 3], "{case}");
                    assert!(went_on(&stream(&w, 0)), "{case}");
                    assert_eq!(went_back(&w), 0);
                    continue;
                }
                answer(&w, &[0], shows(now, Some(wish))).await;
                wait(60_000).await;
                assert_eq!(state(&w, "tv"), Some(SessionState::Paused), "{case}");
                assert_eq!(state(&w, "page"), Some(SessionState::Active), "{case}");
                assert_eq!(named(&w, "tv"), [Some(now); 3], "{case}");
                assert_eq!(w.live.streams.borrow().len(), 1, "{case}");
                assert!(!went_on(&stream(&w, 0)), "{case}");
                assert_eq!(went_back(&w), 1, "{case}");
                pause(&w, "tv", false).await;
                assert_eq!(state(&w, "tv"), Some(SessionState::Active), "{case}");
                assert!(went_on(&stream(&w, 0)), "{case}");
                assert_eq!(w.live.streams.borrow().len(), 1, "{case}");
            }
        }
    }
}

/// The answer comes before the receiver does.
#[tokio::test(flavor = "local", start_paused = true)]
async fn an_answer_counts_for_a_paused_device_that_is_away() {
    for wish in [EXTRA, NEW] {
        let before = if wish == NEW { EXTRA } else { CHOSEN };
        for (accepted, pressed) in [(false, None), (true, None), (true, Some(true))] {
            let case = format!("{wish:?} {accepted} {pressed:?}");
            let w = asking(Cast, before, wish).await;
            if let Some(paused) = pressed {
                pause(&w, "tv", paused).await;
            }
            let away = w.cast.connect_answers.hold();
            w.conn(Cast).close(false, "gone");
            wait(3000).await;
            assert_eq!(state(&w, "tv"), Some(SessionState::Reconnecting), "{case}");
            assert!(!stream(&w, 0).stopped.get(), "{case}");
            let shown = match accepted {
                true => shows(wish, None),
                false => shows(before, Some(wish)),
            };
            answer(&w, &[0], shown).await;
            away.release();
            settle().await;
            wait(5000).await;
            // The user has asked once, and has been answered.
            assert_eq!(dialogs(&w, wish), 1, "{case}");
            let now = if accepted { wish } else { before };
            assert_eq!(named(&w, "tv"), [Some(now); 3], "{case}");
            if accepted && pressed.is_none() {
                assert_eq!(state(&w, "tv"), Some(SessionState::Active), "{case}");
                assert!(!w.live.last().request.paused, "{case}");
                continue;
            }
            assert_eq!(state(&w, "tv"), Some(SessionState::Paused), "{case}");
            assert_eq!(loaded(&w, Cast), Some(0), "{case}");
            assert_eq!(w.live.streams.borrow().len(), 1, "{case}");
            assert!(!went_on(&stream(&w, 0)), "{case}");
            pause(&w, "tv", false).await;
            assert_eq!(state(&w, "tv"), Some(SessionState::Active), "{case}");
        }
    }
}

/// The connection breaks once more while the old picture is loaded, which is when the answer comes.
#[tokio::test(flavor = "local", start_paused = true)]
async fn an_answer_counts_also_while_the_old_picture_is_loaded() {
    for accepted in [false, true] {
        for lost in [false, true] {
            let case = format!("{accepted} {lost}");
            let w = asking(Cast, CHOSEN, EXTRA).await;
            // The receiver has only stopped playing, so that the test can hold the next load.
            let load = w.conn(Cast).load_answers.hold();
            for state in [PlaybackState::Playing, PlaybackState::Ended] {
                let status = PlaybackStatus {
                    state,
                    ..PlaybackStatus::IDLE
                };
                (w.conn(Cast).events).send(ConnectionEvent::Playback(status));
                settle().await;
            }
            wait(1000).await;
            assert_eq!(loads(&w), 2, "{case}");
            settle().await;
            assert_eq!(state(&w, "tv"), Some(SessionState::Reconnecting), "{case}");
            let shown = match accepted {
                true => shows(EXTRA, None),
                false => shows(CHOSEN, Some(EXTRA)),
            };
            answer(&w, &[0], shown).await;
            if lost {
                w.conn(Cast).close(false, "gone again");
            } else {
                load.release();
            }
            wait(10_000).await;
            let (now, wanted) = match accepted {
                true => (EXTRA, SessionState::Active),
                false => (CHOSEN, SessionState::Paused),
            };
            assert_eq!(state(&w, "tv"), Some(wanted), "{case}");
            assert_eq!(named(&w, "tv"), [Some(now); 3], "{case}");
            assert_eq!(went_on(&stream(&w, 0)), accepted && !lost, "{case}");
            assert_eq!(dialogs(&w, EXTRA), 1, "{case}");
        }
    }
}

/// Nothing is kept there, so the new start waits for the same dialog. After a refusal it takes up what was
/// sent before, as after any lost connection.
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_live_device_goes_on_with_what_it_showed_after_a_refusal() {
    for family in [Cast, Dlna, Airplay, Browser] {
        for cuts in [1, 2] {
            let case = format!("{family:?} {cuts}");
            let w = world();
            *w.airplay.formats.borrow_mut() = vec![LiveFormat::AirplayMirror { audio: false }];
            w.add("tv", family);
            assert!(w.run(select(portal(CHOSEN))).await.ok);
            w.connect("page", None).await;
            w.connect("tv", None).await;
            let chosen = dialogs(&w, CHOSEN);
            open_dialog(&w, EXTRA).await;
            let answers = || match family {
                Cast | Dlna => w.live.create_answers.hold(),
                _ => w.engine.start_answers.hold(),
            };
            let mut held = answers();
            cut(&w, family).await;
            assert_eq!(state(&w, "tv"), Some(SessionState::Connecting), "{case}");
            if cuts == 2 {
                let first = std::mem::replace(&mut held, answers());
                cut(&w, family).await;
                assert!(first.is_cancelled(), "{case}");
            }
            assert_eq!(dialogs(&w, EXTRA), 1, "{case}");
            held.fail(ErrorCode::SourceGone, DECLINED);
            settle().await;
            answer(&w, &[], shows(CHOSEN, Some(EXTRA))).await;
            wait(60_000).await;
            assert_eq!(state(&w, "tv"), Some(SessionState::Active), "{case}");
            assert_eq!(named(&w, "tv"), [Some(CHOSEN); 3], "{case}");
            assert_eq!(went_back(&w), 1, "{case}");
            assert_eq!(dialogs(&w, EXTRA), 1, "{case}");
            // It is no wish of the user, so that nothing is asked for it.
            assert_eq!(dialogs(&w, CHOSEN), chosen, "{case}");
        }
    }
}

/// "Choose another" once more has the same name as what is sent. Whoever comes back then waits for the answer,
/// too, and does not get the source from before live again, which may be the one that shall go.
#[tokio::test(flavor = "local", start_paused = true)]
async fn choosing_anew_once_more_is_not_what_was_sent_already() {
    for family in [Cast, Dlna, Airplay, Browser] {
        for accepted in [false, true] {
            let case = format!("{family:?} {accepted}");
            let w = world();
            *w.airplay.formats.borrow_mut() = vec![LiveFormat::AirplayMirror { audio: false }];
            w.add("tv", family);
            assert!(w.run(select(portal(NEW))).await.ok);
            w.connect("page", None).await;
            w.connect("tv", None).await;
            let chosen = dialogs(&w, NEW);
            open_dialog(&w, NEW).await;
            let held = match family {
                Cast | Dlna => w.live.create_answers.hold(),
                _ => w.engine.start_answers.hold(),
            };
            cut(&w, family).await;
            assert_eq!(state(&w, "tv"), Some(SessionState::Connecting), "{case}");
            let wants = match family {
                Cast | Dlna => captures(&w, w.live.streams.borrow().len() - 1),
                _ => match w.engine.last().input.borrow().clone() {
                    EngineInput::Desktop { source_id, .. } => source_id,
                    other => panic!("{other:?}"),
                },
            };
            assert_eq!(wants, NEW.id(), "{case}");
            assert_eq!(dialogs(&w, NEW), chosen + 1, "{case}");
            if accepted {
                held.release();
                answer(&w, &[], shows(NEW, None)).await;
            } else {
                held.fail(ErrorCode::SourceGone, DECLINED);
                settle().await;
                answer(&w, &[], shows(CHOSEN, Some(NEW))).await;
            }
            wait(60_000).await;
            let now = if accepted { NEW } else { CHOSEN };
            assert_eq!(state(&w, "tv"), Some(SessionState::Active), "{case}");
            assert_eq!(named(&w, "tv"), [Some(now); 3], "{case}");
            assert_eq!(dialogs(&w, NEW), chosen + 1, "{case}");
        }
    }
}

/// What is paused goes on with something new only after the yes, and a refusal leaves the pause.
#[tokio::test(flavor = "local", start_paused = true)]
async fn choosing_anew_once_more_ends_a_pause_only_with_the_yes() {
    for accepted in [false, true] {
        let w = world();
        assert!(w.run(select(portal(NEW))).await.ok);
        w.connect("page", None).await;
        pause(&w, "page", true).await;
        open_dialog(&w, NEW).await;
        assert_eq!(state(&w, "page"), Some(SessionState::Paused));
        let (now, declined) = if accepted {
            (NEW, None)
        } else {
            (CHOSEN, Some(NEW))
        };
        answer(&w, &[], shows(now, declined)).await;
        wait(1000).await;
        let wanted = if accepted {
            SessionState::Active
        } else {
            SessionState::Paused
        };
        assert_eq!(state(&w, "page"), Some(wanted), "{accepted}");
        assert_eq!(named(&w, "page"), [Some(now); 3], "{accepted}");
    }
}

/// The answers come in any order, and the names fit what is sent in the end.
#[tokio::test(flavor = "local", start_paused = true)]
async fn everything_names_what_is_sent_whoever_hears_first() {
    // What was new is what was chosen last then, and two different pictures have no common name.
    for (tv, page, wish, name) in [
        (NEW, NEW, EXTRA, CHOSEN),
        (CHOSEN, EXTRA, NEW, NEW),
        (EXTRA, CHOSEN, NEW, NEW),
    ] {
        for tv_first in [true, false] {
            let case = format!("{tv:?} {page:?} {tv_first}");
            let w = world();
            w.add("tv", Cast);
            assert!(w.run(select(portal(tv))).await.ok);
            w.connect("page", Some(portal(page))).await;
            w.connect("tv", None).await;
            open_dialog(&w, wish).await;
            let waits = w.live.create_answers.hold();
            cut(&w, Cast).await;
            let back = |which: PortalSource| if which == NEW { CHOSEN } else { which };
            let shown = shows(back(page), Some(wish));
            if tv_first {
                waits.fail(ErrorCode::SourceGone, DECLINED);
                settle().await;
                answer(&w, &[], shown).await;
            } else {
                answer(&w, &[], shown).await;
                waits.fail(ErrorCode::SourceGone, DECLINED);
            }
            wait(5000).await;
            assert_eq!(
                named(&w, "tv"),
                [Some(name), Some(name), Some(back(tv))],
                "{case}"
            );
            assert_eq!(named(&w, "page")[2], Some(back(page)), "{case}");
            assert_eq!(state(&w, "tv"), Some(SessionState::Active), "{case}");
        }
    }
}

/// With nobody else the dialog goes with the connection and comes back with it. After a refusal a paused
/// receiver stays paused, and black: the old picture went with the dialog.
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_single_device_goes_on_after_a_refusal() {
    for family in [Cast, Dlna, Airplay, Browser] {
        for (before, now) in [(CHOSEN, CHOSEN), (NEW, CHOSEN)] {
            for paused in [false, true] {
                let case = format!("{family:?} {before:?} {paused}");
                let w = world();
                *w.airplay.formats.borrow_mut() = vec![LiveFormat::AirplayMirror { audio: false }];
                w.add("tv", family);
                assert!(w.run(select(portal(before))).await.ok);
                w.connect("tv", None).await;
                if paused {
                    pause(&w, "tv", true).await;
                }
                open_dialog(&w, EXTRA).await;
                let held = match family {
                    Cast | Dlna => w.live.create_answers.hold(),
                    _ => w.engine.start_answers.hold(),
                };
                cut(&w, family).await;
                // Nobody answers, which ends the same way.
                tokio::time::sleep(ANSWER_LIMIT + Duration::from_secs(30)).await;
                held.fail(ErrorCode::SourceGone, DECLINED);
                wait(60_000).await;
                let wanted = match paused {
                    true => SessionState::Paused,
                    false => SessionState::Active,
                };
                assert_eq!(state(&w, "tv"), Some(wanted), "{case}");
                assert_eq!(named(&w, "tv"), [Some(now); 3], "{case}");
                assert_eq!(went_back(&w), 1, "{case}");
                match family {
                    Cast | Dlna => {
                        let last = w.live.last();
                        assert_eq!(last.request.paused, paused, "{case}");
                        assert_eq!(captures(&w, 2), now.id(), "{case}");
                        assert!(!went_on(&last), "{case}");
                    }
                    _ => {
                        assert_eq!(w.engine.last().started_paused, paused, "{case}");
                        assert_eq!(asked(&w, 2), now.id(), "{case}");
                    }
                }
                if paused {
                    pause(&w, "tv", false).await;
                    assert_eq!(state(&w, "tv"), Some(SessionState::Active), "{case}");
                }
            }
        }
    }
}

/// The user has closed the dialog for all. One that was away must not open it once more.
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_device_that_comes_back_after_the_refusal_asks_nobody() {
    for family in [Cast, Browser] {
        for paused in [false, true] {
            let case = format!("{family:?} {paused}");
            let w = world();
            w.add("tv", family);
            assert!(w.run(select(portal(CHOSEN))).await.ok);
            w.connect("page", None).await;
            w.connect("tv", None).await;
            open_dialog(&w, EXTRA).await;
            if paused {
                pause(&w, "tv", true).await;
            }
            let away = w.driver(family).connect_answers.hold();
            w.conn(family).close(false, "gone");
            wait(1000).await;
            let kept = usize::from(paused && family == Cast);
            answer(&w, &[0][..kept], shows(CHOSEN, Some(EXTRA))).await;
            away.release();
            wait(5000).await;
            assert_eq!(dialogs(&w, EXTRA), 1, "{case}");
            let wanted = match paused {
                true => SessionState::Paused,
                false => SessionState::Active,
            };
            assert_eq!(state(&w, "tv"), Some(wanted), "{case}");
            assert_eq!(named(&w, "tv"), [Some(CHOSEN); 3], "{case}");
        }
    }
}

/// The same after a yes. When the others have gone, too, there is nobody any more who has heard it.
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_device_that_comes_back_after_the_yes_asks_nobody() {
    for paused in [false, true] {
        for cut_too in [false, true] {
            let case = format!("{paused} {cut_too}");
            let w = world();
            assert!(w.run(select(portal(EXTRA))).await.ok);
            w.connect("page", None).await;
            w.connect("other", None).await;
            if paused {
                pause(&w, "other", true).await;
            }
            open_dialog(&w, NEW).await;
            let lose = |n: usize| {
                let away = w.browser.connect_answers.hold();
                w.browser.connections.borrow()[n].close(false, "gone");
                away
            };
            let other = lose(1);
            wait(1000).await;
            if cut_too {
                // It asks again, and the yes is one to that.
                lose(0).release();
                wait(1000).await;
            } else {
                answer(&w, &[], shows(NEW, None)).await;
            }
            let told = dialogs(&w, NEW);
            assert!(w.run(disconnect("page")).await.ok);
            other.release();
            wait(5000).await;
            assert_eq!(dialogs(&w, NEW), told, "{case}");
            // What was new is what was chosen last then.
            assert_eq!(w.engine.last().input.borrow().clone(), {
                let source_id = CHOSEN.id().into();
                EngineInput::Desktop {
                    source_id,
                    audio: true,
                }
            });
            assert!(!w.engine.last().started_paused, "{case}");
            assert_eq!(state(&w, "other"), Some(SessionState::Active), "{case}");
        }
    }
}

/// One that has given up must not begin again because of an answer in the dialog of another.
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_refusal_wakes_no_device_that_has_given_up() {
    let w = world();
    assert!(w.run(select(portal(CHOSEN))).await.ok);
    w.connect("page", None).await;
    w.connect("other", None).await;
    open_dialog(&w, EXTRA).await;
    let other = w.engine.pipelines.borrow()[1].clone();
    let text = "This does not work here.";
    (other.events).send(stopped(ErrorCode::Internal, text));
    w.engine.start_answers.fail(ErrorCode::Unsupported, text);
    until("it gives up", || {
        state(&w, "other") == Some(SessionState::Error)
    })
    .await;
    let started = w.engine.pipelines.borrow().len();
    answer(&w, &[], shows(CHOSEN, Some(EXTRA))).await;
    wait(60_000).await;
    assert_eq!(state(&w, "other"), Some(SessionState::Error));
    assert_eq!(w.engine.pipelines.borrow().len(), started);
}

/// Stopped with the button of the desktop, before or after the receiver is back. Nothing shares it again.
#[tokio::test(flavor = "local", start_paused = true)]
async fn what_the_desktop_stops_meanwhile_ends_and_is_told() {
    let text = "The desktop stopped sharing.";
    let gone = || FarscreenError::new(ErrorCode::SourceGone, text);
    for paused in [false, true] {
        for back in [false, true] {
            let case = format!("{paused} {back}");
            let w = world();
            w.add("tv", Cast);
            assert!(w.run(select(portal(CHOSEN))).await.ok);
            w.connect("page", None).await;
            w.connect("tv", None).await;
            if paused {
                pause(&w, "tv", true).await;
            }
            open_dialog(&w, EXTRA).await;
            let waits = w.live.create_answers.hold();
            let away = w.cast.connect_answers.hold();
            w.conn(Cast).close(false, "gone");
            wait(1000).await;
            if back {
                away.release();
                settle().await;
                wait(1000).await;
            }
            let ended = LiveStreamEvent::Ended(Some(Rc::new(gone())));
            stream(&w, 0).events.send(ended);
            (w.engine.last().events).send(stopped(ErrorCode::SourceGone, text));
            until("both ended", || w.sessions.list().is_empty()).await;
            assert!(is_told(&w, text), "{case}");
            assert_eq!(went_back(&w), 0, "{case}");
            let started = w.live.streams.borrow().len();
            wait(120_000).await;
            assert_eq!(w.live.streams.borrow().len(), started, "{case}");
            assert_eq!(w.engine.pipelines.borrow().len(), 1, "{case}");
            assert_eq!(dialogs(&w, EXTRA), 1, "{case}");
            drop(waits);
        }
    }
}

/// What was shared before is over too, or the desktop would have to ask for it.
#[tokio::test(flavor = "local", start_paused = true)]
async fn one_that_cannot_go_back_ends_and_is_told() {
    let w = world();
    w.add("tv", Cast);
    w.connect("tv", Some(portal(CHOSEN))).await;
    open_dialog(&w, EXTRA).await;
    let text = "The desktop has to ask again.";
    w.live.create_answers.fail(ErrorCode::SourceGone, DECLINED);
    w.live.create_answers.fail(ErrorCode::SourceGone, text);
    w.conn(Cast).close(false, "gone");
    until("it ended", || w.sessions.list().is_empty()).await;
    assert!(is_told(&w, text));
    assert_eq!(went_back(&w), 0, "nothing is sent any more");
    wait(120_000).await;
    assert_eq!(w.live.streams.borrow().len(), 3);
}

/// The user stops it while it is away or waits.
#[tokio::test(flavor = "local", start_paused = true)]
async fn stopping_one_that_was_cut_leaves_the_other_alone() {
    for all in [false, true] {
        for away in [false, true] {
            let case = format!("{all} {away}");
            let w = asking(Cast, CHOSEN, EXTRA).await;
            let held = w.cast.connect_answers.hold();
            w.conn(Cast).close(false, "gone");
            wait(1000).await;
            let held = match away {
                true => Some(held),
                false => {
                    held.release();
                    None
                }
            };
            settle().await;
            let command = match all {
                true => Command::SessionsStopAll,
                false => disconnect("tv"),
            };
            assert!(w.run(command).await.ok);
            settle().await;
            assert!(
                stream(&w, 0).stopped.get(),
                "{case}: the dialog is still open"
            );
            assert_eq!(state(&w, "tv"), None, "{case}");
            assert_eq!(state(&w, "page").is_none(), all, "{case}");
            wait(60_000).await;
            assert_eq!(w.live.streams.borrow().len(), 1, "{case}");
            drop(held);
        }
    }
}

/// The other one leaves while the paused one is away. The dialog is for the paused one now.
#[tokio::test(flavor = "local", start_paused = true)]
async fn the_dialog_stays_for_the_one_that_comes_back() {
    let w = asking(Cast, CHOSEN, EXTRA).await;
    let away = w.cast.connect_answers.hold();
    w.conn(Cast).close(false, "gone");
    wait(1000).await;
    assert!(w.run(disconnect("page")).await.ok);
    away.release();
    wait(5000).await;
    assert_eq!(state(&w, "tv"), Some(SessionState::Paused));
    assert_eq!(dialogs(&w, EXTRA), 1);
    assert_eq!(w.live.streams.borrow().len(), 1);
    let shown = LiveStreamEvent::Shows(shows(CHOSEN, Some(EXTRA)));
    stream(&w, 0).events.send(shown);
    settle().await;
    assert_eq!(state(&w, "tv"), Some(SessionState::Paused));
    assert_eq!(named(&w, "tv"), [Some(CHOSEN); 3]);
    assert_eq!(went_back(&w), 1);
}

/// A receiver that never comes back keeps no dialog open.
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_dialog_does_not_wait_for_ever_for_one_that_is_away() {
    let w = asking(Cast, CHOSEN, EXTRA).await;
    for _ in 0..10 {
        w.cast
            .connect_answers
            .fail(ErrorCode::Unreachable, "It is off.");
    }
    w.conn(Cast).close(false, "gone");
    until("it gives up", || {
        state(&w, "tv") == Some(SessionState::Error)
    })
    .await;
    settle().await;
    assert!(stream(&w, 0).stopped.get());
    assert_eq!(w.errors(), 1);
    // Its late answer says nothing any more.
    answer(&w, &[0], shows(CHOSEN, Some(EXTRA))).await;
    assert_eq!(state(&w, "tv"), Some(SessionState::Error));
}

/// Resumed or changed once more while it is away: the last word is that of the user.
#[tokio::test(flavor = "local", start_paused = true)]
async fn what_the_user_does_while_it_is_away_counts() {
    for resumed in [true, false] {
        let w = asking(Cast, CHOSEN, EXTRA).await;
        let away = w.cast.connect_answers.hold();
        w.conn(Cast).close(false, "gone");
        wait(1000).await;
        if resumed {
            pause(&w, "tv", false).await;
        } else {
            // Back to what is sent, which ends no pause.
            w.start(select(portal(CHOSEN)));
        }
        settle().await;
        let waits = w.live.create_answers.hold();
        away.release();
        settle().await;
        answer(&w, &[0], shows(CHOSEN, resumed.then_some(EXTRA))).await;
        if resumed {
            waits.fail(ErrorCode::SourceGone, DECLINED);
        } else {
            waits.release();
        }
        wait(5000).await;
        let wanted = match resumed {
            true => SessionState::Active,
            false => SessionState::Paused,
        };
        assert_eq!(state(&w, "tv"), Some(wanted), "{resumed}");
        assert_eq!(named(&w, "tv"), [Some(CHOSEN); 3], "{resumed}");
        assert_eq!(w.live.last().request.paused, !resumed);
    }
}

/// The dialog opens while the receiver is away. That is a change of what it shows all the same.
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_change_that_is_declined_while_a_device_is_away_ends_nothing() {
    for paused in [false, true] {
        for other in [false, true] {
            for accepted in [false, true] {
                let case = format!("{paused} {other} {accepted}");
                let w = world();
                w.add("tv", Cast);
                assert!(w.run(select(portal(CHOSEN))).await.ok);
                w.connect("tv", None).await;
                if other {
                    w.connect("page", None).await;
                }
                if paused {
                    pause(&w, "tv", true).await;
                }
                let away = w.cast.connect_answers.hold();
                w.conn(Cast).close(false, "gone");
                wait(1000).await;
                for pipeline in w.engine.pipelines.borrow().iter() {
                    pipeline.asks.set(true);
                }
                w.start(select(portal(EXTRA)));
                settle().await;
                let waits = w.live.create_answers.hold();
                away.release();
                settle().await;
                match accepted {
                    true => waits.release(),
                    false => waits.fail(ErrorCode::SourceGone, DECLINED),
                }
                if other {
                    let shown = match accepted {
                        true => shows(EXTRA, None),
                        false => shows(CHOSEN, Some(EXTRA)),
                    };
                    answer(&w, &[], shown).await;
                }
                wait(5000).await;
                let wanted = match paused && !accepted {
                    true => SessionState::Paused,
                    false => SessionState::Active,
                };
                let now = if accepted { EXTRA } else { CHOSEN };
                assert_eq!(state(&w, "tv"), Some(wanted), "{case}");
                assert_eq!(named(&w, "tv"), [Some(now); 3], "{case}");
                assert_eq!(went_back(&w), usize::from(!accepted), "{case}");
                // The old picture, and not one from another pipeline.
                let old = loaded(&w, Cast) == Some(0);
                assert_eq!(old, paused && !accepted, "{case}");
                assert_eq!(stream(&w, 0).stopped.get(), !old, "{case}");
                assert!(!went_on(&stream(&w, 0)), "{case}");
            }
        }
    }
}

/// Devices that fetch one stream have no still picture of their own.
#[tokio::test(flavor = "local", start_paused = true)]
async fn one_of_several_that_fetch_a_stream_comes_back_too() {
    for paused in [false, true] {
        let w = world();
        w.add("tv", Cast);
        w.add("tv2", Cast);
        assert!(w.run(select(portal(CHOSEN))).await.ok);
        w.connect("tv2", None).await;
        w.connect("tv", None).await;
        if paused {
            pause(&w, "tv", true).await;
        }
        open_dialog(&w, EXTRA).await;
        let waits = w.live.create_answers.hold();
        cut(&w, Cast).await;
        assert!(!stream(&w, 0).stopped.get());
        waits.fail(ErrorCode::SourceGone, DECLINED);
        settle().await;
        let shown = LiveStreamEvent::Shows(shows(CHOSEN, Some(EXTRA)));
        stream(&w, 0).events.send(shown);
        wait(5000).await;
        let wanted = match paused {
            true => SessionState::Paused,
            false => SessionState::Active,
        };
        assert_eq!(state(&w, "tv"), Some(wanted), "{paused}");
        assert_eq!(state(&w, "tv2"), Some(SessionState::Active));
        assert_eq!(named(&w, "tv"), [Some(CHOSEN); 3]);
        assert_eq!(w.live.last().request.paused, paused);
        assert!(!went_on(&w.live.last()));
        assert_eq!(dialogs(&w, EXTRA), 1);
    }
}

/// A speaker has no dialog, so it is no reason to leave one closed.
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_speaker_does_not_stand_for_an_open_dialog() {
    let w = world();
    w.add("speaker", Airplay);
    w.add("tv", Cast);
    assert!(w.run(select(portal(CHOSEN))).await.ok);
    w.connect("speaker", None).await;
    w.connect("tv", None).await;
    open_dialog(&w, EXTRA).await;
    assert_eq!(dialogs(&w, EXTRA), 1);
    cut(&w, Cast).await;
    assert_eq!(dialogs(&w, EXTRA), 2);
}

/// One device alone is offered something else, and declines. The stream of the others stays the same.
#[tokio::test(flavor = "local", start_paused = true)]
async fn declining_for_one_of_several_devices_ends_nothing() {
    for paused in [false, true] {
        let w = world();
        w.add("tv", Cast);
        w.add("tv2", Cast);
        assert!(w.run(select(portal(CHOSEN))).await.ok);
        w.connect("tv", None).await;
        w.connect("tv2", None).await;
        if paused {
            pause(&w, "tv", true).await;
        }
        w.live.create_answers.fail(ErrorCode::SourceGone, DECLINED);
        let done = w.run(connect("tv", Some(portal(EXTRA)))).await;
        wait(5000).await;
        assert!(done.ok, "{done:?}");
        let wanted = match paused {
            true => SessionState::Paused,
            false => SessionState::Active,
        };
        assert_eq!(state(&w, "tv"), Some(wanted));
        assert_eq!(loads(&w), 1, "it goes on with the same stream");
        assert_eq!(w.session("tv").unwrap().source, portal(CHOSEN));
        assert_eq!(went_back(&w), 1);
    }
}

/// How often the first Chromecast was told to load something.
fn loads(w: &World) -> usize {
    let calls = w.driver(Cast).connections.borrow()[0]
        .calls
        .borrow()
        .clone();
    let load = |c: &&ConnectionCall| matches!(c, ConnectionCall::Load(_));
    calls.iter().filter(load).count()
}

/// A share that failed for good is not what the receiver shows, also after another one was offered.
#[tokio::test(flavor = "local", start_paused = true)]
async fn after_an_error_there_is_nothing_to_go_back_to() {
    let w = world();
    w.connect("page", Some(portal(CHOSEN))).await;
    fail_for_good(&w).await;
    w.engine.start_answers.fail(ErrorCode::SourceGone, DECLINED);
    assert!(!w.run(connect("page", Some(portal(EXTRA)))).await.ok);
    until("it ended", || w.sessions.list().is_empty()).await;
    assert_eq!(went_back(&w), 0);
}

/// Sound that was away, too, needs nobody's answer.
#[tokio::test(flavor = "local", start_paused = true)]
async fn sound_that_was_away_goes_on_after_a_refusal() {
    let w = world();
    w.add("tv", Cast);
    w.connect("tv", Some(SourceSpec::Audio)).await;
    let waits = w.live.create_answers.hold();
    w.start(select(portal(EXTRA)));
    settle().await;
    assert!(!waits.is_cancelled());
    let again = w.live.create_answers.hold();
    cut(&w, Cast).await;
    again.fail(ErrorCode::SourceGone, DECLINED);
    wait(5000).await;
    assert_eq!(state(&w, "tv"), Some(SessionState::Active));
    assert_eq!(w.session("tv").unwrap().source, SourceSpec::Audio);
    drop(waits);
}

/// All are away, and the dialog has gone with the last one. Whoever is back first needs it again.
#[tokio::test(flavor = "local", start_paused = true)]
async fn the_first_of_several_that_were_away_asks_again() {
    let w = world();
    assert!(w.run(select(portal(CHOSEN))).await.ok);
    w.connect("page", None).await;
    w.connect("other", None).await;
    open_dialog(&w, EXTRA).await;
    let told = dialogs(&w, EXTRA);
    let by_itself = || w.engine.tried_again.borrow().len();
    assert_eq!(by_itself(), 0, "these were clicks");
    let lose = |n: usize| {
        let away = w.browser.connect_answers.hold();
        w.browser.connections.borrow()[n].close(false, "gone");
        away
    };
    let other = lose(1);
    wait(1000).await;
    assert_eq!(dialogs(&w, EXTRA), told);
    let page = lose(0);
    wait(1000).await;
    other.release();
    wait(1000).await;
    let again = dialogs(&w, EXTRA);
    assert!(again > told);
    assert_eq!(by_itself(), 1, "and this was none");
    page.release();
    wait(1000).await;
    assert_eq!(dialogs(&w, EXTRA), again);
}

/// Something else and back again while it is away changes nothing, so nobody is asked when it is there.
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_change_that_is_taken_back_while_a_device_is_away_asks_nobody() {
    for paused in [false, true] {
        let w = world();
        assert!(w.run(select(portal(EXTRA))).await.ok);
        w.connect("page", None).await;
        if paused {
            pause(&w, "page", true).await;
        }
        let away = w.browser.connect_answers.hold();
        w.conn(Browser).close(false, "gone");
        wait(1000).await;
        for wish in [CHOSEN, EXTRA] {
            w.start(select(portal(wish)));
            settle().await;
        }
        let told = dialogs(&w, EXTRA);
        // The next try is the first one after that.
        away.fail(ErrorCode::Unreachable, "It is off.");
        wait(20_000).await;
        assert_eq!(dialogs(&w, EXTRA), told, "{paused}");
        assert_eq!(w.engine.last().started_paused, paused);
        let wanted = match paused {
            true => SessionState::Paused,
            false => SessionState::Active,
        };
        assert_eq!(state(&w, "page"), Some(wanted));
        assert_eq!(named(&w, "page"), [Some(EXTRA); 3], "{paused}");
    }
}

/// Sound needs no dialog, so a speaker that is back first is no answer for a picture.
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_speaker_that_comes_back_is_no_answer_of_the_desktop() {
    for (before, wish) in [(EXTRA, NEW), (CHOSEN, NEW), (CHOSEN, EXTRA)] {
        for paused in [false, true] {
            let w = world();
            w.add("speaker", Airplay);
            assert!(w.run(select(portal(before))).await.ok);
            w.connect("page", None).await;
            w.connect("speaker", None).await;
            if paused {
                pause(&w, "page", true).await;
            }
            let page = w.browser.connect_answers.hold();
            let speaker = w.airplay.connect_answers.hold();
            w.conn(Browser).close(false, "gone");
            w.conn(Airplay).close(false, "gone");
            wait(1000).await;
            w.start(select(portal(wish)));
            settle().await;
            speaker.release();
            wait(1000).await;
            let n = w.engine.pipelines.borrow().len();
            page.release();
            wait(3000).await;
            assert_eq!(asked(&w, n), wish.id(), "{before:?} {paused}");
        }
    }
}

/// The picture that was kept is that of the window from before, which has another name by then.
#[tokio::test(flavor = "local", start_paused = true)]
async fn after_a_yes_elsewhere_the_old_window_does_not_go_on() {
    let w = world();
    w.add("tv", Cast);
    assert!(w.run(select(portal(CHOSEN))).await.ok);
    w.connect("page", None).await;
    w.connect("tv", None).await;
    pause(&w, "tv", true).await;
    let away = w.cast.connect_answers.hold();
    w.conn(Cast).close(false, "gone");
    wait(1000).await;
    open_dialog(&w, NEW).await;
    // From a page that has not heard yet that it is away.
    w.start(Command::SessionPause {
        receiver_id: "tv".into(),
    });
    settle().await;
    let page = w.engine.pipelines.borrow()[0].clone();
    page.events.send(PipelineEvent::Shows(shows(NEW, None)));
    settle().await;
    away.release();
    wait(3000).await;
    assert_eq!(state(&w, "tv"), Some(SessionState::Paused));
    pause(&w, "tv", false).await;
    wait(1000).await;
    assert_eq!(state(&w, "tv"), Some(SessionState::Active));
    assert!(stream(&w, 0).stopped.get());
    assert_eq!(loaded(&w, Cast), Some(1));
    assert_eq!(captures(&w, 1), CHOSEN.id());
}
