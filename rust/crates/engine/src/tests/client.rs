//! The core thread's side against a fake backend: what `test/engine/client.test.ts` checked of
//! the client, without the capture window, plus the rules of 3.2 and 2.6 for standby.
//!
//! Real time throughout: the control thread is a real thread, and paused time would jump ahead
//! while it works.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use farscreen_core::testing::drain;
use farscreen_core::{
    EngineCapabilities, EngineClient, EngineInput, Opened, Pipeline, PipelineChange, PipelineEvent,
    PipelineOutput, PipelineSpec, PlayerAction, VideoParams,
};
use farscreen_model::{ErrorCode, FarscreenError, RtcSignal, SessionStats};
use futures_util::FutureExt;
use parking_lot::Mutex;
use tokio::sync::mpsc;

use crate::client::Client;
use crate::control::{Backend, Command, Id, Note, Notes, Post};

#[derive(Default)]
pub(crate) struct Shared {
    pub log: Mutex<Vec<String>>,
    /// Answers `open` with `Running` at once.
    pub auto_run: AtomicBool,
    pub close_delay: Mutex<Duration>,
    pub shots: AtomicUsize,
    pub snapshot_gate: Mutex<Option<crossbeam_channel::Receiver<()>>>,
    /// `open` panics.
    pub panic: AtomicBool,
}

impl Shared {
    fn log(&self) -> Vec<String> {
        self.log.lock().clone()
    }

    fn count(&self, prefix: &str) -> usize {
        self.log
            .lock()
            .iter()
            .filter(|l| l.starts_with(prefix))
            .count()
    }
}

/// Records what the control thread asks of it.
pub(crate) struct Fake {
    shared: Arc<Shared>,
    pub open: HashMap<Id, Notes>,
}

impl Backend for Fake {
    fn open(&mut self, id: Id, _: PipelineSpec, notes: Notes) {
        self.shared.log.lock().push(format!("open {id}"));
        assert!(
            !self.shared.panic.load(Ordering::Relaxed),
            "a backend that breaks"
        );
        if self.shared.auto_run.load(Ordering::Relaxed) {
            notes.send(Note::Running {
                width: 640,
                height: 360,
                sound: false,
            });
        }
        self.open.insert(id, notes);
    }

    fn command(&mut self, id: Id, command: Command) {
        let text = match command {
            Command::Update(_) => "update".to_owned(),
            Command::Paused(paused) => format!("paused {paused}"),
            Command::KeyFrame => "key frame".to_owned(),
            Command::Signal(RtcSignal::Answer { .. }, _) => "answer".to_owned(),
            Command::Signal(_, _) => "signal".to_owned(),
            Command::Player(action) => format!("player {action:?}"),
        };
        self.shared.log.lock().push(format!("{text} {id}"));
    }

    fn close(&mut self, id: Id) -> Option<Notes> {
        let notes = self.open.remove(&id)?;
        // Like a video pipeline that takes a while to end.
        std::thread::sleep(*self.shared.close_delay.lock());
        self.shared.log.lock().push(format!("close {id}"));
        Some(notes)
    }

    fn ids(&self) -> Vec<Id> {
        self.open.keys().copied().collect()
    }

    fn suspend(&mut self, _: Duration) {
        self.shared.log.lock().push("suspend".into());
    }

    fn release(&mut self, _: Duration) {
        self.shared.log.lock().push("release".into());
    }

    fn tick(&mut self, _: Instant) {}

    fn snapshot(&mut self, source: &str, width: u32, _: Option<u64>) -> Option<(Bytes, u64)> {
        let n = self.shared.shots.fetch_add(1, Ordering::Relaxed) as u64;
        if let Some(gate) = self.shared.snapshot_gate.lock().take() {
            gate.recv_timeout(Duration::from_secs(3)).unwrap();
        }
        Some((Bytes::from(format!("{source} {width} {n}")), n))
    }
}

pub(crate) fn fake() -> (Client<Fake>, Arc<Shared>, Arc<AtomicUsize>) {
    let shared = Arc::new(Shared::default());
    shared.auto_run.store(true, Ordering::Relaxed);
    let probes = Arc::new(AtomicUsize::new(0));
    let counted = probes.clone();
    let probe = Arc::new(move || {
        counted.fetch_add(1, Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(50));
        EngineCapabilities {
            video: true,
            system_audio: true,
        }
    });
    let for_thread = shared.clone();
    let make = move |_: Post<Fake>| Fake {
        shared: for_thread,
        open: HashMap::new(),
    };
    (Client::new(make, probe), shared, probes)
}

pub(crate) fn spec() -> PipelineSpec {
    let (to, _) = mpsc::channel(8);
    PipelineSpec {
        paused: false,
        input: EngineInput::Desktop {
            source_id: "screen:0".into(),
            audio: false,
        },
        video: Some(VideoParams {
            max_width: 1920,
            max_height: 1080,
            max_fps: 30,
            bitrate_kbps: 4000,
            motion: false,
            underscan_percent: 0.0,
        }),
        audio: None,
        output: PipelineOutput::Packets {
            to,
            key_frame_every: Duration::from_secs(1),
        },
    }
}

/// Waits until `check` holds, for up to two seconds.
pub(crate) async fn until(mut check: impl FnMut() -> bool) {
    for _ in 0..400 {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(check(), "timed out");
}

async fn send(client: &Client<Fake>, id: Id, note: Note) {
    let sent = client
        .inspect(move |fake| fake.open.get(&id).map(|notes| notes.send(note)).is_some())
        .await;
    assert_eq!(sent, Some(true), "pipeline {id} is not open");
}

type Started = farscreen_core::Result<Opened<dyn Pipeline, PipelineEvent>>;

fn kinds(events: Vec<PipelineEvent>) -> Vec<String> {
    let name = |event: &PipelineEvent| match event {
        PipelineEvent::Running { .. } => "running".to_owned(),
        PipelineEvent::Signal(_) => "signal".to_owned(),
        PipelineEvent::Link(_) => "link".to_owned(),
        PipelineEvent::Stats(_) => "stats".to_owned(),
        PipelineEvent::Player(_) => "player".to_owned(),
        PipelineEvent::Shows(_) => "shows".to_owned(),
        PipelineEvent::Stopped(None) => "stopped".to_owned(),
        PipelineEvent::Stopped(Some(e)) => format!("stopped {}", e.code.as_str()),
    };
    events.iter().map(name).collect()
}

#[tokio::test(flavor = "local")]
async fn start_delivers_what_came_before_running() {
    let (client, shared, _) = fake();
    shared.auto_run.store(false, Ordering::Relaxed);
    let starting = tokio::task::spawn_local(client.start(spec()));
    until(|| shared.count("open") == 1).await;
    let offer = RtcSignal::Offer { sdp: "v=0".into() };
    send(&client, 1, Note::Signal(offer)).await;
    let running = Note::Running {
        width: 640,
        height: 360,
        sound: false,
    };
    send(&client, 1, running).await;
    let Opened { handle, mut events } = starting.await.unwrap().unwrap();
    // Events after the start arrive in order, behind those before.
    send(&client, 1, Note::Stats(SessionStats::default())).await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(kinds(drain(&mut events)), ["signal", "running", "stats"]);
    drop(handle);
}

#[tokio::test(flavor = "local")]
async fn commands_arrive_in_order_and_stop_twice_is_harmless() {
    let (client, shared, _) = fake();
    let Opened { handle, mut events } = client.start(spec()).await.unwrap();
    handle.update(PipelineChange {
        audio: Some(None),
        ..PipelineChange::default()
    });
    handle.set_paused(true);
    handle.request_key_frame();
    handle.signal(RtcSignal::EndOfCandidates);
    handle.player(PlayerAction::Play);
    handle.stop().await;
    handle.stop().await;
    drop(handle);
    tokio::time::sleep(Duration::from_millis(50)).await;
    let log = shared.log();
    assert_eq!(
        log,
        [
            "open 1",
            "update 1",
            "paused true 1",
            "key frame 1",
            "signal 1",
            "player Play 1",
            "close 1"
        ]
    );
    assert_eq!(kinds(drain(&mut events)), ["running", "stopped"]);
}

#[tokio::test(flavor = "local")]
async fn signalling_backlog_is_bounded_and_does_not_drop_stop() {
    let (client, shared, _) = fake();
    let Opened { handle, .. } = client.start(spec()).await.unwrap();
    let (entered, ready) = tokio::sync::oneshot::channel();
    let (release, gate) = crossbeam_channel::bounded(1);
    let mut blocked = Box::pin(client.inspect(move |_| {
        let _ = entered.send(());
        gate.recv_timeout(Duration::from_secs(3)).unwrap();
    }));
    assert!((&mut blocked).now_or_never().is_none());
    ready.await.unwrap();

    handle.signal(RtcSignal::Answer {
        sdp: "x".repeat(200_001),
    });
    for _ in 0..80 {
        handle.signal(RtcSignal::EndOfCandidates);
    }
    let stopped = handle.stop();
    release.send(()).unwrap();
    stopped.await;
    assert_eq!(shared.count("signal"), 64);
    assert_eq!(shared.count("answer"), 0);
    assert_eq!(shared.count("close"), 1);
}

#[tokio::test(flavor = "local")]
async fn a_source_that_goes_while_starting_fails_the_start_as_gone() {
    let (client, shared, _) = fake();
    shared.auto_run.store(false, Ordering::Relaxed);
    let starting = tokio::task::spawn_local(client.start(spec()));
    until(|| shared.count("open") == 1).await;
    let gone = FarscreenError::new(ErrorCode::SourceGone, "The window is gone.");
    send(&client, 1, Note::Stopped(Some(gone))).await;
    let error = starting.await.unwrap().err().unwrap();
    assert_eq!(error.code, ErrorCode::SourceGone);
    assert_eq!(error.message, "The window is gone.");

    // Once running, the end of the source is the last event.
    shared.auto_run.store(true, Ordering::Relaxed);
    let Opened { handle, mut events } = client.start(spec()).await.unwrap();
    let gone = FarscreenError::new(ErrorCode::SourceGone, "Closed.");
    send(&client, 2, Note::Stopped(Some(gone))).await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(
        kinds(drain(&mut events)),
        ["running", "stopped source-gone"]
    );
    drop(handle);
}

#[tokio::test(flavor = "local")]
async fn standby_closes_starting_pipelines_and_refuses_until_allowed() {
    let (client, shared, _) = fake();
    let Opened { handle, .. } = client.start(spec()).await.unwrap();
    shared.auto_run.store(false, Ordering::Relaxed);
    let starting = tokio::task::spawn_local(client.start(spec()));
    until(|| shared.count("open") == 2).await;
    // The refusal begins with the call; the task only waits.
    let stopping = client.stop_all();
    let refused = client.start(spec()).await.err().unwrap();
    assert_eq!(refused.code, ErrorCode::Cancelled);
    stopping.await;
    let late: Started = starting.await.unwrap();
    assert_eq!(late.err().unwrap().code, ErrorCode::Cancelled);
    assert_eq!(shared.count("close"), 2);
    assert_eq!(shared.count("release"), 1);

    client.allow_start();
    shared.auto_run.store(true, Ordering::Relaxed);
    let again = client.start(spec()).await;
    assert!(again.is_ok());
    drop((handle, again));
}

#[tokio::test(flavor = "local")]
async fn standby_suspends_video_before_closing_and_releasing_it() {
    let (client, shared, _) = fake();
    let Opened { handle, .. } = client.start(spec()).await.unwrap();
    client.stop_all().await;
    assert_eq!(shared.log(), ["open 1", "suspend", "close 1", "release"]);
    drop(handle);
}

#[tokio::test(flavor = "local")]
async fn standby_invalidates_running_reply_already_queued_before_resume() {
    let (client, shared, _) = fake();
    shared.auto_run.store(false, Ordering::Relaxed);
    let mut starting = client.start(spec());
    assert!((&mut starting).now_or_never().is_none());
    send(
        &client,
        1,
        Note::Running {
            width: 640,
            height: 360,
            sound: false,
        },
    )
    .await;
    let stopped = client.stop_all();
    client.allow_start();

    assert_eq!(
        starting.await.err().map(|error| error.code),
        Some(ErrorCode::Cancelled)
    );
    stopped.await;
    assert_eq!(shared.count("close"), 1);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_stalled_backend_cannot_keep_start_waiting_for_the_session_timeout() {
    let (client, shared, _) = fake();
    shared.auto_run.store(false, Ordering::Relaxed);
    let result = tokio::time::timeout(Duration::from_secs(31), client.start(spec())).await;
    let error = result
        .expect("the engine should give up first")
        .err()
        .unwrap();
    assert_eq!(error.code, ErrorCode::Internal);
    assert_eq!(
        error.message,
        "The capture did not start in time. Try again."
    );
}

#[tokio::test(flavor = "local")]
async fn a_start_given_up_closes_its_pipeline_also_when_it_comes_up_later() {
    let (client, shared, _) = fake();
    shared.auto_run.store(false, Ordering::Relaxed);
    let starting = tokio::task::spawn_local(client.start(spec()));
    until(|| shared.count("open") == 1).await;
    starting.abort();
    let _ = starting.await;
    until(|| shared.count("close 1") == 1).await;
    // Running after that goes nowhere and opens nothing.
    let _ = client
        .inspect(|fake| {
            if let Some(notes) = fake.open.get(&1) {
                notes.send(Note::Running {
                    width: 1,
                    height: 1,
                    sound: false,
                });
            }
        })
        .await;
    assert_eq!(shared.log(), ["open 1", "close 1"]);
}

/// Acceptance of WP19: dropping 20 pipelines, some while they start, never holds the core thread
/// more than 5 ms. Every close takes 40 ms on the control thread here.
#[tokio::test(flavor = "local")]
async fn dropping_twenty_pipelines_never_holds_the_core_thread() {
    let (client, shared, _) = fake();
    *shared.close_delay.lock() = Duration::from_millis(40);
    let mut running = Vec::new();
    for _ in 0..14 {
        running.push(client.start(spec()).await.unwrap());
    }
    shared.auto_run.store(false, Ordering::Relaxed);
    // Polled once: the request is out, the answer is awaited.
    let mut starting = Vec::new();
    for _ in 0..6 {
        let mut task = client.start(spec());
        assert!((&mut task).now_or_never().is_none());
        starting.push(task);
    }
    until(|| shared.count("open") == 20).await;
    let mut worst = Duration::ZERO;
    for task in starting {
        let began = Instant::now();
        drop(task);
        worst = worst.max(began.elapsed());
    }
    for opened in running {
        let began = Instant::now();
        drop(opened);
        worst = worst.max(began.elapsed());
    }
    println!("longest drop on the core thread: {worst:?}");
    assert!(worst < Duration::from_millis(5), "{worst:?}");
    // The control thread works them off: 20 times 40 ms.
    for _ in 0..300 {
        if shared.count("close") == 20 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(shared.count("close"), 20);
}

#[tokio::test(flavor = "local")]
async fn previews_are_versioned_and_filtered() {
    let (client, _, _) = fake();
    let mut ready = client.previews().subscribe();
    client.set_preview_sources(&["screen:0".into()], Duration::from_millis(500), 320);
    until(|| client.preview("screen:0").is_some()).await;
    let (jpeg, first) = client.preview("screen:0").unwrap();
    assert!(jpeg.starts_with(b"screen:0"));
    assert_eq!(client.preview("window:1"), None);
    until(|| client.preview("screen:0").is_some_and(|(_, v)| v > first)).await;
    let announced = drain(&mut ready);
    assert!(announced.iter().all(|r| r.source_id == "screen:0"));
    assert!(!announced.is_empty());
    client.set_preview_sources(&[], Duration::from_millis(500), 320);
    assert_eq!(client.preview("screen:0"), None);
}

#[tokio::test(flavor = "local")]
async fn a_preview_in_flight_cannot_return_after_the_source_is_removed_and_added_again() {
    let (client, shared, _) = fake();
    let (release, gate) = crossbeam_channel::bounded(1);
    *shared.snapshot_gate.lock() = Some(gate);
    let source = ["screen:0".to_owned()];
    client.set_preview_sources(&source, Duration::from_secs(1), 320);
    until(|| shared.shots.load(Ordering::Relaxed) == 1).await;
    client.set_preview_sources(&[], Duration::from_secs(1), 320);
    client.set_preview_sources(&source, Duration::from_secs(1), 160);
    release.send(()).unwrap();
    until(|| client.preview("screen:0").is_some()).await;
    let (jpeg, version) = client.preview("screen:0").unwrap();
    assert!(jpeg.starts_with(b"screen:0 160 "), "{jpeg:?}");
    assert_eq!(version, 1);
}

#[tokio::test(flavor = "local")]
async fn capabilities_are_probed_once() {
    let (client, _, probes) = fake();
    assert_eq!(client.known_capabilities(), None);
    let (a, b) = tokio::join!(client.capabilities(), client.capabilities());
    assert_eq!(a, b);
    assert!(a.video);
    assert_eq!(client.known_capabilities(), Some(a));
    let _ = client.capabilities().await;
    assert_eq!(probes.load(Ordering::Relaxed), 1);
}

/// `client.test.ts`: main waits longer for a start than the engine needs to report its own
/// failure. Sessions waits 62 s for a capture (2.5).
#[test]
fn the_engine_gives_up_before_sessions_does() {
    assert!(crate::backend::START_LIMIT < Duration::from_secs(62));
}

/// The handle is `Rc<dyn Pipeline>`, so dropping the engine while pipelines exist must work.
#[tokio::test(flavor = "local")]
async fn pipelines_outlive_the_engine_harmlessly() {
    let (client, _, _) = fake();
    let Opened { handle, .. } = client.start(spec()).await.unwrap();
    drop(client);
    handle.set_paused(true);
    let began = Instant::now();
    drop(handle);
    assert!(began.elapsed() < Duration::from_millis(5));
}

/// client.test.ts, crash: a panic on the control thread fails that start, and the engine goes on.
#[tokio::test(flavor = "local")]
async fn a_panic_on_the_control_thread_fails_the_start_and_nothing_else() {
    let (client, shared, _) = fake();
    let Opened { handle, .. } = client.start(spec()).await.unwrap();
    shared.panic.store(true, Ordering::Relaxed);
    let failed = tokio::time::timeout(Duration::from_secs(2), client.start(spec())).await;
    let error = failed.unwrap().err().unwrap();
    assert_eq!(error.code, ErrorCode::Internal);
    assert_eq!(
        error.message,
        "The capture engine stopped unexpectedly. Start sending again."
    );
    shared.panic.store(false, Ordering::Relaxed);
    assert!(client.start(spec()).await.is_ok());
    handle.request_key_frame();
    until(|| shared.count("key frame 1") == 1).await;
}

/// client.test.ts, dispose while starting: the start fails instead of waiting for ever.
#[tokio::test(flavor = "local")]
async fn dropping_the_engine_while_starting_fails_the_start() {
    let (client, shared, _) = fake();
    shared.auto_run.store(false, Ordering::Relaxed);
    let starting = tokio::task::spawn_local(client.start(spec()));
    until(|| shared.count("open") == 1).await;
    drop(client);
    let ended = tokio::time::timeout(Duration::from_secs(2), starting).await;
    assert_eq!(
        ended.unwrap().unwrap().err().unwrap().code,
        ErrorCode::Cancelled
    );
    until(|| shared.count("close 1") == 1).await;
}
