//! What happens when things break, with a real encoder and injected failures. Needs a desktop
//! session and a graphics card, so it only runs on request:
//! cargo test -p farscreen-video --release -- --ignored --test-threads 1
//! Pictures of the screen are counted and dropped, never stored.

use std::sync::Arc;
use std::sync::atomic::Ordering::SeqCst;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use windows::Win32::Foundation::FILETIME;
use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

use crate::faults;
use crate::{
    AccessUnit, CaptureTarget, EncoderChoice, Pacing, Pipeline, PipelineSpec, Profile, RateControl,
    VideoEngine, VideoError, VideoEvent, VideoParams, adapters,
};

type Log = Arc<Mutex<Vec<(Instant, VideoEvent)>>>;

fn spec(source: Option<CaptureTarget>) -> PipelineSpec {
    PipelineSpec {
        source,
        video: VideoParams {
            max_width: 1280,
            max_height: 720,
            fps: 30,
            bitrate_kbps: 4000,
            underscan_percent: 0.0,
        },
        pacing: Pacing::Constant,
        profile: Profile::ConstrainedBaseline,
        rate_control: RateControl::Steady,
        key_frame_interval: None,
        encoder: EncoderChoice::Auto,
    }
}

/// Returns when the first picture is there.
fn start(engine: &VideoEngine, spec: PipelineSpec) -> (Pipeline, Log) {
    let log = Log::default();
    let sink = Arc::clone(&log);
    let pipeline = engine
        .start(spec, move |event| sink.lock().push((Instant::now(), event)))
        .unwrap();
    assert!(within(5000, || pipeline.stats().frames > 0));
    (pipeline, log)
}

fn pause(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

fn within(ms: u64, done: impl Fn() -> bool) -> bool {
    let end = Instant::now() + Duration::from_millis(ms);
    while !done() {
        if Instant::now() > end {
            return false;
        }
        pause(5);
    }
    true
}

fn frames(log: &Log) -> Vec<AccessUnit> {
    let log = log.lock();
    let frames = log.iter().filter_map(|(_, event)| match event {
        VideoEvent::Frame(unit) => Some(unit.clone()),
        _ => None,
    });
    frames.collect()
}

/// Whether the encoders that were started are hardware ones, in order.
fn started(log: &Log) -> Vec<bool> {
    let log = log.lock();
    let started = log.iter().filter_map(|(_, event)| match event {
        VideoEvent::Started { encoder, .. } => Some(encoder.is_hardware()),
        _ => None,
    });
    started.collect()
}

fn failure(log: &Log) -> Option<(Instant, VideoError)> {
    log.lock().iter().find_map(|(at, event)| match event {
        VideoEvent::Failed(err) => Some((*at, err.clone())),
        _ => None,
    })
}

/// Processor time of this process.
fn cpu() -> Duration {
    let mut times = [FILETIME::default(); 4];
    let [created, exited, kernel, user] = &mut times;
    unsafe { GetProcessTimes(GetCurrentProcess(), created, exited, kernel, user) }.unwrap();
    let ticks = |t: &FILETIME| u64::from(t.dwHighDateTime) << 32 | u64::from(t.dwLowDateTime);
    Duration::from_nanos((ticks(kernel) + ticks(user)) * 100)
}

fn main_screen() -> CaptureTarget {
    let adapters = adapters().unwrap();
    let monitor = adapters.iter().find_map(|adapter| adapter.monitors.first());
    CaptureTarget::Monitor(*monitor.expect("a screen"))
}

#[test]
#[ignore = "needs a graphics card"]
fn a_card_that_is_away_for_two_seconds_gets_its_place_back() {
    let engine = VideoEngine::new();
    let faults = engine.faults();
    let (pipeline, log) = start(&engine, spec(None));
    pause(300);
    let opens = faults.opens.load(SeqCst);
    faults.card_gone.store(true, SeqCst);
    pause(2000);
    let before = pipeline.stats().frames;
    faults.card_gone.store(false, SeqCst);
    let back = Instant::now();
    assert!(within(5000, || pipeline.stats().frames > before));
    println!("back after {:?}", back.elapsed());
    pause(300);
    assert_eq!(started(&log), [true, true]);
    assert!(frames(&log)[before as usize].key);
    // Not one attempt after the other.
    let attempts = faults.opens.load(SeqCst) - opens;
    assert!((2..=5).contains(&attempts), "{attempts} attempts");
    assert!(failure(&log).is_none());
    pipeline.stop();
}

/// Takes about a minute.
#[test]
#[ignore = "needs a graphics card"]
fn software_stands_in_for_a_card_that_stays_away() {
    let engine = VideoEngine::new();
    let faults = engine.faults();
    let (pipeline, log) = start(&engine, spec(None));
    faults.card_gone.store(true, SeqCst);
    let gone = Instant::now();
    assert!(within(15_000, || started(&log).contains(&false)));
    println!("software after {:?}", gone.elapsed());
    assert!(gone.elapsed() > Duration::from_secs(7));
    pause(1000);

    // The first look at the card comes too early, and the stream must not notice it.
    let before = (pipeline.stats().frames, faults.opens.load(SeqCst));
    let since = Instant::now();
    assert!(within(40_000, || faults.opens.load(SeqCst) > before.1));
    let rate = (pipeline.stats().frames - before.0) as f64 / since.elapsed().as_secs_f64();
    assert!((28.0..32.0).contains(&rate), "{rate} pictures per second");
    assert_eq!(started(&log).last(), Some(&false));

    faults.card_gone.store(false, SeqCst);
    assert!(within(70_000, || started(&log).last() == Some(&true)));
    println!("hardware again after {:?}", gone.elapsed());
    pause(1000);
    pipeline.stop();
    let frames = frames(&log);
    let longest = frames
        .windows(2)
        .map(|pair| pair[1].time.since(pair[0].time));
    println!("longest gaps: {:?}", {
        let mut gaps: Vec<Duration> = longest.collect();
        gaps.sort();
        gaps.reverse();
        gaps.truncate(3);
        gaps
    });
    assert!(failure(&log).is_none());
}

#[test]
#[ignore = "needs a graphics card"]
fn an_encoder_that_keeps_its_textures_is_replaced() {
    let engine = VideoEngine::new();
    let faults = engine.faults();
    // The screen, because a still picture needs no new texture.
    let mut spec = spec(None);
    let (pipeline, log) = start(&engine, spec.clone());
    faults.no_textures.store(true, SeqCst);
    spec.video.underscan_percent = 5.0;
    pipeline.configure(spec.video);
    let before = cpu();
    assert!(within(2500, || pipeline.stats().restarts > 0));
    println!("used {:?} of processor time", cpu() - before);
    assert!(cpu() - before < Duration::from_millis(250));
    faults.no_textures.store(false, SeqCst);
    let sent = pipeline.stats().frames;
    assert!(within(5000, || pipeline.stats().frames > sent));
    pipeline.stop();
    assert!(failure(&log).is_none());
}

#[test]
#[ignore = "needs a graphics card"]
fn a_panic_is_reported_at_once() {
    // In the pipeline's own code.
    let engine = VideoEngine::new();
    let (pipeline, log) = start(&engine, spec(None));
    engine.faults().panic.store(true, SeqCst);
    let since = Instant::now();
    assert!(within(1000, || failure(&log).is_some()));
    let (at, err) = failure(&log).unwrap();
    println!("reported after {:?}: {err}", at - since);
    assert!(matches!(err, VideoError::Panicked(_)));
    pipeline.stop();

    // In the callback, on the thread of either encoder.
    for encoder in [EncoderChoice::Auto, EncoderChoice::Software] {
        let log = Log::default();
        let sink = Arc::clone(&log);
        let panicked = Arc::new(Mutex::new(None));
        let noted = Arc::clone(&panicked);
        let spec = PipelineSpec {
            encoder,
            ..spec(None)
        };
        let pipeline = engine
            .start(spec, move |event| {
                sink.lock().push((Instant::now(), event.clone()));
                if matches!(event, VideoEvent::Frame(_)) {
                    *noted.lock() = Some(Instant::now());
                    panic!("injected panic");
                }
            })
            .unwrap();
        assert!(within(5000, || failure(&log).is_some()));
        let (at, err) = failure(&log).unwrap();
        let took = at - panicked.lock().unwrap();
        println!("reported after {took:?}: {err}");
        assert!(matches!(err, VideoError::Panicked(_)));
        assert!(took < Duration::from_millis(100));
        assert_eq!(frames(&log).len(), 1);
        pipeline.stop();
    }
}

#[test]
#[ignore = "needs a graphics card"]
fn a_stuck_driver_costs_no_processor_time() {
    let engine = VideoEngine::new();
    let faults = engine.faults();
    let (pipeline, log) = start(&engine, spec(None));
    *faults.stuck.lock() = true;
    pause(500);
    let (before, count) = (cpu(), log.lock().len());
    pause(2000);
    let used = cpu() - before;
    println!("used {used:?} of processor time in two seconds");
    assert!(used < Duration::from_millis(50));
    let since = Instant::now();
    pipeline.stop();
    println!("stopped after {:?}", since.elapsed());
    assert!(since.elapsed() < Duration::from_secs(6));
    // When the driver comes back to life, nobody must hear of it.
    faults.release();
    pause(1000);
    assert_eq!(log.lock().len(), count);
    let (next, _) = start(&engine, spec(None));
    next.stop();
}

/// The same for the thread that waits for finished pictures.
#[test]
#[ignore = "needs a graphics card"]
fn a_stuck_encoder_thread_is_left_behind_in_silence() {
    let engine = VideoEngine::new();
    let (pipeline, log) = start(&engine, spec(None));
    faults::hold_events(true);
    pause(300);
    let since = Instant::now();
    pipeline.stop();
    engine.release_idle();
    println!("stopped after {:?}", since.elapsed());
    assert!(since.elapsed() < Duration::from_secs(5));
    let count = log.lock().len();
    faults::hold_events(false);
    pause(500);
    assert_eq!(log.lock().len(), count);
    let (next, _) = start(&engine, spec(None));
    next.stop();
}

#[test]
#[ignore = "captures the screen"]
fn standby_releases_everything_and_waking_begins_with_a_key_frame() {
    let engine = VideoEngine::new();
    let (pipeline, log) = start(&engine, spec(Some(main_screen())));
    pause(500);
    for _ in 0..3 {
        let since = Instant::now();
        assert!(pipeline.suspend(Duration::from_secs(2)));
        println!("suspended after {:?}", since.elapsed());
        assert!(!engine.holds_anything());
        let (before, count) = (cpu(), log.lock().len());
        pause(1500);
        assert_eq!(log.lock().len(), count);
        assert!(cpu() - before < Duration::from_millis(50));
        let sent = pipeline.stats().frames;
        let since = Instant::now();
        pipeline.resume();
        assert!(within(5000, || pipeline.stats().frames > sent));
        println!("resumed after {:?}", since.elapsed());
        assert!(frames(&log)[sent as usize].key);
        pause(300);
    }
    // Stopping must work in between, too.
    pipeline.suspend(Duration::from_secs(2));
    let since = Instant::now();
    pipeline.stop();
    assert!(since.elapsed() < Duration::from_millis(200));
    assert!(failure(&log).is_none());
}

/// Black compresses to almost nothing, the screen does not.
#[test]
#[ignore = "captures the screen"]
fn a_paused_stream_never_shows_the_live_screen() {
    let engine = VideoEngine::new();
    let (pipeline, log) = start(&engine, spec(None));
    pipeline.set_paused(true);
    pipeline.set_source(Some(main_screen()));
    pause(2500);
    let largest = |from: usize| {
        let frames = frames(&log);
        frames[from..].iter().map(|f| f.annex_b().len()).max()
    };
    let black = largest(0).unwrap();
    assert!(black < 8000, "{black} bytes");

    pipeline.set_paused(false);
    let live = frames(&log).len();
    pause(1500);
    let screen = largest(live).unwrap();
    println!("largest picture: black {black}, screen {screen} bytes");
    assert!(screen > 2 * black);

    // The frozen picture survives standby.
    pipeline.set_paused(true);
    pause(300);
    let ids = |from: usize| {
        let mut times: Vec<i64> = frames(&log)[from..]
            .iter()
            .map(|f| f.picture_time.0)
            .collect();
        times.dedup();
        times.len()
    };
    let frozen = frames(&log).len();
    assert!(pipeline.suspend(Duration::from_secs(2)));
    pipeline.resume();
    pause(2000);
    assert!(largest(frozen).unwrap() > 2 * black);
    assert_eq!(ids(frozen), 1);
    pipeline.stop();
}

#[test]
#[ignore = "needs a graphics card"]
fn one_encoder_serves_all_formats_and_the_next_pipeline() {
    let engine = VideoEngine::new();
    let mut spec = spec(None);
    let (pipeline, log) = start(&engine, spec.clone());
    for (fps, width, height) in [(60, 1280, 720), (30, 640, 360), (30, 1280, 720)] {
        spec.video.fps = fps;
        (spec.video.max_width, spec.video.max_height) = (width, height);
        let before = frames(&log).len();
        pipeline.configure(spec.video);
        pause(1000);
        let new = frames(&log).split_off(before);
        let first = new.iter().find(|unit| unit.key).unwrap();
        assert_eq!((first.width, first.height), (width, height));
        let info = first.config.as_ref().unwrap().info;
        assert_eq!((info.width, info.height), (width, height));
        assert!(new.len() as u32 + 8 > fps, "{} at {fps}", new.len());
        assert_eq!(new.iter().filter(|unit| unit.key).count(), 1);
    }
    let before = frames(&log).len();
    for kbps in [3000, 5000, 7000, 4000, 8000] {
        spec.video.bitrate_kbps = kbps;
        pipeline.configure(spec.video);
        pause(200);
    }
    let keys = frames(&log)[before..].iter().filter(|f| f.key).count();
    assert_eq!(keys, 0, "key frames for small changes");
    // Far up and down again, as after a network problem. The encoder must go on.
    let (before, opened) = (frames(&log).len(), started(&log).len());
    for kbps in [900, 20_000, 1000, 4000] {
        spec.video.bitrate_kbps = kbps;
        pipeline.configure(spec.video);
        pause(400);
    }
    let after = frames(&log).split_off(before);
    assert!(after.len() > 40, "{}", after.len());
    assert_eq!(after.iter().filter(|unit| unit.key).count(), 1);
    assert_eq!(started(&log).len(), opened);
    assert_eq!(pipeline.stats().restarts, 0);
    pipeline.stop();

    let since = Instant::now();
    let (next, _) = start(&engine, spec);
    println!("the next one started within {:?}", since.elapsed());
    assert_eq!(next.stats().restarts, 0);
    next.stop();
    assert!(engine.holds_anything());
    pause(11_000);
    assert!(!engine.holds_anything());
}
