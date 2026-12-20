//! Records a screen or window to a file and prints what it cost.
//!
//! record OUT [options]         OUT ends in .h264 (Annex B) or .flv (AVCC plus avcC record)
//!   --window HWND              default: the main screen
//!   --to-window HWND@S         switch to another window after S seconds
//!   --seconds N                default 10
//!   --fps N                    default 30
//!   --max WxH                  default 1920x1080
//!   --kbps N                   default 8000
//!   --underscan P              default 0
//!   --pacing constant|live     default constant
//!   --profile baseline|main|high
//!   --rate steady|peak         default peak
//!   --key-interval S           default 2; 0 sends key frames only on request
//!   --encoder NAME|software    default: the best one
//!   --key-at S,S,...           ask for key frames
//!   --kbps-at S:N,S:N,...      change the bitrate
//!   --fps-at S:N               change the frame rate
//!   --pause-at S-S             freeze the picture in between
//!   --settle S                 show the memory S seconds after the end, when drivers have let go
//!   --cycles N                 start and stop N times, and print memory and handles each time
//!   --gap S                    pause between the cycles, default 0.2
//!   --suspend-at S-S           release everything in between, as for standby

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use farscreen_video::{
    AccessUnit, CaptureTarget, EncoderChoice, Pacing, Pipeline, PipelineSpec, Profile, RateControl,
    Timestamp, VideoEngine, VideoEvent, VideoParams,
};
use windows::Win32::Foundation::{FILETIME, POINT};
use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTOPRIMARY, MonitorFromPoint};
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX2};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetProcessHandleCount, GetProcessTimes,
};

struct Options {
    out: String,
    to_window: Option<(f64, isize)>,
    seconds: f64,
    cycles: u32,
    gap: f64,
    settle: f64,
    /// When to do what, in order.
    actions: Vec<(f64, Action)>,
}

#[derive(Clone, Copy)]
enum Action {
    KeyFrame,
    Kbps(u32),
    Fps(u32),
    Pause(bool),
    Window(isize),
    Suspend,
    Resume,
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_max_level(if std::env::var_os("VERBOSE").is_some() {
            tracing::Level::DEBUG
        } else {
            tracing::Level::INFO
        })
        .with_writer(std::io::stderr)
        .init();
    let (options, spec) = parse()?;
    println!("idle: {}", usage()?);
    let engine = VideoEngine::new();
    for cycle in 1..=options.cycles {
        let summary = record(&engine, &options, &spec)?;
        // Also gives the driver a moment to let go.
        std::thread::sleep(Duration::from_secs_f64(options.gap));
        if options.cycles > 1 {
            println!("cycle {cycle:2}: {summary}; after stop {}", usage()?);
        } else {
            println!("after stop: {}", usage()?);
        }
    }
    if options.settle > 0.0 {
        std::thread::sleep(Duration::from_secs_f64(options.settle));
        println!("{} s later: {}", options.settle, usage()?);
    }
    Ok(())
}

fn record(engine: &VideoEngine, options: &Options, spec: &PipelineSpec) -> anyhow::Result<String> {
    let log = Arc::new(Mutex::new(Log::create(&options.out)?));
    let opened = Timestamp::now();
    let cpu_before = cpu_time()?;
    let pipeline = {
        let log = Arc::clone(&log);
        engine.start(spec.clone(), move |event| {
            let mut log = log.lock().unwrap();
            match event {
                VideoEvent::Frame(unit) => log.add(&unit),
                other => log.notes.push(format!(
                    "{:.2} s: {other:?}",
                    Timestamp::now().since(opened).as_secs_f64()
                )),
            }
        })?
    };
    let start = Instant::now();
    let mut video = spec.video;
    for (at, action) in &options.actions {
        wait_until(start, *at);
        act(&pipeline, &mut video, *action);
    }
    wait_until(start, options.seconds);
    let stats = pipeline.stats();
    let running = usage()?;
    let cpu = cpu_time()? - cpu_before;
    let wall = start.elapsed().as_secs_f64();
    let stopping = Instant::now();
    pipeline.stop();
    let stopped = stopping.elapsed().as_millis();

    let mut log = log.lock().unwrap();
    log.out.flush()?;
    if options.cycles > 1 {
        let first = log.frames.first().context("nothing was recorded")?;
        let first = first.encoded.since(opened).as_millis();
        let count = log.frames.len();
        return Ok(format!(
            "{count} frames, first after {first} ms, stopped in {stopped} ms"
        ));
    }
    for note in &log.notes {
        println!("{note}");
    }
    log.report(options, opened)?;
    println!("stats: {stats:?}, stopped in {stopped} ms");
    println!(
        "cpu: {:.2} s in {wall:.1} s = {:.1}% of one core",
        cpu.as_secs_f64(),
        cpu.as_secs_f64() / wall * 100.0
    );
    println!("running: {running}");
    Ok(String::new())
}

fn wait_until(start: Instant, seconds: f64) {
    std::thread::sleep(Duration::from_secs_f64(seconds).saturating_sub(start.elapsed()));
}

fn act(pipeline: &Pipeline, video: &mut VideoParams, action: Action) {
    match action {
        Action::KeyFrame => pipeline.request_key_frame(),
        Action::Kbps(kbps) => {
            video.bitrate_kbps = kbps;
            pipeline.configure(*video);
        }
        Action::Fps(fps) => {
            video.fps = fps;
            pipeline.configure(*video);
        }
        Action::Pause(paused) => pipeline.set_paused(paused),
        Action::Window(window) => pipeline.set_source(Some(CaptureTarget::Window(window).into())),
        Action::Suspend => {
            let start = Instant::now();
            let done = pipeline.suspend(Duration::from_secs(2));
            println!("suspended: {done} after {:?}", start.elapsed());
        }
        Action::Resume => pipeline.resume(),
    }
}

struct Frame {
    time: Timestamp,
    picture_time: Timestamp,
    encoded: Timestamp,
    key: bool,
    repeated: bool,
    bytes: usize,
}

struct Log {
    out: BufWriter<File>,
    flv: bool,
    codec: String,
    config: Option<Arc<farscreen_video::StreamConfig>>,
    notes: Vec<String>,
    frames: Vec<Frame>,
}

impl Log {
    fn create(path: &str) -> anyhow::Result<Self> {
        let flv = match Path::new(path).extension().and_then(|ext| ext.to_str()) {
            Some("flv") => true,
            Some("h264") => false,
            // Also keeps a mistyped option from becoming a recording of the screen.
            _ => bail!("the output has to end in .h264 or .flv"),
        };
        let mut out = BufWriter::new(File::create(path)?);
        if flv {
            out.write_all(b"FLV\x01\x01\0\0\0\x09\0\0\0\0")?;
        }
        Ok(Self {
            out,
            flv,
            codec: String::new(),
            config: None,
            notes: Vec::new(),
            frames: Vec::new(),
        })
    }

    fn add(&mut self, unit: &AccessUnit) {
        let first = self.frames.first().map_or(unit.time, |frame| frame.time);
        let ms = unit.time.since(first).as_millis() as u32;
        if let Some(config) = &unit.config
            && self.config.as_ref() != Some(config)
        {
            self.notes.push(format!(
                "frame {}: {} {:?}",
                self.frames.len(),
                config.codec(),
                config.info
            ));
            if self.flv {
                self.tag(ms, 0x17, 0, &config.avcc);
            }
            self.codec = config.codec();
            self.config = Some(Arc::clone(config));
        }
        if self.flv {
            let kind = if unit.key { 0x17 } else { 0x27 };
            self.tag(ms, kind, 1, &unit.avcc());
        } else {
            self.out.write_all(unit.annex_b()).unwrap();
        }
        self.frames.push(Frame {
            time: unit.time,
            picture_time: unit.picture_time,
            encoded: unit.encoded,
            key: unit.key,
            repeated: unit.repeated,
            bytes: unit.annex_b().len(),
        });
    }

    fn tag(&mut self, ms: u32, kind: u8, packet: u8, data: &[u8]) {
        let length = data.len() as u32 + 5;
        let mut head = vec![9];
        head.extend(&length.to_be_bytes()[1..]);
        head.extend(&ms.to_be_bytes()[1..]);
        head.extend([ms.to_be_bytes()[0], 0, 0, 0, kind, packet, 0, 0, 0]);
        self.out.write_all(&head).unwrap();
        self.out.write_all(data).unwrap();
        self.out.write_all(&(length + 11).to_be_bytes()).unwrap();
    }

    fn report(&self, options: &Options, opened: Timestamp) -> anyhow::Result<()> {
        let frames = &self.frames;
        let (Some(first), Some(last)) = (frames.first(), frames.last()) else {
            bail!("nothing was recorded");
        };
        let span = last.time.since(first.time).as_secs_f64();
        let fresh: Vec<&Frame> = frames.iter().filter(|frame| !frame.repeated).collect();
        println!(
            "{} frames ({} repeats) in {span:.2} s = {:.2} fps, first after {:.0} ms",
            frames.len(),
            frames.len() - fresh.len(),
            (frames.len() - 1) as f64 / span,
            first.encoded.since(opened).as_secs_f64() * 1000.0
        );
        let bytes: usize = frames.iter().map(|frame| frame.bytes).sum();
        println!("bitrate: {:.0} kbit/s", bytes as f64 * 8.0 / span / 1000.0);
        let ms = |later: Timestamp, earlier: Timestamp| later.since(earlier).as_secs_f64() * 1000.0;
        // The first picture waits for the encoder to open, which is start-up time, not latency.
        let steady = || fresh.iter().skip(1);
        print_spread(
            "captured to encoded (new pictures)",
            steady().map(|f| ms(f.encoded, f.picture_time)).collect(),
        );
        print_spread(
            "drawn to sent (new pictures)",
            steady().map(|f| ms(f.time, f.picture_time)).collect(),
        );
        print_spread(
            "sent to encoded (all)",
            frames
                .iter()
                .skip(1)
                .map(|f| ms(f.encoded, f.time))
                .collect(),
        );
        print_spread(
            "time between pictures",
            frames
                .windows(2)
                .map(|pair| ms(pair[1].time, pair[0].time))
                .collect(),
        );
        let keys: Vec<String> = frames
            .iter()
            .filter(|frame| frame.key)
            .map(|frame| {
                let at = frame.time.since(opened).as_secs_f64();
                format!("{at:.2}s/{}k", frame.bytes / 1024)
            })
            .collect();
        println!("key frames: {}", keys.join(" "));
        if options
            .actions
            .iter()
            .any(|(_, action)| matches!(action, Action::Kbps(_)))
        {
            let mut seconds = vec![0usize; span as usize + 1];
            for frame in frames {
                seconds[frame.time.since(first.time).as_secs() as usize] += frame.bytes;
            }
            let rates: Vec<usize> = seconds.iter().map(|bytes| bytes * 8 / 1000).collect();
            println!("kbit/s per second: {rates:?}");
        }
        Ok(())
    }
}

fn print_spread(what: &str, mut values: Vec<f64>) {
    if values.is_empty() {
        return;
    }
    values.sort_by(f64::total_cmp);
    let at = |share: f64| values[((values.len() - 1) as f64 * share).round() as usize];
    println!(
        "{what}: p5 {:.1} ms, p50 {:.1} ms, p95 {:.1} ms, p99 {:.1} ms, max {:.1} ms",
        at(0.05),
        at(0.5),
        at(0.95),
        at(0.99),
        at(1.0)
    );
}

fn cpu_time() -> anyhow::Result<Duration> {
    let mut times = [FILETIME::default(); 4];
    let [created, exited, kernel, user] = &mut times;
    unsafe { GetProcessTimes(GetCurrentProcess(), created, exited, kernel, user) }?;
    let ticks =
        |time: &FILETIME| u64::from(time.dwHighDateTime) << 32 | u64::from(time.dwLowDateTime);
    Ok(Duration::from_nanos(
        (ticks(&times[2]) + ticks(&times[3])) * 100,
    ))
}

fn usage() -> anyhow::Result<String> {
    let mut memory = PROCESS_MEMORY_COUNTERS_EX2::default();
    let size = size_of_val(&memory) as u32;
    let mut handles = 0;
    unsafe {
        GetProcessMemoryInfo(GetCurrentProcess(), (&raw mut memory).cast(), size)?;
        GetProcessHandleCount(GetCurrentProcess(), &mut handles)?;
    }
    let mb = |bytes: usize| bytes as f64 / 1048576.0;
    Ok(format!(
        "private working set {:.1} MB, private bytes {:.1} MB, {handles} handles",
        mb(memory.PrivateWorkingSetSize),
        mb(memory.PrivateUsage)
    ))
}

fn parse() -> anyhow::Result<(Options, PipelineSpec)> {
    let mut args = std::env::args().skip(1);
    let mut options = Options {
        out: args.next().context("where to? see the top of record.rs")?,
        to_window: None,
        seconds: 10.0,
        cycles: 1,
        gap: 0.2,
        settle: 0.0,
        actions: Vec::new(),
    };
    let monitor = unsafe { MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY) };
    let mut spec = PipelineSpec {
        source: Some(CaptureTarget::Monitor(monitor.0 as isize).into()),
        video: VideoParams {
            max_width: 1920,
            max_height: 1080,
            fps: 30,
            bitrate_kbps: 8000,
            underscan_percent: 0.0,
        },
        pacing: Pacing::Constant,
        profile: Profile::High,
        rate_control: RateControl::PeakLimited,
        key_frame_interval: Some(Duration::from_secs(2)),
        encoder: EncoderChoice::Auto,
    };
    while let Some(name) = args.next() {
        let value = args.next().context("every option takes a value")?;
        let mut timed = |make: fn(u32) -> Action| -> anyhow::Result<()> {
            for item in value.split(',') {
                let (at, number) = item.split_once(':').context("looks like SECONDS:VALUE")?;
                options.actions.push((at.parse()?, make(number.parse()?)));
            }
            Ok(())
        };
        match name.as_str() {
            "--window" => spec.source = Some(CaptureTarget::Window(value.trim().parse()?).into()),
            "--to-window" => {
                let (window, at) = value.split_once('@').context("looks like HWND@SECONDS")?;
                options.to_window = Some((at.parse()?, window.parse()?));
            }
            "--seconds" => options.seconds = value.parse()?,
            "--fps" => spec.video.fps = value.parse()?,
            "--max" => {
                let (width, height) = value.split_once('x').context("looks like 1920x1080")?;
                spec.video.max_width = width.parse()?;
                spec.video.max_height = height.parse()?;
            }
            "--kbps" => spec.video.bitrate_kbps = value.parse()?,
            "--underscan" => spec.video.underscan_percent = value.parse()?,
            "--pacing" => {
                spec.pacing = match value.as_str() {
                    "constant" => Pacing::Constant,
                    "live" => Pacing::Live,
                    _ => bail!("no such pacing"),
                }
            }
            "--profile" => {
                spec.profile = match value.as_str() {
                    "baseline" => Profile::ConstrainedBaseline,
                    "main" => Profile::Main,
                    "high" => Profile::High,
                    _ => bail!("no such profile"),
                }
            }
            "--rate" => {
                spec.rate_control = match value.as_str() {
                    "steady" => RateControl::Steady,
                    "peak" => RateControl::PeakLimited,
                    _ => bail!("no such rate control"),
                }
            }
            "--key-interval" => {
                let seconds: f64 = value.parse()?;
                spec.key_frame_interval = (seconds > 0.0).then(|| Duration::from_secs_f64(seconds));
            }
            "--encoder" if value == "software" => spec.encoder = EncoderChoice::Software,
            "--encoder" => spec.encoder = EncoderChoice::Named(value),
            "--key-at" => {
                for at in value.split(',') {
                    options.actions.push((at.parse()?, Action::KeyFrame));
                }
            }
            "--kbps-at" => timed(Action::Kbps)?,
            "--fps-at" => timed(Action::Fps)?,
            "--pause-at" => {
                let (from, to) = value.split_once('-').context("looks like 2-4")?;
                options.actions.push((from.parse()?, Action::Pause(true)));
                options.actions.push((to.parse()?, Action::Pause(false)));
            }
            "--suspend-at" => {
                let (from, to) = value.split_once('-').context("looks like 2-4")?;
                options.actions.push((from.parse()?, Action::Suspend));
                options.actions.push((to.parse()?, Action::Resume));
            }
            "--gap" => options.gap = value.parse()?,
            "--settle" => options.settle = value.parse()?,
            "--cycles" => options.cycles = value.parse()?,
            _ => bail!("unknown option {name}"),
        }
    }
    if let Some((at, window)) = options.to_window {
        options.actions.push((at, Action::Window(window)));
    }
    options.actions.sort_by(|a, b| a.0.total_cmp(&b.0));
    Ok((options, spec))
}
