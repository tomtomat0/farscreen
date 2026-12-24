//! The engine on a Linux desktop: what it captures is looked at, what it hears is listened to.
//! The tests open windows, play a tone and start ffmpeg, so they want a desktop of their own.
//! From the folder of the workspace:
//!
//!   crates/engine/tests/desktop.sh cargo test -p farscreen-engine -- --ignored --test-threads 1
//!
//! `linux::` in front of the `--` leaves out the slower tests of `real.rs`.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use farscreen_core::testing::{TempFolder, drain};
use farscreen_core::{
    AudioParams, EncodedPicture, EngineClient, EngineInput, EventStream, FileInput, MediaPacket,
    Opened, PcmBlock, PcmTarget, PcmWriter, PipelineEvent, PipelineOutput, PipelineSpec,
    PlayerAction, PlayerStatus, VideoWriter,
};
use farscreen_model::{ErrorCode, PlaybackState};
use farscreen_video::CaptureTarget;
use farscreen_video::sources::SourceInfo;
use parking_lot::Mutex;
use tokio::sync::mpsc;

use super::real::{engine, packets, sleep, start, video};
use window::{Moving, Window};

const FFMPEG: &str = "/usr/bin/ffmpeg";
const TONE: f64 = 1000.0;

pub(super) mod window {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use x11rb::connection::Connection;
    use x11rb::protocol::Event;
    use x11rb::protocol::xproto::{
        AtomEnum, ChangeGCAux, ConfigureWindowAux, ConnectionExt as _, CreateGCAux,
        CreateWindowAux, EventMask, MapState, PropMode, Rectangle, WindowClass,
    };
    use x11rb::rust_connection::RustConnection;
    use x11rb::wrapper::ConnectionExt as _;

    /// A window of this process, filled with one colour. Like most programs it draws itself when
    /// the server asks for it.
    pub struct Window {
        conn: RustConnection,
        id: u32,
        gc: u32,
        size: (u16, u16),
    }

    impl Window {
        pub fn show() -> Self {
            Self::open(20, 20, 64, 48, 0x40_80_c0)
        }

        pub fn open(x: i16, y: i16, width: u16, height: u16, color: u32) -> Self {
            let (conn, screen) = RustConnection::connect(None).expect("an X server");
            let screen = &conn.setup().roots[screen];
            let (root, depth, visual) = (screen.root, screen.root_depth, screen.root_visual);
            let (id, gc) = (conn.generate_id().unwrap(), conn.generate_id().unwrap());
            let values = CreateWindowAux::new()
                .background_pixel(color)
                .event_mask(EventMask::EXPOSURE);
            let kind = WindowClass::INPUT_OUTPUT;
            conn.create_window(
                depth, id, root, x, y, width, height, 0, kind, visual, &values,
            )
            .unwrap();
            let text = AtomEnum::STRING;
            conn.change_property8(
                PropMode::REPLACE,
                id,
                AtomEnum::WM_NAME,
                text,
                b"Farscreen test",
            )
            .unwrap();
            let pid = conn.intern_atom(false, b"_NET_WM_PID").unwrap();
            let pid = pid.reply().unwrap().atom;
            let own = [std::process::id()];
            conn.change_property32(PropMode::REPLACE, id, pid, AtomEnum::CARDINAL, &own)
                .unwrap();
            conn.create_gc(gc, id, &CreateGCAux::new()).unwrap();
            conn.map_window(id).unwrap();
            let size = (width, height);
            let window = Self { conn, id, gc, size };
            window.wait_until_shown();
            window
        }

        pub fn handle(&self) -> isize {
            self.id as isize
        }

        pub fn source(&self) -> String {
            format!("window:{}", self.id)
        }

        pub fn visible(&self) -> bool {
            let attributes = self.conn.get_window_attributes(self.id).unwrap();
            attributes.reply().unwrap().map_state == MapState::VIEWABLE
        }

        pub fn wait_until_shown(&self) {
            let limit = Instant::now() + Duration::from_secs(5);
            while !self.visible() {
                assert!(Instant::now() < limit, "the window does not show");
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        pub fn fill(&self, color: u32) {
            let values = ChangeGCAux::new().foreground(color);
            self.conn.change_gc(self.gc, &values).unwrap();
            let all = Rectangle {
                x: 0,
                y: 0,
                width: self.size.0,
                height: self.size.1,
            };
            self.conn
                .poly_fill_rectangle(self.id, self.gc, &[all])
                .unwrap();
            self.conn.get_input_focus().unwrap().reply().unwrap();
        }

        /// What is new shows the colour with which the window was opened.
        pub fn resize(&mut self, width: u16, height: u16) {
            self.size = (width, height);
            let size = ConfigureWindowAux::new()
                .width(u32::from(width))
                .height(u32::from(height));
            self.conn.configure_window(self.id, &size).unwrap();
            self.conn.get_input_focus().unwrap().reply().unwrap();
        }

        /// How often the window was asked to draw itself since the last call.
        pub fn repaints(&self) -> usize {
            self.conn.get_input_focus().unwrap().reply().unwrap();
            let events = std::iter::from_fn(|| self.conn.poll_for_event().unwrap());
            events.filter(|e| matches!(e, Event::Expose(_))).count()
        }
    }

    /// A window that changes twenty times a second, from dark to light and back.
    pub struct Moving {
        pub window: Arc<Window>,
        stop: Arc<AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl Moving {
        pub fn start() -> Self {
            let window = Arc::new(Window::open(100, 100, 640, 360, 0));
            let stop = Arc::new(AtomicBool::new(false));
            let (drawn, ended) = (window.clone(), stop.clone());
            let thread = std::thread::spawn(move || {
                for n in 0u32.. {
                    if ended.load(Ordering::Relaxed) {
                        break;
                    }
                    let light = (n % 16) * 15;
                    drawn.fill(light << 16 | light << 8 | light);
                    std::thread::sleep(Duration::from_millis(50));
                }
            });
            Self {
                window,
                stop,
                thread: Some(thread),
            }
        }
    }

    impl Drop for Moving {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            let _ = self.thread.take().unwrap().join();
        }
    }
}

/// Runs ffmpeg on `input` and returns what it writes.
fn ffmpeg(arguments: &str, input: Vec<u8>) -> Vec<u8> {
    let mut child = Command::new(FFMPEG)
        .args(["-hide_banner", "-loglevel", "error"])
        .args(arguments.split_whitespace())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("ffmpeg");
    let mut pipe = child.stdin.take().unwrap();
    let writer = std::thread::spawn(move || {
        let _ = pipe.write_all(&input);
    });
    let mut out = Vec::new();
    child.stdout.take().unwrap().read_to_end(&mut out).unwrap();
    writer.join().unwrap();
    assert!(child.wait().unwrap().success(), "ffmpeg {arguments}");
    out
}

/// The option that has ffmpeg write each picture once, whatever its time. The ffmpeg 4 of Ubuntu
/// 22.04 has only the old name.
fn every_picture() -> &'static str {
    let help = Command::new("ffmpeg").args(["-h", "full"]).output();
    let help = help.expect("ffmpeg").stdout;
    let new = String::from_utf8_lossy(&help).contains("-fps_mode");
    if new { "-fps_mode" } else { "-vsync" }
}

/// The lightness of every picture of a stream.
pub(super) fn lightness(h264: Vec<u8>) -> Vec<u8> {
    let every = every_picture();
    let arguments = format!(
        "-f h264 -i pipe:0 -vf scale=1:1:flags=area -pix_fmt gray {every} passthrough -f rawvideo pipe:1"
    );
    ffmpeg(&arguments, h264)
}

/// What of a tone arrived in stereo samples.
struct Pitch {
    /// Swings a second, from the usual distance between two of them. Counting all of them would also
    /// count the faint noise that AAC puts into a gap.
    hz: f64,
    /// The share of the time between its first and its last sound in which nothing was heard.
    missing: f64,
}

fn pitch(samples: &[i16]) -> Pitch {
    let left: Vec<i16> = samples.iter().step_by(2).copied().collect();
    let loud = |s: &i16| s.unsigned_abs() > 1000;
    let (Some(first), Some(last)) = (left.iter().position(loud), left.iter().rposition(loud))
    else {
        return Pitch {
            hz: 0.0,
            missing: 1.0,
        };
    };
    let heard = &left[first..=last];
    // Where it rises again after it was clearly below zero.
    let (mut below, mut rises) = (false, Vec::new());
    for (at, sample) in heard.iter().enumerate() {
        if *sample < -1000 {
            below = true;
        } else if *sample > 1000 && below {
            below = false;
            rises.push(at);
        }
    }
    let mut periods: Vec<usize> = rises.windows(2).map(|w| w[1] - w[0]).collect();
    periods.sort_unstable();
    // The mean of the middle half: a single period is a whole number of samples.
    let middle = &periods[periods.len() / 4..periods.len() - periods.len() / 4];
    let period = middle.iter().sum::<usize>() as f64 / middle.len().max(1) as f64;
    // In 2 ms the tone swings twice.
    let parts = heard.chunks(96);
    let (all, silent) = (parts.len(), parts.filter(|part| !part.iter().any(loud)));
    Pitch {
        hz: if period > 0.0 { 48_000.0 / period } else { 0.0 },
        missing: silent.count() as f64 / all as f64,
    }
}

/// The PipeWire 0.3 of Ubuntu 22.04 interrupts a sound now and then.
fn server_interrupts() -> bool {
    let info = Command::new("pactl")
        .arg("info")
        .env("LC_ALL", "C")
        .output();
    String::from_utf8_lossy(&info.expect("pactl").stdout).contains("on PipeWire 0.")
}

fn assert_tone(what: &str, samples: &[i16]) {
    let Pitch { hz, missing } = pitch(samples);
    println!(
        "{what}: {hz:.0} Hz in {} frames, {:.1}% missing",
        samples.len() / 2,
        missing * 100.0
    );
    assert!((hz - TONE).abs() < 20.0, "{what}: {hz} Hz");
    let allowed = if server_interrupts() { 0.1 } else { 0.02 };
    assert!(missing <= allowed, "{what}: {missing} is missing");
}

/// A gap does not change the pitch, and does not go unnoticed.
#[test]
fn a_gap_in_a_tone_is_told_from_another_pitch() {
    let tone = |hz: f64, gap: std::ops::Range<usize>| -> Vec<i16> {
        let at = |n: usize| (n as f64 * hz * std::f64::consts::TAU / 48_000.0).sin();
        // In the gap, noise that changes its sign with every sample.
        let faint = |n: usize| if n.is_multiple_of(2) { 90 } else { -90 };
        (0..48_000)
            .map(|n| match gap.contains(&n) {
                true => faint(n),
                false => (at(n) * 20_000.0) as i16,
            })
            .flat_map(|sample| [sample, sample])
            .collect()
    };
    let whole = pitch(&tone(TONE, 0..0));
    assert!((whole.hz - TONE).abs() < 2.0 && whole.missing == 0.0);
    let broken = pitch(&tone(TONE, 20_000..22_400));
    assert!((broken.hz - TONE).abs() < 2.0, "{}", broken.hz);
    assert!((0.04..0.06).contains(&broken.missing), "{}", broken.missing);
    let faster = pitch(&tone(TONE * 1.04, 0..0));
    assert!((faster.hz - TONE * 1.04).abs() < 4.0, "{}", faster.hz);
    assert_eq!(pitch(&[0; 960]).hz, 0.0);
}

/// A tone in the default output, heard by nobody.
struct Tone(Child);

impl Tone {
    fn play(folder: &Path) -> Self {
        let path = folder.join("tone.wav");
        let make =
            format!("-f lavfi -i sine=f={TONE}:r=48000:d=30 -af volume=6 -ac 2 -f wav pipe:1");
        // ffmpeg cannot know the length of what it writes into a pipe.
        let mut file = ffmpeg(&make, Vec::new());
        let size = file.len() as u32;
        file[4..8].copy_from_slice(&(size - 8).to_le_bytes());
        let data = file.windows(4).position(|w| w == b"data").unwrap() + 4;
        file[data..data + 4].copy_from_slice(&(size - data as u32 - 4).to_le_bytes());
        std::fs::write(&path, file).unwrap();
        Self(Command::new("paplay").arg(path).spawn().expect("paplay"))
    }
}

impl Drop for Tone {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[derive(Clone, Default)]
struct Heard(Arc<Mutex<Vec<i16>>>);

impl PcmWriter for Heard {
    fn write(&mut self, block: PcmBlock) {
        self.0.lock().extend_from_slice(&block.samples);
    }

    fn flush(&mut self) {}
}

impl Heard {
    fn target(&self) -> PcmTarget {
        PcmTarget {
            sample_rate: 48_000,
            block_frames: 480,
            writer: Box::new(self.clone()),
        }
    }

    fn take(&self) -> Vec<i16> {
        std::mem::take(&mut self.0.lock())
    }
}

#[derive(Clone, Default)]
struct Shown(Arc<Mutex<Vec<u8>>>);

impl VideoWriter for Shown {
    fn write(&mut self, picture: EncodedPicture) {
        self.0.lock().extend_from_slice(&picture.annex_b);
    }
}

fn sound_params() -> Option<AudioParams> {
    Some(AudioParams {
        bitrate_kbps: 128,
        mute_local: false,
    })
}

/// Pictures as one stream, and sound as a file with ADTS headers.
pub(super) fn collect(
    from: &mut mpsc::Receiver<MediaPacket>,
) -> (Vec<u8>, Vec<u8>, Vec<EncodedPicture>) {
    let (mut video, mut sound, mut pictures) = (Vec::new(), Vec::new(), Vec::new());
    while let Ok(packet) = from.try_recv() {
        match packet {
            MediaPacket::Picture(picture) => {
                video.extend_from_slice(&picture.annex_b);
                pictures.push(picture);
            }
            MediaPacket::Sound(frame) => {
                let size = frame.data.len() + 7;
                // LC, 48 kHz, stereo.
                sound.extend([0xff, 0xf1, 0x4c, 0x80 | (size >> 11) as u8]);
                sound.extend([(size >> 3) as u8, (size << 5) as u8 | 0x1f, 0xfc]);
                sound.extend_from_slice(&frame.data);
            }
        }
    }
    (video, sound, pictures)
}

/// Differences between neighbours of more than a little noise.
fn changes(values: &[u8]) -> usize {
    let changed = values.windows(2).filter(|w| w[0].abs_diff(w[1]) > 4);
    changed.count()
}

/// The way of a Chromecast: a moving window and the sound of the computer in packets, decoded by
/// another program.
#[tokio::test(flavor = "local")]
#[ignore = "needs a desktop, see the top of this file"]
async fn a_moving_window_and_a_tone_arrive_in_packets() {
    let folder = TempFolder::new();
    let _tone = Tone::play(folder.path());
    let moving = Moving::start();
    let engine = engine();
    let (mut spec, mut from) = packets(&moving.window.source());
    spec.input = EngineInput::Desktop {
        source_id: moving.window.source(),
        audio: true,
    };
    spec.audio = sound_params();
    let (opened, took) = start(&engine, spec).await;
    sleep(3000).await;
    let (h264, adts, pictures) = collect(&mut from);
    let keys = pictures.iter().filter(|picture| picture.key).count();
    let times: Vec<_> = pictures.iter().map(|picture| picture.captured).collect();
    let light = lightness(h264);
    println!(
        "started in {took:?}; 3 s: {} pictures, {keys} key, {} decoded with {} changes",
        pictures.len(),
        light.len(),
        changes(&light)
    );
    assert!(pictures[0].key && keys >= 3);
    assert!(pictures.len() >= 75, "{} pictures", pictures.len());
    assert!(times.is_sorted());
    assert_eq!(light.len(), pictures.len());
    assert!(changes(&light) >= 45, "{} changes", changes(&light));
    let config = &pictures[0].config;
    assert_eq!((config.width, config.height), (640, 360));

    let pcm = ffmpeg("-f aac -i pipe:0 -f s16le pipe:1", adts);
    let pcm: Vec<i16> = (pcm.as_chunks::<2>().0.iter())
        .map(|bytes| i16::from_le_bytes(*bytes))
        .collect();
    assert_tone("packets", &pcm);
    drop(opened);
    engine.stop_all().await;
}

/// The way of an Apple TV: one pipeline for the picture and the sound.
#[tokio::test(flavor = "local")]
#[ignore = "needs a desktop, see the top of this file"]
async fn a_mirror_shows_the_window_and_plays_the_tone() {
    let folder = TempFolder::new();
    let _tone = Tone::play(folder.path());
    let moving = Moving::start();
    let engine = engine();
    let (shown, heard, alone) = (Shown::default(), Heard::default(), Heard::default());
    let spec = PipelineSpec {
        paused: false,
        input: EngineInput::Desktop {
            source_id: moving.window.source(),
            audio: true,
        },
        video: Some(video()),
        audio: sound_params(),
        output: PipelineOutput::Mirror {
            video: Box::new(shown.clone()),
            sound: Some(heard.target()),
            key_frame_every: Duration::from_secs(10),
        },
    };
    let (mut mirror, took) = start(&engine, spec).await;
    let events = drain(&mut mirror.events);
    println!("started in {took:?}: {events:?}");
    let with_sound = |e: &PipelineEvent| matches!(e, PipelineEvent::Running { sound: true, .. });
    assert!(events.iter().any(with_sound));
    // A speaker beside it hears the same.
    let spec = PipelineSpec {
        paused: false,
        input: EngineInput::Audio,
        video: None,
        audio: None,
        output: PipelineOutput::Pcm(alone.target()),
    };
    let (speaker, _) = start(&engine, spec).await;
    sleep(2500).await;
    let light = lightness(std::mem::take(&mut shown.0.lock()));
    println!("{} pictures, {} changes", light.len(), changes(&light));
    assert!(changes(&light) >= 35, "{} changes", changes(&light));
    assert_tone("mirror", &heard.take());
    assert_tone("speaker", &alone.take());
    drop((mirror, speaker));
    engine.stop_all().await;
}

/// A window that closes ends its pipeline as gone, and the engine goes on with the next one.
#[tokio::test(flavor = "local")]
#[ignore = "needs a desktop, see the top of this file"]
async fn a_closed_window_is_gone_and_the_next_one_works() {
    let engine = engine();
    for round in 0..2 {
        let moving = Moving::start();
        let id = moving.window.source();
        let (spec, mut from) = packets(&id);
        let (mut opened, _) = start(&engine, spec).await;
        sleep(500).await;
        assert!(!collect(&mut from).2.is_empty(), "round {round}");
        let closed = Instant::now();
        drop(moving);
        let error = loop {
            assert!(closed.elapsed() < Duration::from_secs(5), "still running");
            let ended = (drain(&mut opened.events).into_iter()).find_map(|event| match event {
                PipelineEvent::Stopped(error) => Some(error.unwrap()),
                _ => None,
            });
            if let Some(error) = ended {
                break error;
            }
            sleep(20).await;
        };
        println!("gone after {:?}: {}", closed.elapsed(), error.message);
        assert_eq!(error.code, ErrorCode::SourceGone);
        // Its id stands for nothing any more.
        let (spec, _from) = packets(&id);
        let error = engine.start(spec).await.err().expect("no such window");
        assert_eq!(error.code, ErrorCode::SourceGone);
    }
    let units = engine.client.inspect(|backend| backend.units()).await;
    assert!(units.unwrap().is_empty());
    engine.stop_all().await;
}

/// Previews follow what a pipeline captures, and cost nothing where none runs.
#[tokio::test(flavor = "local")]
#[ignore = "needs a desktop, see the top of this file"]
async fn previews_follow_a_window_that_is_sent() {
    let engine = engine();
    let moving = Moving::start();
    let still = Window::open(900, 100, 300, 200, 0x20_90_20);
    let ids = [moving.window.source(), still.source()];
    let mut ready = engine.previews().subscribe();
    engine.set_preview_sources(&ids, Duration::from_millis(200), 320);
    sleep(700).await;
    assert!(drain(&mut ready).is_empty(), "nothing is captured yet");
    let (spec, _a) = packets(&ids[0]);
    let first = start(&engine, spec).await;
    let (spec, _b) = packets(&ids[1]);
    let second = start(&engine, spec).await;
    let mut versions = Vec::new();
    for _ in 0..4 {
        sleep(700).await;
        versions.push(ids.each_ref().map(|id| {
            let (jpeg, version) = engine.preview(id).unwrap();
            assert!(jpeg.starts_with(&[0xff, 0xd8]));
            version
        }));
    }
    println!("versions: {versions:?}");
    assert!(versions.windows(2).all(|w| w[0][0] < w[1][0]));
    assert_eq!(
        versions[1][1], versions[3][1],
        "a still window has one picture"
    );
    drop((first, second));
    engine.stop_all().await;
}

fn source_of(window: &Window) -> SourceInfo {
    SourceInfo {
        id: window.source(),
        name: "test".into(),
        target: CaptureTarget::Window(window.handle()),
        display: None,
    }
}

/// Thumbnails are made every few seconds: a program must not notice.
#[test]
#[ignore = "needs a desktop without a compositor, see the top of this file"]
fn thumbnails_make_no_window_draw_itself_again_and_again() {
    use crate::thumbs::grab;
    let free = Window::open(700, 500, 200, 100, 0xff_ff_ff);
    let covered = Window::open(100, 500, 200, 100, 0x80_80_80);
    let _above = Window::open(150, 520, 300, 200, 0);
    free.repaints();
    covered.repaints();
    for _ in 0..3 {
        let jpeg = grab(&source_of(&free)).expect("a thumbnail of a free window");
        assert!(jpeg.starts_with(&[0xff, 0xd8]));
    }
    assert_eq!(free.repaints(), 0);

    let light = |jpeg: &[u8]| {
        ffmpeg(
            "-f mjpeg -i pipe:0 -vf scale=1:1:flags=area -pix_fmt gray -f rawvideo pipe:1",
            jpeg.to_vec(),
        )[0]
    };
    // The whole window, with no trace of what lies above it.
    let jpeg = grab(&source_of(&covered)).expect("a first thumbnail of a covered window");
    let gray = light(&jpeg);
    println!("the covered window is {gray} light");
    assert!((120..=136).contains(&gray), "{gray}");
    assert!(covered.repaints() > 0, "this server needs no such care");
    for _ in 0..3 {
        assert!(grab(&source_of(&covered)).is_none(), "keeps the one it has");
    }
    assert_eq!(covered.repaints(), 0);
}

fn ffmpegs() -> Vec<u32> {
    let own = std::process::id().to_string();
    let processes = std::fs::read_dir("/proc").unwrap().flatten();
    let ids = processes.filter_map(|entry| entry.file_name().to_str()?.parse().ok());
    ids.filter(|id: &u32| {
        // "12 (ffmpeg) S 7 ...": the number after the state is the parent.
        let stat = std::fs::read_to_string(format!("/proc/{id}/stat")).unwrap_or_default();
        stat.contains("(ffmpeg)")
            && (stat.rsplit(')').next()).and_then(|rest| rest.split_whitespace().nth(1))
                == Some(own.as_str())
    })
    .collect()
}

/// Makes a file of six seconds with ffmpeg.
fn film(folder: &TempFolder, name: &str, arguments: &str) -> PathBuf {
    let path = folder.path().join(name);
    let made = Command::new(FFMPEG)
        .args(["-hide_banner", "-loglevel", "error"])
        .args(arguments.split_whitespace())
        .arg(&path)
        .status();
    assert!(made.expect("ffmpeg").success());
    path
}

/// The newest status, once one fulfils `wanted`.
async fn player_until(
    events: &mut EventStream<PipelineEvent>,
    what: &str,
    wanted: impl Fn(&PlayerStatus) -> bool,
) -> PlayerStatus {
    let limit = Instant::now() + Duration::from_secs(10);
    loop {
        for event in drain(events) {
            match event {
                PipelineEvent::Player(status) if wanted(&status) => return status,
                PipelineEvent::Stopped(error) => panic!("{what}: stopped: {error:?}"),
                _ => {}
            }
        }
        assert!(Instant::now() < limit, "{what} did not happen");
        sleep(20).await;
    }
}

/// Play, pause, seek and the end of a file that only ffmpeg reads.
async fn play_through(opened: &mut Opened<dyn farscreen_core::Pipeline, PipelineEvent>) {
    use PlaybackState::*;
    let Opened { handle, events } = opened;
    let at = player_until(events, "waiting", |s| s.state == Paused).await;
    assert_eq!(at.position_sec, 0.0);
    assert!(!ffmpegs().is_empty(), "ffmpeg decodes this");
    handle.player(PlayerAction::Play);
    player_until(events, "playing", |s| s.position_sec > 1.0).await;
    handle.player(PlayerAction::Pause);
    let paused = player_until(events, "a pause", |s| s.state == Paused).await;
    sleep(700).await;
    let moved = drain(events)
        .into_iter()
        .any(|e| matches!(e, PipelineEvent::Player(s) if s.position_sec > paused.position_sec));
    assert!(!moved, "a paused file stands still");
    handle.player(PlayerAction::Seek(4.0));
    let at = player_until(events, "a seek", |s| s.position_sec > 3.5).await;
    assert_eq!((at.state, at.position_sec), (Paused, 4.0));
    handle.player(PlayerAction::Play);
    let began = Instant::now();
    let end = player_until(events, "the end", |s| s.state == Ended).await;
    println!(
        "paused at {paused:?}, two more seconds took {:?}, {end:?}",
        began.elapsed()
    );
    assert!((5.7..6.3).contains(&end.position_sec), "{end:?}");
    assert!((1.5..3.5).contains(&began.elapsed().as_secs_f64()));
    // From the end back to the beginning, as the queue does with "repeat one".
    handle.player(PlayerAction::Seek(0.0));
    handle.player(PlayerAction::Play);
    player_until(events, "playing again", |s| {
        s.state == Playing && s.position_sec < 1.0
    })
    .await;
}

async fn no_ffmpeg_is_left() {
    let limit = Instant::now() + Duration::from_secs(3);
    while !ffmpegs().is_empty() {
        assert!(Instant::now() < limit, "left over: {:?}", ffmpegs());
        sleep(20).await;
    }
}

fn file(path: PathBuf, has_video: bool) -> EngineInput {
    EngineInput::File(FileInput {
        path,
        ffmpeg: Some(FFMPEG.into()),
        has_video,
        start_sec: 0.0,
    })
}

#[tokio::test(flavor = "local")]
#[ignore = "needs ffmpeg and an H.264 encoder"]
async fn a_film_plays_with_ffmpeg() {
    let folder = TempFolder::new();
    // Every second of the film is lighter than the one before. Its last picture is dark again.
    let path = film(
        &folder,
        "film.mkv",
        "-f lavfi -i color=black:s=320x180:r=25:d=6,format=gray,geq=lum=if(eq(N\\,149)\\,100\\,floor(T)*40+20) \
         -f lavfi -i sine=f=1000:r=48000:d=6 -af volume=6 -c:v mpeg4 -q:v 2 -c:a flac",
    );
    let engine = engine();
    let (to, mut from) = mpsc::channel(4096);
    let spec = PipelineSpec {
        paused: false,
        input: file(path, true),
        video: Some(video()),
        audio: sound_params(),
        output: PipelineOutput::Packets {
            to,
            key_frame_every: Duration::from_secs(1),
        },
    };
    let (mut opened, took) = start(&engine, spec).await;
    println!("started in {took:?}");
    play_through(&mut opened).await;
    // The player tells that it plays while its picture is still being encoded. It stops here, so that the
    // picture stays until it has arrived.
    opened.handle.player(PlayerAction::Pause);
    let limit = Instant::now() + Duration::from_secs(5);
    let (mut h264, adts, _) = collect(&mut from);
    let steps = loop {
        let mut steps = lightness(h264.clone());
        steps.dedup_by(|a, b| a.abs_diff(*b) <= 8);
        println!("lightness: {steps:?}");
        if steps.len() >= 6 || Instant::now() > limit {
            break steps;
        }
        sleep(20).await;
        h264.extend(collect(&mut from).0);
    };
    // The first two seconds, then from the fourth on with the last picture, then the beginning again.
    assert_eq!(steps.len(), 6, "{steps:?}");
    assert!(steps[0] < steps[1] && steps[1] + 60 < steps[2] && steps[2] < steps[3]);
    assert!(steps[1] < steps[4] && steps[4] < steps[2]);
    assert!(steps[5].abs_diff(steps[0]) <= 8);
    assert!(adts.len() > 10_000);
    drop(opened);
    engine.stop_all().await;
    no_ffmpeg_is_left().await;
}

#[tokio::test(flavor = "local")]
#[ignore = "needs ffmpeg"]
async fn a_song_plays_with_ffmpeg() {
    let folder = TempFolder::new();
    let song = "-f lavfi -i sine=f=1000:r=44100:d=6 -af volume=6 -ac 2";
    for name in ["song.mp3", "song.flac", "song.wav", "song.m4a"] {
        let path = film(&folder, name, song);
        let engine = engine();
        let heard = Heard::default();
        let spec = PipelineSpec {
            paused: false,
            input: file(path, false),
            video: None,
            audio: None,
            output: PipelineOutput::Pcm(heard.target()),
        };
        let (mut opened, took) = start(&engine, spec).await;
        println!("{name} started in {took:?}");
        if name == "song.mp3" {
            play_through(&mut opened).await;
            heard.take();
        } else {
            opened.handle.player(PlayerAction::Play);
        }
        player_until(&mut opened.events, name, |s| s.position_sec > 0.9).await;
        assert_tone(name, &heard.take());
        // In the middle of the file, the way a session ends.
        drop(opened);
        engine.stop_all().await;
        no_ffmpeg_is_left().await;
    }
}

/// A file that ffmpeg cannot read ends its pipeline with an error, and leaves nothing behind.
#[tokio::test(flavor = "local")]
#[ignore = "needs ffmpeg"]
async fn a_broken_file_is_an_error() {
    let folder = TempFolder::new();
    let path = folder.path().join("broken.mkv");
    std::fs::write(&path, vec![7u8; 100_000]).unwrap();
    let engine = engine();
    let spec = PipelineSpec {
        paused: false,
        input: file(path, false),
        video: None,
        audio: None,
        output: PipelineOutput::Pcm(Heard::default().target()),
    };
    let (mut opened, _) = start(&engine, spec).await;
    opened.handle.player(PlayerAction::Play);
    let status = player_until(&mut opened.events, "an end", |s| {
        s.state == PlaybackState::Error || s.state == PlaybackState::Ended
    })
    .await;
    assert_eq!(status.state, PlaybackState::Error);
    let text = status.error.expect("a reason");
    println!("{text}");
    assert!(!text.contains("Windows"), "{text}");
    drop(opened);

    // One with a picture does not even open.
    let (to, _from) = mpsc::channel(4);
    let spec = PipelineSpec {
        paused: false,
        input: file(folder.path().join("broken.mkv"), true),
        video: Some(video()),
        audio: None,
        output: PipelineOutput::Packets {
            to,
            key_frame_every: Duration::from_secs(1),
        },
    };
    let error = engine.start(spec).await.err().expect("no picture");
    println!("{} ({})", error.message, error.code);
    assert!(!error.message.contains("Windows"), "{}", error.message);
    engine.stop_all().await;
    no_ffmpeg_is_left().await;
}
