//! What happens when things break, with a real encoder and injected failures. Needs a desktop
//! session and a graphics card, so it only runs on request:
//! cargo test -p farscreen-video --release -- --ignored --test-threads 1
//! Pictures of the screen are counted and dropped, never stored.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use windows::Win32::Foundation::{FILETIME, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, GetDC, ReleaseDC, SRCCOPY, StretchDIBits,
};
use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, HWND_BOTTOM, MSG, PM_REMOVE,
    PeekMessageW, RegisterClassW, SWP_NOACTIVATE, SWP_SHOWWINDOW, SetWindowPos, WNDCLASSW,
    WS_EX_NOACTIVATE, WS_POPUP,
};
use windows::core::w;

use crate::convert::{Converter, Memory};
use crate::faults;
use crate::feed::Uploader;
use crate::{
    AccessUnit, CaptureTarget, CardPicture, Colors, EncoderChoice, FeedPicture, FrameFeed, Nv12,
    Pacing, Pipeline, PipelineSpec, Profile, RateControl, Timestamp, VideoEngine, VideoError,
    VideoEvent, VideoParams, adapters,
};

type Log = Arc<Mutex<Vec<(Instant, VideoEvent)>>>;

fn spec(source: Option<CaptureTarget>) -> PipelineSpec {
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

/// A window of our own full of noise that changes all the time. Some failures of encoders only show
/// with pictures that fill the bitrate. It lies behind all others and never takes the focus.
struct NoiseWindow {
    handle: isize,
    running: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl NoiseWindow {
    const SIZE: (i32, i32) = (1620, 1080);

    fn open() -> Self {
        let running = Arc::new(AtomicBool::new(true));
        let go_on = Arc::clone(&running);
        let (tell, told) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || unsafe {
            let (width, height) = Self::SIZE;
            let class = w!("FarscreenNoiseWindow");
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(noise_proc),
                lpszClassName: class,
                ..Default::default()
            });
            let window = CreateWindowExW(
                WS_EX_NOACTIVATE,
                class,
                w!("Farscreen test window"),
                WS_POPUP,
                100,
                100,
                width,
                height,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let flags = SWP_NOACTIVATE | SWP_SHOWWINDOW;
            SetWindowPos(window, Some(HWND_BOTTOM), 100, 100, width, height, flags).unwrap();
            tell.send(window.0 as isize).unwrap();
            let mut seed = 1;
            while go_on.load(SeqCst) {
                let mut message = MSG::default();
                while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&message);
                }
                paint_noise(window, &mut seed);
                let _ = DwmFlush();
            }
            let _ = DestroyWindow(window);
        });
        Self {
            handle: told.recv().unwrap(),
            running,
            thread: Some(thread),
        }
    }

    fn target(&self) -> CaptureTarget {
        CaptureTarget::Window(self.handle)
    }
}

impl Drop for NoiseWindow {
    fn drop(&mut self) {
        self.running.store(false, SeqCst);
        let _ = self.thread.take().map(JoinHandle::join);
    }
}

unsafe extern "system" fn noise_proc(window: HWND, kind: u32, a: WPARAM, b: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(window, kind, a, b) }
}

/// Blocks of 4x4 pixels in random greys.
unsafe fn paint_noise(window: HWND, seed: &mut u32) {
    let (width, height) = NoiseWindow::SIZE;
    let (columns, rows) = (width / 4, height / 4);
    let pixels: Vec<u32> = (0..columns * rows)
        .map(|_| (random(seed) >> 24) * 0x01_01_01)
        .collect();
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: columns,
            biHeight: -rows,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let bits = Some(pixels.as_ptr().cast());
    unsafe {
        let canvas = GetDC(Some(window));
        StretchDIBits(
            canvas,
            0,
            0,
            width,
            height,
            0,
            0,
            columns,
            rows,
            bits,
            &info,
            DIB_RGB_COLORS,
            SRCCOPY,
        );
        ReleaseDC(Some(window), canvas);
    }
}

fn random(seed: &mut u32) -> u32 {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 17;
    *seed ^= *seed << 5;
    *seed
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
        // At once means in a fraction of the three seconds that a stuck encoder is given. One
        // run under heavy load took longer than 100 ms.
        assert!(took < Duration::from_millis(300));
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
    assert!(engine.release_idle(Duration::from_secs(3)));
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

fn closed(log: &Log) -> usize {
    let log = log.lock();
    let closed = log
        .iter()
        .filter(|(_, event)| matches!(event, VideoEvent::SourceClosed));
    closed.count()
}

/// A capture that Windows refuses is told apart from a source that is gone, so the engine can say
/// which one it was. The refusal is injected; the screen and window are real.
#[test]
#[ignore = "captures the screen"]
fn a_refused_capture_is_not_a_source_that_is_gone() {
    let engine = VideoEngine::new();
    engine.faults().capture_denied.store(true, SeqCst);
    let log = Log::default();
    let sink = Arc::clone(&log);
    let pipeline = engine
        .start(spec(Some(main_screen())), move |event| {
            sink.lock().push((Instant::now(), event))
        })
        .unwrap();
    assert!(within(5000, || closed(&log) == 1));
    let refused = pipeline.capture_failure().expect("a refusal");
    assert_eq!(
        refused.hresult(),
        Some(windows::Win32::Foundation::E_ACCESSDENIED)
    );

    // Allowed again: the screen opens and the failure is forgotten.
    engine.faults().capture_denied.store(false, SeqCst);
    pipeline.set_source(Some(main_screen().into()));
    let sent = pipeline.stats().frames;
    assert!(within(5000, || pipeline.stats().frames > sent + 10));
    assert!(pipeline.capture_failure().is_none());

    // A window that does not exist is gone, not refused. No window is opened for this.
    pipeline.set_source(Some(CaptureTarget::Window(0x0bad_0000).into()));
    assert!(within(5000, || closed(&log) == 2));
    assert!(pipeline.capture_failure().is_none());
    pipeline.stop();
    assert!(failure(&log).is_none());
}

/// Black compresses to almost nothing, the screen does not.
#[test]
#[ignore = "captures the screen"]
fn a_paused_stream_never_shows_the_live_screen() {
    let engine = VideoEngine::new();
    let (pipeline, log) = start(&engine, spec(None));
    pipeline.set_paused(true);
    pipeline.set_source(Some(main_screen().into()));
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
    pipeline.stop();

    // The next pipeline takes the encoder over, as long as its bitrate never changed.
    assert!(engine.holds_anything());
    let since = Instant::now();
    let (pipeline, log) = start(&engine, spec.clone());
    println!("the next one started within {:?}", since.elapsed());
    assert_eq!(started(&log), [true]);
    assert_eq!(pipeline.stats().restarts, 0);

    let before = frames(&log).len();
    for kbps in [3000, 5000, 7000, 4000, 8000] {
        spec.video.bitrate_kbps = kbps;
        pipeline.configure(spec.video);
        pause(200);
    }
    let keys = frames(&log)[before..].iter().filter(|f| f.key).count();
    assert_eq!(keys, 0, "key frames for small changes");
    // Far up and down again, as after a network problem. That needs a new encoder.
    let before = frames(&log).len();
    for kbps in [900, 20_000, 1000, 4000] {
        spec.video.bitrate_kbps = kbps;
        pipeline.configure(spec.video);
        pause(400);
    }
    let after = frames(&log).split_off(before);
    assert!(after.len() > 40, "{}", after.len());
    assert_eq!(after.iter().filter(|unit| unit.key).count(), 1);
    assert_eq!(started(&log), [true, true]);
    assert_eq!(pipeline.stats().restarts, 0);
    pipeline.stop();
    // Its bitrate changed, so it is of no use to the next one.
    assert!(!engine.holds_anything());
}

/// Intel's encoder accepts a new format after its bitrate was changed, and then fails at the first
/// picture. That used to end in software.
#[test]
#[ignore = "opens a window"]
fn a_changed_bitrate_spoils_neither_the_next_size_nor_the_next_pipeline() {
    let window = NoiseWindow::open();
    let make = |width, height, bitrate_kbps| PipelineSpec {
        video: VideoParams {
            max_width: width,
            max_height: height,
            fps: 60,
            bitrate_kbps,
            underscan_percent: 0.0,
        },
        pacing: Pacing::Live,
        ..spec(Some(window.target()))
    };
    for _ in 0..4 {
        let engine = VideoEngine::new();
        let (pipeline, log) = start(&engine, make(1620, 1080, 8000));
        pause(500);
        pipeline.configure(make(1620, 1080, 6000).video);
        pause(700);
        pipeline.configure(make(1080, 720, 6000).video);
        pause(1200);
        println!("new size: {:?} {:?}", started(&log), pipeline.stats());
        assert!(started(&log).iter().all(|hardware| *hardware));
        assert_eq!(pipeline.stats().restarts, 0);

        pipeline.configure(make(1080, 720, 5000).video);
        pause(500);
        pipeline.stop();
        let (next, log) = start(&engine, make(1080, 720, 8000));
        pause(1000);
        println!("next one: {:?} {:?}", started(&log), next.stats());
        assert!(started(&log).iter().all(|hardware| *hardware));
        assert_eq!(next.stats().restarts, 0);
        next.stop();
    }
}

/// The card is back 0.7 s after standby.
#[test]
#[ignore = "needs a graphics card"]
fn a_card_that_is_slow_to_wake_up_gets_its_place_back() {
    let name = VideoEngine::encoders(None).unwrap()[0].name.clone();
    for encoder in [EncoderChoice::Auto, EncoderChoice::Named(name)] {
        let engine = VideoEngine::new();
        let spec = PipelineSpec {
            encoder,
            ..spec(None)
        };
        let (pipeline, log) = start(&engine, spec);
        pause(300);
        assert!(pipeline.suspend(Duration::from_secs(3)));
        let sent = pipeline.stats().frames;
        engine.faults().card_gone.store(true, SeqCst);
        pipeline.resume();
        pause(700);
        engine.faults().card_gone.store(false, SeqCst);
        assert!(within(5000, || pipeline.stats().frames > sent));
        assert_eq!(started(&log), [true, true]);
        assert!(failure(&log).is_none());
        pipeline.stop();
    }
}

#[test]
#[ignore = "needs a graphics card"]
fn a_failure_while_the_size_changes_is_forgiven() {
    let engine = VideoEngine::new();
    let mut spec = spec(None);
    let (pipeline, log) = start(&engine, spec.clone());
    pause(300);
    engine.faults().card_gone.store(true, SeqCst);
    (spec.video.max_width, spec.video.max_height) = (640, 360);
    pipeline.configure(spec.video);
    pause(700);
    engine.faults().card_gone.store(false, SeqCst);
    assert!(within(5000, || started(&log).len() > 1));
    assert_eq!(started(&log), [true, true]);
    pipeline.stop();
}

/// Standby in the middle of an attempt to return to the card.
#[test]
#[ignore = "needs a graphics card"]
fn standby_waits_for_the_attempt_to_return_to_the_card() {
    let engine = VideoEngine::new();
    let (pipeline, log) = start(&engine, spec(None));
    let opens = || engine.faults().opens.load(SeqCst);
    engine.faults().card_gone.store(true, SeqCst);
    assert!(within(15_000, || started(&log).contains(&false)));
    engine.faults().card_gone.store(false, SeqCst);
    let before = opens();
    assert!(within(40_000, || opens() > before));
    let since = Instant::now();
    assert!(pipeline.suspend(Duration::from_secs(2)));
    println!("suspended after {:?}", since.elapsed());
    assert!(!engine.holds_anything());
    pipeline.stop();
}

/// A grey ramp from left to right, and colour that changes from top to bottom, with `pad` bytes
/// at the end of each row and two rows more than the picture.
fn ramp(width: u32, height: u32, pad: u32, shift: u8) -> Nv12 {
    let (stride, rows) = (width + pad, height + 2);
    let mut data = vec![0u8; (stride * rows * 3 / 2) as usize];
    let (luma, chroma) = data.split_at_mut((stride * rows) as usize);
    for y in 0..height as usize {
        for x in 0..width as usize {
            luma[y * stride as usize + x] = (16 + x * 219 / width as usize) as u8 ^ shift;
        }
    }
    for y in 0..height as usize / 2 {
        for x in 0..width as usize / 2 {
            let at = y * stride as usize + x * 2;
            chroma[at] = (64 + y * 128 * 2 / height as usize) as u8;
            chroma[at + 1] = 200 - (y * 100 * 2 / height as usize) as u8;
        }
    }
    Nv12 {
        data: data.into(),
        stride,
        rows,
        width,
        height,
        colors: Colors::default(),
    }
}

/// Upload and conversion on the graphics card leave the numbers of an NV12 picture as they are,
/// whether it comes from memory, from another device or from the device of the pipeline.
#[test]
#[ignore = "needs a graphics card"]
fn fed_pictures_reach_the_encoder_unchanged() {
    crate::mf::start_com().unwrap();
    let _runtime = crate::mf::Runtime::enter().unwrap();
    let engine = VideoEngine::new();
    let ours = engine.graphics_device().unwrap().0;
    let other = Arc::new(crate::d3d::Device::open(&adapters().unwrap()[0]).unwrap());
    let manager = crate::mf::device_manager(&ours).unwrap();
    let size = crate::geometry::Size::new(640, 360);
    let fps = 30;
    let mut converter =
        Converter::new(Arc::clone(&ours), &manager, size, fps, Memory::Cpu).unwrap();
    let mut uploader = Uploader::default();
    let source = ramp(640, 360, 64, 0);
    let expected = |row: usize, x: usize| source.data[row * source.stride as usize + x];

    let on_card = |device: &Arc<crate::d3d::Device>| {
        let planes = crate::d3d::Planes {
            data: source.data.clone(),
            stride: source.stride as usize,
            size: crate::geometry::Size::new(640, source.rows),
            nv12: true,
        };
        let mut texture = crate::d3d::PlaneTexture::new(device, &planes.desc()).unwrap();
        texture.write(device, &planes).unwrap();
        let picture = CardPicture {
            texture: texture.texture.clone(),
            slice: 0,
            width: 640,
            height: 360,
            colors: Colors::default(),
            keep: None,
        };
        FeedPicture::on_card(Timestamp(7), picture).unwrap()
    };
    let memory = FeedPicture::nv12(Timestamp(7), ramp(640, 360, 64, 0)).unwrap();
    for (what, picture) in [
        ("memory", memory),
        ("another device", on_card(&other)),
        ("our device", on_card(&ours)),
    ] {
        let feed = FrameFeed::new();
        feed.push(picture);
        let fed = feed.latest().unwrap();
        let shown = uploader.show(&ours, &fed).unwrap();
        assert_eq!((shown.size, shown.time), (size, Timestamp(7)));
        let still = converter.convert(&shown, 0.0).unwrap().unwrap();
        let sample = still.stamp(0, Duration::from_millis(33)).unwrap();
        let data = unsafe {
            let buffer = sample.ConvertToContiguousBuffer().unwrap();
            let (mut start, mut length) = (std::ptr::null_mut(), 0);
            buffer.Lock(&mut start, None, Some(&mut length)).unwrap();
            let data = std::slice::from_raw_parts(start, length as usize).to_vec();
            buffer.Unlock().unwrap();
            data
        };
        let mut worst = 0;
        for row in 0..540 {
            // Chroma rows of the source begin after its two extra rows of brightness.
            let from = if row < 360 { row } else { row + 2 };
            for x in 0..640 {
                let off = data[row * 640 + x].abs_diff(expected(from, x));
                worst = worst.max(off);
            }
        }
        println!("{what}: largest difference {worst}");
        assert!(worst <= 2, "{what}: {worst}");
    }
}

/// The acceptance test of the feed: what is pushed leaves with its time, with either encoder.
#[test]
#[ignore = "needs a graphics card"]
fn a_fed_picture_arrives_with_its_time() {
    for encoder in [EncoderChoice::Auto, EncoderChoice::Software] {
        let engine = VideoEngine::new();
        let feed = FrameFeed::new();
        let spec = PipelineSpec {
            encoder: encoder.clone(),
            ..spec(None)
        };
        let log = Log::default();
        let sink = Arc::clone(&log);
        let spec = PipelineSpec {
            source: Some(feed.clone().into()),
            ..spec
        };
        let pipeline = engine
            .start(spec, move |event| sink.lock().push((Instant::now(), event)))
            .unwrap();
        // There is no queue: what comes while the encoder opens gives way to newer pictures.
        feed.push(FeedPicture::nv12(Timestamp::now(), ramp(1280, 720, 0, 0)).unwrap());
        assert!(within(5000, || pipeline.stats().frames > 0));
        // A film at 24 pictures per second, stamped 40 ms ahead, in a stream of 30.
        let first = Timestamp::now() + Duration::from_millis(100);
        let times: Vec<Timestamp> = (0..48)
            .map(|n| first + Duration::from_micros(41_667 * n))
            .collect();
        for (n, time) in times.iter().enumerate() {
            while Timestamp::now() + Duration::from_millis(40) < *time {
                pause(1);
            }
            let picture = ramp(1280, 720, 0, n as u8);
            feed.push(FeedPicture::nv12(*time, picture).unwrap());
        }
        pause(500);
        pipeline.stop();
        let frames = frames(&log);
        let fresh: Vec<&AccessUnit> = (frames.iter())
            .filter(|unit| !unit.repeated && unit.time >= first)
            .collect();
        let got: Vec<Timestamp> = fresh.iter().map(|unit| unit.time).collect();
        println!(
            "{encoder:?}: {} pictures, {} new",
            frames.len(),
            fresh.len()
        );
        assert_eq!(got, times, "{encoder:?}");
        assert!(fresh.iter().all(|unit| unit.picture_time == unit.time));
        assert!(
            fresh
                .iter()
                .all(|unit| (unit.width, unit.height) == (1280, 720))
        );
        assert!(frames.is_sorted_by(|a, b| a.time < b.time));
        // Repeats only before the first and after the last.
        let between = frames
            .iter()
            .filter(|unit| unit.repeated && unit.time > times[0] && unit.time < times[47]);
        assert_eq!(between.count(), 0, "{encoder:?}");
        assert!(failure(&log).is_none());
    }
}

/// A producer that goes on in standby costs the pipeline nothing.
#[test]
#[ignore = "needs a graphics card"]
fn a_suspended_feed_uses_no_processor() {
    let engine = VideoEngine::new();
    let feed = FrameFeed::new();
    let spec = PipelineSpec {
        source: Some(feed.clone().into()),
        ..spec(None)
    };
    let log = Log::default();
    let sink = Arc::clone(&log);
    let pipeline = engine
        .start(spec, move |event| sink.lock().push((Instant::now(), event)))
        .unwrap();
    let running = Arc::new(AtomicBool::new(true));
    let producer = {
        let (feed, running) = (feed.clone(), Arc::clone(&running));
        let picture = ramp(1280, 720, 0, 0);
        std::thread::spawn(move || {
            while running.load(SeqCst) {
                let picture = Nv12 {
                    data: picture.data.clone(),
                    ..picture
                };
                feed.push(FeedPicture::nv12(Timestamp::now(), picture).unwrap());
                pause(33);
            }
        })
    };
    assert!(within(5000, || pipeline.stats().frames > 30));
    let since = Instant::now();
    assert!(pipeline.suspend(Duration::from_secs(2)));
    println!("suspended after {:?}", since.elapsed());
    assert!(!engine.holds_anything());
    pause(300);
    let (before, sent) = (cpu(), pipeline.stats().frames);
    pause(3000);
    let used = cpu() - before;
    println!("used {used:?} in three seconds, with the producer");
    assert_eq!(pipeline.stats().frames, sent);
    pipeline.resume();
    assert!(within(3000, || pipeline.stats().frames > sent + 10));
    running.store(false, SeqCst);
    producer.join().unwrap();
    pipeline.stop();
    assert!(failure(&log).is_none());
    assert!(used < Duration::from_millis(50), "{used:?}");
}

/// Previews only use what runs.
#[test]
#[ignore = "opens a window"]
fn snapshots_come_from_a_running_capture_only() {
    let window = NoiseWindow::open();
    let engine = VideoEngine::new();
    assert!(
        engine
            .snapshot(window.target(), 480, None)
            .unwrap()
            .is_none()
    );
    let (pipeline, _) = start(&engine, spec(Some(window.target())));
    pause(300);
    let since = Instant::now();
    let shot = engine
        .snapshot(window.target(), 480, None)
        .unwrap()
        .unwrap();
    println!("{} bytes in {:?}", shot.jpeg.len(), since.elapsed());
    assert_eq!((shot.width, shot.height), (480, 320));
    assert_eq!(shot.jpeg[..3], [0xff, 0xd8, 0xff]);
    pause(100);
    let next = engine.snapshot(window.target(), 480, Some(shot.picture));
    assert!(next.unwrap().unwrap().picture != shot.picture);
    pipeline.stop();
    assert!(
        engine
            .snapshot(window.target(), 480, None)
            .unwrap()
            .is_none()
    );
}

/// Stop, suspend and the warm encoder in every order and at every moment: no callback after the
/// stop, no failure.
#[test]
#[ignore = "needs a graphics card"]
fn a_pipeline_can_be_stopped_at_any_moment() {
    let engine = VideoEngine::new();
    let mut worst = Duration::ZERO;
    for n in 0..40u64 {
        let closed = Arc::new(AtomicBool::new(false));
        let late = Arc::new(AtomicBool::new(false));
        let log = Log::default();
        let (sink, was_closed, was_late) =
            (Arc::clone(&log), Arc::clone(&closed), Arc::clone(&late));
        let pipeline = engine
            .start(spec(None), move |event| {
                if was_closed.load(SeqCst) {
                    was_late.store(true, SeqCst);
                }
                sink.lock().push((Instant::now(), event));
            })
            .unwrap();
        if n % 3 == 0 {
            engine.release_idle(Duration::ZERO);
        }
        pause(n * 37 % 450);
        if n % 4 == 1 {
            let mut video = spec(None).video;
            (video.max_width, video.max_height) = (640, 360);
            pipeline.configure(video);
        }
        if n % 4 == 2 {
            pipeline.suspend(Duration::ZERO);
        }
        if n % 8 == 2 {
            pipeline.resume();
        }
        let since = Instant::now();
        pipeline.stop();
        closed.store(true, SeqCst);
        worst = worst.max(since.elapsed());
        pause(20);
        assert!(!late.load(SeqCst), "{n}");
        assert!(failure(&log).is_none(), "{n}");
    }
    println!("longest stop {worst:?}");
    assert!(engine.release_idle(Duration::from_secs(3)));
    assert!(!engine.holds_anything());
}

/// Somebody starts right after waking the computer, before the card is ready. Takes 35 seconds.
#[test]
#[ignore = "needs a graphics card"]
fn a_card_that_fails_at_the_start_gets_another_chance() {
    let engine = VideoEngine::new();
    engine.faults().card_gone.store(true, SeqCst);
    let (pipeline, log) = start(&engine, spec(None));
    assert_eq!(started(&log), [false]);
    engine.faults().card_gone.store(false, SeqCst);
    let since = Instant::now();
    assert!(within(45_000, || started(&log).last() == Some(&true)));
    println!("hardware after {:?}", since.elapsed());
    assert!(failure(&log).is_none());
    pipeline.stop();
}

/// A pipeline that is stopped before it opened its encoder leaves the warm one to the next.
#[test]
#[ignore = "needs a graphics card"]
fn a_pipeline_that_never_sent_passes_the_warm_encoder_on() {
    let engine = VideoEngine::new();
    let (pipeline, _) = start(&engine, spec(None));
    pipeline.stop();
    let opens = engine.faults().opens.load(SeqCst);
    let pipeline = engine.start(spec(None), |_| {}).unwrap();
    pipeline.set_held(true);
    pause(300);
    pipeline.stop();
    assert!(engine.holds_anything());
    let (pipeline, log) = start(&engine, spec(None));
    assert_eq!(started(&log), [true]);
    // Reworking counts as an opening; a new one would count once more for each attempt.
    assert_eq!(engine.faults().opens.load(SeqCst) - opens, 1);
    pipeline.stop();
    assert!(engine.holds_anything());
    pause(11_000);
    assert!(!engine.holds_anything());
}
