//! Ported from `test/sessions/media.test.ts`.

use super::{World, connect, disconnect, select, until, wait};
use crate::SessionTimeouts;
use farscreen_core::testing::{
    ConnectionCall, FakeConnection, FakePipeline, PipelineCall, load_request, media_item, screen,
    settle,
};
use farscreen_core::{
    ConnectionEvent, ConnectionFeatures, EngineInput, FileInput, Lease, LiveStreamEvent,
    LoadSubtitle, MediaLibrary, PipelineEvent, PlayerAction, PlayerStatus, PreparedMedia,
};
use farscreen_model::{
    Command, ErrorCode, MediaItem, MediaKind, PlaybackState, PlaybackStatus, ReceiverFamily::*,
    RepeatMode, SessionState, SourceSpec, SubtitleOrigin, SubtitleTrack, TransportKind,
};
use std::path::PathBuf;

fn queue(ids: &[&str]) -> World {
    let w = World::with(
        ids.iter().map(|id| media_item(id)).collect(),
        SessionTimeouts::default(),
    );
    w.add("tv", Cast);
    w
}

fn titles(conn: &FakeConnection) -> Vec<String> {
    let calls = conn.calls.borrow();
    (calls.iter())
        .filter_map(|c| match c {
            ConnectionCall::Load(r) => Some(r.title.clone()),
            _ => None,
        })
        .collect()
}

fn last(conn: &FakeConnection) -> Option<ConnectionCall> {
    conn.calls.borrow().last().cloned()
}

fn status(conn: &FakeConnection, state: PlaybackState, position_sec: f64) {
    conn.events.send(ConnectionEvent::Playback(PlaybackStatus {
        state,
        position_sec,
        ..PlaybackStatus::IDLE
    }));
}

fn player(state: PlaybackState, position_sec: f64) -> PlayerStatus {
    PlayerStatus {
        state,
        position_sec,
        duration_sec: Some(100.0),
        error: None,
    }
}

fn actions(calls: &[PipelineCall]) -> Vec<PlayerAction> {
    (calls.iter())
        .filter_map(|c| match c {
            PipelineCall::Player(a) => Some(*a),
            _ => None,
        })
        .collect()
}

fn updates(p: &FakePipeline) -> usize {
    p.calls
        .borrow()
        .iter()
        .filter(|c| matches!(c, PipelineCall::Update(_)))
        .count()
}

fn recapture(item: &MediaItem, start_sec: f64, has_video: bool) -> PreparedMedia {
    PreparedMedia::Recapture {
        input: FileInput {
            path: PathBuf::from(&item.path),
            ffmpeg: None,
            has_video,
            start_sec,
        },
    }
}

fn media() -> Option<SourceSpec> {
    Some(SourceSpec::Media)
}

fn play(item_id: Option<&str>) -> Command {
    Command::MediaPlay {
        item_id: item_id.map(str::to_owned),
    }
}

fn seek(position_sec: f64) -> Command {
    Command::MediaSeek { position_sec }
}

fn in_use(w: &World, n: usize) -> bool {
    w.media.prepared.borrow()[n].in_use
}

fn start_of(w: &World, n: usize) -> f64 {
    w.media.prepared.borrow()[n].start_sec
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn play_pause_resume_seek_stop() {
    let w = queue(&["a", "b"]);
    w.connect("tv", media()).await;
    let conn = w.conn(Cast);
    assert_eq!(titles(&conn), ["a"]);
    assert_eq!(w.media.queue().current_id.as_deref(), Some("a"));
    assert_eq!(w.sessions.playback().state, PlaybackState::Loading);
    status(&conn, PlaybackState::Playing, 3.0);
    settle().await;
    let playback = w.sessions.playback();
    assert_eq!(
        (playback.state, playback.duration_sec),
        (PlaybackState::Playing, Some(100.0))
    );
    assert_eq!(
        w.session("tv").unwrap().transport,
        Some(TransportKind::MediaUrl)
    );
    assert!(w.run(Command::MediaPause).await.ok);
    assert_eq!(last(&conn), Some(ConnectionCall::Pause));
    assert_eq!(w.sessions.playback().state, PlaybackState::Paused);
    assert_eq!(w.session("tv").unwrap().state, SessionState::Paused);
    // Plain "play" continues instead of starting over.
    assert!(w.run(play(None)).await.ok);
    assert_eq!(last(&conn), Some(ConnectionCall::Play));
    assert_eq!(w.sessions.playback().state, PlaybackState::Playing);
    assert_eq!(titles(&conn).len(), 1);
    assert!(w.run(seek(500.0)).await.ok);
    assert_eq!(last(&conn), Some(ConnectionCall::Seek(99.5)));
    assert!(w.run(Command::MediaStop).await.ok);
    assert_eq!(last(&conn), Some(ConnectionCall::Stop));
    assert_eq!(w.sessions.playback().state, PlaybackState::Idle);
    assert_eq!(w.media.queue().current_id, None);
    assert!(!in_use(&w, 0));
    assert_eq!(w.session("tv").unwrap().state, SessionState::Active);
    assert!(!conn.gone.get());
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn moves_on_once_only_when_every_receiver_is_finished() {
    let w = queue(&["a", "b"]);
    w.add("tv2", Dlna);
    w.connect("tv", media()).await;
    w.connect("tv2", media()).await;
    let (one, two) = (w.conn(Cast), w.conn(Dlna));
    status(&one, PlaybackState::Playing, 1.0);
    status(&two, PlaybackState::Playing, 1.0);
    status(&one, PlaybackState::Ended, 0.0);
    status(&one, PlaybackState::Ended, 0.0);
    wait(10).await;
    assert_eq!(w.media.queue().current_id.as_deref(), Some("a"));
    assert_eq!(w.sessions.playback().state, PlaybackState::Playing);
    status(&two, PlaybackState::Ended, 0.0);
    status(&two, PlaybackState::Ended, 0.0);
    until("both load b", || {
        titles(&one).len() == 2 && titles(&two).len() == 2
    })
    .await;
    assert_eq!(w.media.queue().current_id.as_deref(), Some("b"));
    // Late reports about the first file must not end the second one.
    status(&one, PlaybackState::Ended, 0.0);
    status(&two, PlaybackState::Idle, 0.0);
    wait(10).await;
    assert_eq!(w.sessions.playback().state, PlaybackState::Loading);
    for conn in [&one, &two] {
        status(conn, PlaybackState::Playing, 0.0);
        status(conn, PlaybackState::Ended, 0.0);
    }
    wait(10).await;
    assert_eq!(w.sessions.playback().state, PlaybackState::Ended);
    assert_eq!(titles(&one).len(), 2);
    assert_eq!(w.media.queue().current_id.as_deref(), Some("b"));
    // Play after the end starts the item again.
    assert!(w.run(play(None)).await.ok);
    assert_eq!(titles(&one).len(), 3);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_receiver_that_leaves_does_not_block_the_others_repeat_one() {
    let w = queue(&["a"]);
    w.media.set_repeat(RepeatMode::One);
    w.add("tv2", Dlna);
    w.connect("tv", media()).await;
    w.connect("tv2", media()).await;
    status(&w.conn(Cast), PlaybackState::Playing, 0.0);
    status(&w.conn(Dlna), PlaybackState::Playing, 0.0);
    status(&w.conn(Cast), PlaybackState::Ended, 0.0);
    assert!(w.run(disconnect("tv2")).await.ok);
    until("a second load", || titles(&w.conn(Cast)).len() == 2).await;
    let last = w.media.prepared.borrow().last().unwrap().start_sec;
    assert_eq!(last, 0.0);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_second_receiver_joins_at_the_current_position_a_replacement_continues_there() {
    let w = queue(&["a"]);
    w.add("tv2", Dlna);
    w.connect("tv", media()).await;
    status(&w.conn(Cast), PlaybackState::Playing, 40.0);
    settle().await;
    w.connect("tv2", media()).await;
    assert!((start_of(&w, 1) - 40.0).abs() < 1.0);
    w.sessions.stop_all(None).await;
    w.connect("tv", media()).await;
    assert!((start_of(&w, 2) - 40.0).abs() < 1.0);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn converted_files_positions_are_shifted_seeking_prepares_the_file_again() {
    let w = queue(&["a"]);
    *w.media.how.borrow_mut() = Box::new(|item, _, start| {
        Some(PreparedMedia::Url {
            request: farscreen_core::LoadRequest {
                start_sec: Some(0.0),
                seekable: false,
                ..load_request(item, start)
            },
            converted: true,
            lease: Lease::none(),
        })
    });
    w.connect("tv", media()).await;
    let conn = w.conn(Cast);
    status(&conn, PlaybackState::Playing, 5.0);
    settle().await;
    assert!(w.run(seek(50.0)).await.ok);
    let starts: Vec<f64> = w
        .media
        .prepared
        .borrow()
        .iter()
        .map(|p| p.start_sec)
        .collect();
    assert_eq!(starts, [0.0, 50.0]);
    status(&conn, PlaybackState::Playing, 2.0);
    settle().await;
    let playback = w.sessions.playback();
    assert!(
        (playback.position_sec - 52.0).abs() < 0.5,
        "{}",
        playback.position_sec
    );
    assert_eq!(playback.duration_sec, Some(100.0));
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_speaker_that_needs_re_capture_player_control_end_of_file_reuses_the_connection() {
    let w = queue(&["a", "b"]);
    w.add("speaker", Airplay);
    *w.media.how.borrow_mut() = Box::new(|item, _, start| Some(recapture(item, start, true)));
    w.connect("speaker", media()).await;
    let p = w.engine.last();
    let sink = w.conn(Airplay).sinks.borrow()[0].clone();
    let EngineInput::File(input) = p.input.borrow().clone() else {
        panic!("not a file")
    };
    assert_eq!(input.path, PathBuf::from("C:/a.mp4"));
    // The engine's player waits until the speaker is attached, then starts at the position.
    assert_eq!(
        actions(&p.calls.borrow()),
        [PlayerAction::Seek(0.0), PlayerAction::Play]
    );
    p.events
        .send(PipelineEvent::Player(player(PlaybackState::Playing, 1.0)));
    settle().await;
    assert_eq!(w.sessions.playback().state, PlaybackState::Playing);
    assert!(w.run(seek(30.0)).await.ok);
    // The player never plays by itself after a seek, not even from its end: we tell it to.
    let all = actions(&p.calls.borrow());
    assert_eq!(
        all[all.len() - 2..],
        [PlayerAction::Seek(30.0), PlayerAction::Play]
    );
    assert!(w.run(Command::MediaPause).await.ok);
    assert_eq!(
        actions(&p.calls.borrow()).last(),
        Some(&PlayerAction::Pause)
    );
    assert!(w.run(seek(40.0)).await.ok);
    let paused = actions(&p.calls.borrow()).last().copied();
    assert_eq!(
        paused,
        Some(PlayerAction::Seek(40.0)),
        "paused: a seek does not start it"
    );
    assert!(w.run(Command::MediaResume).await.ok);
    p.events
        .send(PipelineEvent::Player(player(PlaybackState::Playing, 99.0)));
    p.events
        .send(PipelineEvent::Player(player(PlaybackState::Ended, 100.0)));
    until("the next file", || updates(&p) == 1).await;
    settle().await;
    assert_eq!(w.media.queue().current_id.as_deref(), Some("b"));
    assert_eq!(w.engine.pipelines.borrow().len(), 1);
    assert!(!sink.closed.get());
    // From the file back to the sound of the computer.
    assert!(w.run(select(SourceSpec::Audio)).await.ok);
    let calls = p.calls.borrow().clone();
    let Some(PipelineCall::Update(update)) = calls
        .iter()
        .rev()
        .find(|c| matches!(c, PipelineCall::Update(_)))
    else {
        panic!("no update")
    };
    assert_eq!(update.input, Some(EngineInput::Audio));
    assert_eq!(w.sessions.playback().state, PlaybackState::Idle);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn re_captured_video_over_http_controls_the_player_of_its_stream() {
    let w = queue(&["a"]);
    *w.media.how.borrow_mut() = Box::new(|item, _, start| Some(recapture(item, start, true)));
    let preparing = w.media.prepare_answers.hold();
    let pending = w.start(connect("tv", media()));
    until("a connection", || !w.cast.connections.borrow().is_empty()).await;
    let conn = w.conn(Cast);
    let loading = conn.load_answers.hold();
    preparing.release();
    until("a load", || !conn.calls.borrow().is_empty()).await;
    let stream = w.live.last();
    // The player waits paused on its first picture; that is no news while the receiver loads.
    stream
        .events
        .send(LiveStreamEvent::Player(player(PlaybackState::Paused, 4.0)));
    settle().await;
    assert!(actions(&stream.calls.borrow()).is_empty());
    assert_eq!(w.sessions.playback().state, PlaybackState::Loading);
    loading.release();
    assert!(pending.await.unwrap().ok);
    // Then it plays from the start.
    assert_eq!(
        actions(&stream.calls.borrow()),
        [PlayerAction::Seek(0.0), PlayerAction::Play]
    );
    stream
        .events
        .send(LiveStreamEvent::Player(player(PlaybackState::Playing, 2.0)));
    settle().await;
    assert!(w.run(Command::MediaPause).await.ok);
    assert_eq!(
        actions(&stream.calls.borrow()).last(),
        Some(&PlayerAction::Pause)
    );
    assert_eq!(conn.calls.borrow().len(), 1);
    stream
        .events
        .send(LiveStreamEvent::Player(player(PlaybackState::Ended, 100.0)));
    settle().await;
    assert_eq!(w.sessions.playback().state, PlaybackState::Ended);
}

/// Changed from the TypeScript: the engine seeks in the files it plays, so a seek is not a new
/// conversion.
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_file_played_by_the_engine_seeks_there_and_is_not_prepared_again() {
    let w = queue(&["a"]);
    w.add("speaker", Airplay);
    *w.media.how.borrow_mut() = Box::new(|item, _, start| Some(recapture(item, start, false)));
    w.connect("speaker", media()).await;
    let p = w.engine.last();
    assert_eq!(
        actions(&p.calls.borrow()),
        [PlayerAction::Seek(0.0), PlayerAction::Play]
    );
    p.events
        .send(PipelineEvent::Player(player(PlaybackState::Playing, 1.0)));
    settle().await;
    assert!(w.run(seek(50.0)).await.ok);
    let all = actions(&p.calls.borrow());
    assert_eq!(
        all[all.len() - 2..],
        [PlayerAction::Seek(50.0), PlayerAction::Play]
    );
    assert_eq!(w.media.prepared.borrow().len(), 1);
    p.events
        .send(PipelineEvent::Player(player(PlaybackState::Playing, 52.0)));
    settle().await;
    let playback = w.sessions.playback();
    assert!((playback.position_sec - 52.0).abs() < 0.5);
    assert_eq!(playback.duration_sec, Some(100.0));
}

fn bad_is_unsupported(w: &World) {
    *w.media.how.borrow_mut() = Box::new(|item, _, _| {
        (item.id == "bad").then(|| PreparedMedia::Unsupported {
            reason: "The TV cannot play this format.".into(),
        })
    });
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn files_that_do_not_work_reported_when_chosen_skipped_while_the_queue_runs() {
    let w = queue(&["a", "bad", "c"]);
    bad_is_unsupported(&w);
    w.connect("tv", media()).await;
    let conn = w.conn(Cast);
    status(&conn, PlaybackState::Playing, 0.0);
    status(&conn, PlaybackState::Ended, 0.0);
    until("a second load", || titles(&conn).len() == 2).await;
    assert_eq!(titles(&conn), ["a", "c"]);
    assert!(
        w.notices()
            .iter()
            .any(|n| n.text.contains("cannot play this format"))
    );
    until("active", || {
        w.session("tv").unwrap().state == SessionState::Active
    })
    .await;
    let result = w.run(play(Some("bad"))).await;
    assert_eq!(
        (result.ok, result.error_code),
        (false, Some(ErrorCode::Unsupported))
    );
    wait(10).await;
    assert_eq!(w.media.queue().current_id.as_deref(), Some("bad"));
    assert_eq!(w.session("tv").unwrap().state, SessionState::Error);
    assert_eq!(w.sessions.playback().state, PlaybackState::Error);
    assert!(!conn.gone.get());
    conn.load_answers.fail(ErrorCode::Rejected, "Load failed.");
    let result = w.run(play(Some("a"))).await;
    assert_eq!(result.error_code, Some(ErrorCode::Rejected));
    let _ = w.run(Command::MediaNext).await;
    assert!(w.run(play(Some("c"))).await.ok);
    assert_eq!(w.session("tv").unwrap().state, SessionState::Active);
}

/// The fake queue does not wrap around with "repeat all"; "repeat one" goes round for ever too.
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_queue_in_which_nothing_works_stops_instead_of_going_round_for_ever() {
    let w = queue(&["a", "b"]);
    w.media.set_repeat(RepeatMode::One);
    w.connect("tv", media()).await;
    let conn = w.conn(Cast);
    for _ in 0..10 {
        conn.load_answers.fail(ErrorCode::Rejected, "no");
    }
    status(&conn, PlaybackState::Playing, 0.0);
    status(&conn, PlaybackState::Ended, 0.0);
    wait(60).await;
    // The first load worked; then one failure per item of the queue, and it gives up.
    assert_eq!(titles(&conn), ["a", "a", "a"]);
    assert_eq!(w.sessions.playback().state, PlaybackState::Error);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn connection_lost_during_playback_continues_where_it_was() {
    let w = queue(&["a"]);
    w.connect("tv", media()).await;
    status(&w.conn(Cast), PlaybackState::Playing, 60.0);
    settle().await;
    w.conn(Cast).close(false, "");
    until("a new connection loads", || {
        w.cast.connections.borrow().len() == 2 && titles(&w.conn(Cast)).len() == 1
    })
    .await;
    assert!((start_of(&w, 1) - 60.0).abs() < 1.0);
    assert_eq!(w.media.queue().current_id.as_deref(), Some("a"));
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn next_previous_removing_the_current_file_stopping_at_the_receiver() {
    let w = queue(&["a", "b", "c"]);
    w.connect("tv", media()).await;
    let conn = w.conn(Cast);
    assert!(w.run(Command::MediaNext).await.ok);
    status(&conn, PlaybackState::Playing, 20.0);
    settle().await;
    assert!(w.run(Command::MediaPrevious).await.ok);
    assert_eq!(last(&conn), Some(ConnectionCall::Seek(0.0)));
    assert!(w.run(Command::MediaPrevious).await.ok);
    assert_eq!(titles(&conn), ["a", "b", "a"]);
    assert!(!w.run(Command::MediaPrevious).await.ok);
    w.media.remove("a");
    until("a stop", || last(&conn) == Some(ConnectionCall::Stop)).await;
    assert_eq!(w.sessions.playback().state, PlaybackState::Idle);
    assert!(w.run(play(Some("b"))).await.ok);
    status(&conn, PlaybackState::Playing, 1.0);
    status(&conn, PlaybackState::Idle, 0.0);
    until("no current file", || w.media.queue().current_id.is_none()).await;
    assert_eq!(w.session("tv").unwrap().state, SessionState::Active);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn switching_between_screen_and_files_on_one_connection() {
    let w = queue(&["a"]);
    w.auto_rtc();
    w.add("page", Browser);
    w.connect("page", Some(screen())).await;
    let conn = w.conn(Browser);
    assert!(w.run(play(None)).await.ok);
    settle().await;
    assert!(w.engine.pipelines.borrow()[0].stopped.get());
    assert!(conn.channels.borrow()[0].closed.get());
    assert_eq!(titles(&conn).len(), 1);
    assert_eq!(w.sessions.selected_source(), media());
    assert!(w.run(select(screen())).await.ok);
    let kinds = conn
        .calls
        .borrow()
        .iter()
        .filter(|c| !matches!(c, ConnectionCall::OpenRtc { .. }))
        .count();
    assert_eq!(kinds, 2);
    assert_eq!(last_but_rtc(&conn), Some(ConnectionCall::Stop));
    assert_eq!(conn.channels.borrow().len(), 2);
    assert!(!in_use(&w, 0));
    assert_eq!(
        w.session("page").unwrap().transport,
        Some(TransportKind::Webrtc)
    );
    // Back to the file: it goes on where it was left.
    assert!(w.run(select(SourceSpec::Media)).await.ok);
    status(&conn, PlaybackState::Playing, 25.0);
    settle().await;
    assert!(w.run(select(screen())).await.ok);
    assert!(w.run(select(SourceSpec::Media)).await.ok);
    let last_start = w.media.prepared.borrow().last().unwrap().start_sec;
    assert!((last_start - 25.0).abs() < 1.0, "{last_start}");
    assert_eq!(w.browser.connections.borrow().len(), 1);
}

fn last_but_rtc(conn: &FakeConnection) -> Option<ConnectionCall> {
    let calls = conn.calls.borrow();
    calls
        .iter()
        .rev()
        .find(|c| !matches!(c, ConnectionCall::OpenRtc { .. }))
        .cloned()
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn selecting_an_empty_queue_leaves_the_screen_on_playing_without_receivers_explains_itself() {
    let w = World::new();
    w.add("tv", Cast);
    w.connect("tv", Some(screen())).await;
    assert!(w.run(select(SourceSpec::Media)).await.ok);
    assert_eq!(w.session("tv").unwrap().source, screen());
    let empty = w.run(play(None)).await;
    assert_eq!(empty.error.as_deref(), Some("The queue is empty."));
    w.sessions.stop_all(None).await;
    w.media.state.borrow_mut().items = vec![media_item("a")];
    let result = w.run(play(None)).await;
    assert_eq!(
        (result.ok, result.error_code),
        (false, Some(ErrorCode::Invalid))
    );
    // Now it starts by itself.
    w.connect("tv", None).await;
    assert_eq!(titles(&w.conn(Cast)), ["a"]);
}

fn subtitled(item: &str, tracks: Vec<SubtitleTrack>) -> MediaItem {
    MediaItem {
        subtitles: tracks,
        ..media_item(item)
    }
}

fn track(id: &str, label: &str, language: Option<&str>, origin: SubtitleOrigin) -> SubtitleTrack {
    SubtitleTrack {
        id: id.into(),
        label: label.into(),
        language: language.map(str::to_owned),
        origin,
    }
}

fn subtitle(id: Option<&str>) -> Command {
    Command::MediaSetSubtitle {
        subtitle_id: id.map(str::to_owned),
    }
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn subtitles_switched_on_the_receiver_when_it_knows_the_track_reloaded_otherwise() {
    let tracks = vec![
        track("s1", "English", Some("en"), SubtitleOrigin::Sidecar),
        track("s2", "Deutsch", None, SubtitleOrigin::Embedded),
    ];
    let w = World::with(vec![subtitled("a", tracks)], SessionTimeouts::default());
    w.add("tv", Cast);
    *w.media.how.borrow_mut() = Box::new(|item, _, start| {
        let english = LoadSubtitle {
            url: "s".into(),
            label: "English".into(),
            language: Some("en".into()),
        };
        Some(PreparedMedia::Url {
            request: farscreen_core::LoadRequest {
                subtitles: vec![english],
                ..load_request(item, start)
            },
            converted: false,
            lease: Lease::none(),
        })
    });
    w.connect("tv", media()).await;
    let conn = w.conn(Cast);
    status(&conn, PlaybackState::Playing, 10.0);
    settle().await;
    assert!(w.run(subtitle(Some("s1"))).await.ok);
    assert_eq!(last(&conn), Some(ConnectionCall::Subtitle(Some(0))));
    assert_eq!(w.media.queue().subtitle_id.as_deref(), Some("s1"));
    assert!(w.run(subtitle(None)).await.ok);
    assert_eq!(last(&conn), Some(ConnectionCall::Subtitle(None)));
    assert!(w.run(subtitle(Some("s2"))).await.ok);
    assert_eq!(titles(&conn).len(), 2);
    assert!((start_of(&w, 1) - 10.0).abs() < 1.0);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn images_stay_until_the_next_item_is_chosen() {
    let picture = MediaItem {
        kind: MediaKind::Image,
        duration_sec: None,
        mime: "image/jpeg".into(),
        ..media_item("p")
    };
    let w = World::with(vec![picture, media_item("b")], SessionTimeouts::default());
    w.add("tv", Cast);
    w.connect("tv", media()).await;
    assert_eq!(w.sessions.playback().state, PlaybackState::Playing);
    assert!(w.run(Command::MediaPause).await.ok);
    assert_eq!(w.conn(Cast).calls.borrow().len(), 1);
    assert!(w.run(Command::MediaNext).await.ok);
    assert_eq!(titles(&w.conn(Cast)), ["p", "b"]);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_receiver_that_gave_up_reconnecting_no_longer_speaks_for_the_queue() {
    let w = queue(&["a"]);
    w.add("tv2", Dlna);
    w.connect("tv", media()).await;
    w.connect("tv2", media()).await;
    status(&w.conn(Cast), PlaybackState::Playing, 10.0);
    status(&w.conn(Dlna), PlaybackState::Playing, 10.0);
    settle().await;
    for _ in 0..10 {
        w.cast
            .connect_answers
            .fail(ErrorCode::Unreachable, "No answer.");
    }
    w.conn(Cast).close(false, "power cut");
    until("giving up", || {
        w.session("tv").unwrap().state == SessionState::Error
    })
    .await;
    assert!(w.run(Command::MediaPause).await.ok);
    assert_eq!(last(&w.conn(Dlna)), Some(ConnectionCall::Pause));
    assert_eq!(w.sessions.playback().state, PlaybackState::Paused);
    // Plain play resumes the receiver that is still there.
    assert!(w.run(Command::MediaResume).await.ok);
    assert_eq!(last(&w.conn(Dlna)), Some(ConnectionCall::Play));
    assert_eq!(w.sessions.playback().state, PlaybackState::Playing);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn the_next_file_fails_the_previous_one_does_not_go_on_playing_unseen() {
    let w = queue(&["a", "bad"]);
    bad_is_unsupported(&w);
    w.connect("tv", media()).await;
    let conn = w.conn(Cast);
    status(&conn, PlaybackState::Playing, 30.0);
    settle().await;
    let result = w.run(Command::MediaNext).await;
    assert_eq!(
        (result.ok, result.error_code),
        (false, Some(ErrorCode::Unsupported))
    );
    until("a stop of the previous file", || {
        last(&conn) == Some(ConnectionCall::Stop)
    })
    .await;
    assert_eq!(w.session("tv").unwrap().state, SessionState::Error);
    assert!(!conn.gone.get());
    assert!(!in_use(&w, 0));
    // A newer load is never stopped by it.
    assert!(w.run(play(Some("a"))).await.ok);
    wait(10).await;
    let kinds: Vec<String> = conn
        .calls
        .borrow()
        .iter()
        .map(|c| format!("{c:?}")[..4].to_owned())
        .collect();
    assert_eq!(kinds, ["Load", "Stop", "Load"]);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn subtitles_a_receiver_that_got_none_is_not_reloaded_when_they_change() {
    let tracks = vec![track("s1", "English", Some("en"), SubtitleOrigin::Sidecar)];
    let w = World::with(vec![subtitled("a", tracks)], SessionTimeouts::default());
    w.add("tv", Airplay);
    w.connect("tv", media()).await;
    let conn = w.conn(Airplay);
    // Like AirPlay.
    conn.features.set(ConnectionFeatures {
        subtitle: false,
        ..conn.features.get()
    });
    status(&conn, PlaybackState::Playing, 40.0);
    settle().await;
    assert!(w.run(subtitle(Some("s1"))).await.ok);
    assert!(w.run(subtitle(None)).await.ok);
    wait(10).await;
    assert_eq!(titles(&conn).len(), 1);
    assert_eq!(w.media.prepared.borrow().len(), 1);
    let switched = (conn.calls.borrow().iter()).any(|c| matches!(c, ConnectionCall::Subtitle(_)));
    assert!(!switched, "nothing to switch on the receiver either");
}
