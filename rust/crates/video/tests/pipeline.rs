//! Needs a desktop session and a graphics card, so it only runs on request:
//! cargo test -p farscreen-video --release -- --ignored --test-threads 1
//! On Linux without a graphics card, x264 takes its place, and Xvfb is desktop enough.
//! Pictures of the screen are counted and dropped, never stored.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use farscreen_video::{
    AccessUnit, CaptureTarget, EncoderChoice, Pacing, Pipeline, PipelineSpec, Profile, RateControl,
    VideoEngine, VideoEvent, VideoParams,
};

type Log = Arc<Mutex<Vec<VideoEvent>>>;

fn spec(source: Option<CaptureTarget>, encoder: EncoderChoice) -> PipelineSpec {
    PipelineSpec {
        source: source.map(Into::into),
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
        encoder,
    }
}

fn start(engine: &VideoEngine, spec: PipelineSpec) -> (Pipeline, Log) {
    let log = Log::default();
    let sink = Arc::clone(&log);
    let pipeline = engine
        .start(spec, move |event| sink.lock().unwrap().push(event))
        .unwrap();
    for _ in 0..500 {
        if pipeline.stats().frames > 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    (pipeline, log)
}

fn frames(log: &Log) -> Vec<AccessUnit> {
    let log = log.lock().unwrap();
    let frames = log.iter().filter_map(|event| match event {
        VideoEvent::Frame(unit) => Some(unit.clone()),
        _ => None,
    });
    frames.collect()
}

fn pause(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

#[cfg(windows)]
fn main_screen() -> CaptureTarget {
    let adapters = farscreen_video::adapters().unwrap();
    let monitor = adapters.iter().find_map(|adapter| adapter.monitors.first());
    CaptureTarget::Monitor(*monitor.expect("a screen"))
}

#[cfg(target_os = "linux")]
fn main_screen() -> CaptureTarget {
    let mut all = farscreen_video::sources::sources().into_iter();
    let screen = all.find(|source| source.display.is_some());
    screen.expect("a screen").target
}

#[test]
#[ignore = "needs a graphics card"]
fn black_without_a_source() {
    for encoder in [EncoderChoice::Auto, EncoderChoice::Software] {
        let (pipeline, log) = start(&VideoEngine::new(), spec(None, encoder));
        let before = pipeline.stats().frames;
        pause(1000);
        let sent = pipeline.stats().frames - before;
        assert!((28..=32).contains(&sent), "{sent} pictures in a second");
        pipeline.request_key_frame();
        pause(300);
        pipeline.stop();

        let frames = frames(&log);
        assert!(frames.is_sorted_by(|a, b| a.time < b.time));
        assert_eq!(frames.iter().filter(|unit| unit.key).count(), 2);
        assert!(frames.iter().all(|unit| unit.key == unit.config.is_some()));
        let config = frames[0].config.as_ref().unwrap();
        assert_eq!((config.info.width, config.info.height), (1280, 720));
        assert_eq!(config.info.profile, 66);
        assert_eq!(config.info.color, Some((1, 1, 1)));
    }
}

#[test]
#[ignore = "captures the screen"]
fn two_pipelines_share_a_screen() {
    let engine = VideoEngine::new();
    let (first, _) = start(&engine, spec(Some(main_screen()), EncoderChoice::Auto));
    let (second, log) = start(&engine, spec(Some(main_screen()), EncoderChoice::Auto));
    first.stop();
    let before = second.stats().frames;
    pause(1000);
    let sent = second.stats().frames - before;
    assert!((28..=32).contains(&sent), "{sent} pictures in a second");
    second.stop();
    assert!(!frames(&log).is_empty());
}

#[test]
#[ignore = "captures the screen"]
fn the_source_can_change_while_running() {
    let (pipeline, log) = start(&VideoEngine::new(), spec(None, EncoderChoice::Auto));
    pipeline.set_source(Some(main_screen().into()));
    pause(2500);
    pipeline.set_source(None);
    pause(500);
    pipeline.set_source(Some(CaptureTarget::Window(0).into()));
    pause(500);
    pipeline.stop();

    let log = log.lock().unwrap();
    let closed = log
        .iter()
        .filter(|event| matches!(event, VideoEvent::SourceClosed));
    assert_eq!(closed.count(), 1);
    assert!(
        !log.iter()
            .any(|event| matches!(event, VideoEvent::Failed(_)))
    );
}

#[test]
#[ignore = "needs a graphics card"]
fn holding_back_needs_no_key_frame() {
    let (pipeline, log) = start(&VideoEngine::new(), spec(None, EncoderChoice::Auto));
    pause(500);
    pipeline.set_held(true);
    pause(200);
    let before = pipeline.stats().frames;
    // Longer than it takes to give up on a stuck encoder.
    pause(4000);
    assert_eq!(pipeline.stats().frames, before);
    pipeline.set_held(false);
    // After seconds without work, Intel's encoder sometimes needs half a second to wake up.
    pause(1000);
    let awake = pipeline.stats().frames;
    assert!(awake > before + 10, "{} pictures", awake - before);
    pause(1000);
    let sent = pipeline.stats().frames - awake;
    assert!((28..=32).contains(&sent), "{sent} pictures in a second");
    pipeline.stop();
    assert_eq!(frames(&log).iter().filter(|unit| unit.key).count(), 1);
}
