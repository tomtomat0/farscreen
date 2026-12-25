//! What the tests ask of Linux, and tests with a real X server and a real decoder. They need a
//! screen of at least 1800x1200 without a window manager, for example
//! `Xvfb :90 -screen 0 1920x1200x24`, and the program ffmpeg.

use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::randr::{ConnectionExt as _, MonitorInfo};
use x11rb::protocol::xproto::{
    AtomEnum, ConfigureWindowAux, ConnectionExt as _, CreateGCAux, CreateWindowAux, ImageFormat,
    PropMode, StackMode, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use super::{NoiseWindow, closed, failure, frames, noise, pause, spec, start, within};
use crate::capture::{Capture, Picture};
use crate::device::{Device, adapter_of};
use crate::sources::{resolve, sources};
use crate::{
    AccessUnit, CaptureTarget, EncoderChoice, Pacing, PipelineSpec, Profile, RateControl,
    VideoEngine, VideoError, VideoParams,
};

/// Processor time of this process.
pub(super) fn cpu() -> Duration {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: writes one timespec.
    unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut now) };
    Duration::new(now.tv_sec as u64, now.tv_nsec as u32)
}

pub(super) fn main_screen() -> CaptureTarget {
    let mut all = crate::sources::sources().into_iter();
    all.find(|source| source.display.is_some())
        .expect("a screen")
        .target
}

/// Whether it is the injected refusal.
pub(super) fn is_refusal(err: &VideoError) -> bool {
    matches!(err, VideoError::System { detail, .. } if detail == "access denied")
}

/// Opens the window of [`NoiseWindow`], tells its id and paints until `running` ends.
pub(super) fn paint_noise(running: &AtomicBool, tell: &Sender<isize>) {
    let (width, height) = NoiseWindow::SIZE;
    let window = TestWindow::open(100, 100, width as u16, height as u16);
    let below = ConfigureWindowAux::new().stack_mode(StackMode::BELOW);
    window.conn.configure_window(window.id, &below).unwrap();
    window.sync();
    tell.send(window.id as isize).unwrap();
    let mut seed = 1;
    while running.load(SeqCst) {
        let since = Instant::now();
        let (columns, _, blocks) = noise(&mut seed);
        let mut pixels = Vec::with_capacity((width * height) as usize);
        for row in blocks.chunks_exact(columns as usize) {
            let row: Vec<u32> = row.iter().flat_map(|grey| [*grey; 4]).collect();
            (0..4).for_each(|_| pixels.extend_from_slice(&row));
        }
        window.paint(columns as u16 * 4, &pixels);
        std::thread::sleep(Duration::from_millis(16).saturating_sub(since.elapsed()));
    }
}

/// Encoders that do not answer in time are there all the same, and the next try finds them.
#[test]
#[ignore = "holds up every encoder"]
fn a_computer_that_stands_still_is_not_taken_for_one_without_encoders() {
    let engine = VideoEngine::new();
    let mut spec = spec(None);
    spec.encoder = EncoderChoice::Software;
    crate::faults::hold_events(true);
    crate::catalog::forget();
    let log = super::Log::default();
    let sink = Arc::clone(&log);
    let add = move |event| sink.lock().push((Instant::now(), event));
    let pipeline = engine.start(spec.clone(), add).unwrap();
    let failed = within(40_000, || failure(&log).is_some());
    crate::faults::hold_events(false);
    assert!(failed);
    let (_, err) = failure(&log).unwrap();
    assert!(matches!(err, VideoError::Busy(_)), "{err}");
    pipeline.stop();
    // Those that were tested come back within a moment.
    pause(3000);
    let (pipeline, _) = start(&engine, spec);
    pipeline.stop();
}

/// Every encoder that hangs keeps threads and pictures, on a computer that is short of both.
#[test]
#[ignore = "takes a minute"]
fn a_computer_that_stands_still_does_not_collect_hanging_encoders() {
    let threads = || std::fs::read_dir("/proc/self/task").unwrap().count();
    let engine = VideoEngine::new();
    let mut spec = spec(None);
    spec.encoder = EncoderChoice::Software;
    let (pipeline, log) = start(&engine, spec.clone());
    crate::faults::hold_events(true);
    pause(35_000);
    let before = threads();
    pause(25_000);
    let after = threads();
    // Not even a test, so this is over at once.
    let other = super::Log::default();
    let sink = Arc::clone(&other);
    let add = move |event| sink.lock().push((Instant::now(), event));
    let second = engine.start(spec.clone(), add).unwrap();
    let is_busy = || matches!(failure(&other), Some((_, VideoError::Busy(_))));
    let is_busy = within(3000, is_busy);
    crate::faults::hold_events(false);
    second.stop();
    assert!(is_busy);
    // The next start finds them again, whatever was listed before.
    pause(500);
    start(&engine, spec).0.stop();
    assert!(after <= before, "{before} threads, then {after}");
    assert!(failure(&log).is_none());
    // All come back, and the picture goes on.
    let count = frames(&log).len();
    assert!(within(20_000, || frames(&log).len() > count + 10));
    assert!(within(5000, || threads() < before));
    pipeline.stop();
}

/// White, yellow, cyan, green, magenta, red, blue and black, and what BT.709 with limited range
/// makes of them.
const BARS: [(u32, [u8; 3]); 8] = [
    (0xffffff, [235, 128, 128]),
    (0xffff00, [219, 16, 138]),
    (0x00ffff, [188, 154, 16]),
    (0x00ff00, [173, 42, 26]),
    (0xff00ff, [78, 214, 230]),
    (0xff0000, [63, 102, 240]),
    (0x0000ff, [32, 240, 118]),
    (0x000000, [16, 128, 128]),
];

/// A window without a frame that stays where it is put.
struct TestWindow {
    conn: RustConnection,
    id: Window,
    gc: u32,
}

impl TestWindow {
    fn open(x: i16, y: i16, width: u16, height: u16) -> Self {
        let (conn, screen) = RustConnection::connect(None).unwrap();
        let screen = &conn.setup().roots[screen];
        let (root, depth, visual) = (screen.root, screen.root_depth, screen.root_visual);
        let (id, gc) = (conn.generate_id().unwrap(), conn.generate_id().unwrap());
        let values = CreateWindowAux::new()
            .background_pixel(0)
            .override_redirect(1);
        conn.create_window(
            depth,
            id,
            root,
            x,
            y,
            width,
            height,
            0,
            WindowClass::INPUT_OUTPUT,
            visual,
            &values,
        )
        .unwrap();
        conn.create_gc(gc, id, &CreateGCAux::new()).unwrap();
        conn.map_window(id).unwrap();
        let window = Self { conn, id, gc };
        window.sync();
        window
    }

    fn target(&self) -> CaptureTarget {
        CaptureTarget::Window(self.id as isize)
    }

    fn sync(&self) {
        self.conn.get_input_focus().unwrap().reply().unwrap();
    }

    /// From the top left, in rows of `width`.
    fn paint(&self, width: u16, pixels: &[u32]) {
        let height = (pixels.len() / usize::from(width)) as u16;
        let bytes: Vec<u8> = pixels
            .iter()
            .flat_map(|pixel| pixel.to_le_bytes())
            .collect();
        let format = ImageFormat::Z_PIXMAP;
        self.conn
            .put_image(format, self.id, self.gc, width, height, 0, 0, 0, 24, &bytes)
            .unwrap();
        self.sync();
    }
    fn fill(&self, width: u16, height: u16, color: u32) {
        self.paint(
            width,
            &vec![color; usize::from(width) * usize::from(height)],
        );
    }

    /// The colours of [`BARS`] from left to right.
    fn paint_bars(&self, width: u16, height: u16) {
        let row = (0..usize::from(width)).map(|x| BARS[x * BARS.len() / usize::from(width)].0);
        let row: Vec<u32> = row.collect();
        self.paint(width, &row.repeat(height.into()));
    }

    /// A white square with its tip in the middle, on this window and at this place of the screen.
    fn set_pointer(&self, x: i16, y: i16) {
        let conn = &self.conn;
        let root = conn.setup().roots[0].root;
        let [shape, gc, cursor] = [(); 3].map(|()| conn.generate_id().unwrap());
        conn.create_pixmap(1, shape, root, 16, 16).unwrap();
        let white = CreateGCAux::new().foreground(1);
        conn.create_gc(gc, shape, &white).unwrap();
        let whole = x11rb::protocol::xproto::Rectangle {
            x: 0,
            y: 0,
            width: 16,
            height: 16,
        };
        conn.poly_fill_rectangle(shape, gc, &[whole]).unwrap();
        let (on, off) = (u16::MAX, 0);
        conn.create_cursor(cursor, shape, shape, on, on, on, off, off, off, 8, 8)
            .unwrap();
        let values = x11rb::protocol::xproto::ChangeWindowAttributesAux::new().cursor(cursor);
        conn.change_window_attributes(self.id, &values).unwrap();
        conn.warp_pointer(x11rb::NONE, root, 0, 0, 0, 0, x, y)
            .unwrap();
        self.sync();
    }

    fn configure(&self, values: &ConfigureWindowAux) {
        self.conn.configure_window(self.id, values).unwrap();
        self.sync();
    }
}

/// The option that has ffmpeg write each picture once, whatever its time. The ffmpeg 4 of Ubuntu
/// 22.04 has only the old name.
fn every_picture() -> &'static str {
    let help = Command::new("ffmpeg").args(["-h", "full"]).output();
    let help = help.expect("ffmpeg").stdout;
    let new = String::from_utf8_lossy(&help).contains("-fps_mode");
    if new { "-fps_mode" } else { "-vsync" }
}

/// Decodes with ffmpeg. One picture after the other, as three planes without gaps.
pub(crate) fn decode(units: &[AccessUnit]) -> Vec<Vec<u8>> {
    let mut ffmpeg = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-f",
            "h264",
            "-i",
            "-",
            every_picture(),
            "passthrough",
        ])
        .args(["-f", "rawvideo", "-pix_fmt", "yuv420p", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("ffmpeg");
    let mut input = ffmpeg.stdin.take().unwrap();
    let stream: Vec<u8> = units
        .iter()
        .flat_map(|unit| unit.annex_b().to_vec())
        .collect();
    let writer = std::thread::spawn(move || input.write_all(&stream));
    let output = ffmpeg.wait_with_output().unwrap();
    writer.join().unwrap().unwrap();
    assert!(output.status.success());
    let size = (units[0].width * units[0].height * 3 / 2) as usize;
    assert_eq!(output.stdout.len() % size, 0);
    output
        .stdout
        .chunks_exact(size)
        .map(<[u8]>::to_vec)
        .collect()
}

/// Brightness and both colours at a place.
fn color_at(picture: &[u8], (width, height): (usize, usize), x: usize, y: usize) -> [u8; 3] {
    let chroma = width * height + y / 2 * (width / 2) + x / 2;
    [
        picture[y * width + x],
        picture[chroma],
        picture[chroma + width * height / 4],
    ]
}

fn near(actual: [u8; 3], wanted: [u8; 3]) -> bool {
    actual.iter().zip(wanted).all(|(a, b)| a.abs_diff(b) <= 4)
}

fn capture(target: CaptureTarget) -> Result<Arc<Capture>, VideoError> {
    let device = Arc::new(Device::open(adapter_of(None, &[]).unwrap()).unwrap());
    Capture::start(device, target)
}

fn pixel(picture: &Picture, x: usize, y: usize) -> u32 {
    let at = y * picture.planes.stride + x * 4;
    let bytes = picture.planes.data[at..at + 4].try_into().unwrap();
    u32::from_le_bytes(bytes) & 0xff_ffff
}

/// Waits until the newest picture has this size and this colour near the top left.
fn shows(capture: &Capture, size: (u32, u32), color: u32) -> bool {
    within(3000, || {
        capture.latest().is_some_and(|picture| {
            (picture.size.width, picture.size.height) == size && pixel(&picture, 5, 5) == color
        })
    })
}

fn threads_and_files() -> (usize, usize) {
    let count = |path| std::fs::read_dir(path).unwrap().count();
    (count("/proc/self/task"), count("/proc/self/fd"))
}

/// Every encoder and profile: what a decoder shows is what the window shows, and the stream says
/// what it is.
#[test]
#[ignore = "needs an X server"]
fn a_decoder_sees_the_window_in_its_colours() {
    let (width, height) = (640, 360);
    let window = TestWindow::open(50, 50, width, height);
    window.paint_bars(width, height);
    let engine = VideoEngine::new();
    let mut names: Vec<EncoderChoice> = (VideoEngine::encoders(None).unwrap().into_iter())
        .map(|encoder| EncoderChoice::Named(encoder.name))
        .collect();
    names.push(EncoderChoice::Auto);
    for encoder in names {
        for (profile, number) in [
            (Profile::ConstrainedBaseline, 66),
            (Profile::Main, 77),
            (Profile::High, 100),
        ] {
            let what = format!("{encoder:?} {profile:?}");
            let spec = PipelineSpec {
                encoder: encoder.clone(),
                profile,
                key_frame_interval: Some(Duration::from_secs(1)),
                ..spec(Some(window.target()))
            };
            let (pipeline, log) = start(&engine, spec);
            pause(2300);
            pipeline.stop();
            assert!(failure(&log).is_none(), "{what}");
            let units = frames(&log);
            let config = units[0].config.as_ref().unwrap();
            println!("{what}: {} {} pictures", config.codec(), units.len());
            // OpenH264 has no main profile, and may use less than was asked for.
            assert!(
                config.info.profile <= number,
                "{what}: {}",
                config.info.profile
            );
            assert_eq!((config.info.width, config.info.height), (640, 360));
            assert_eq!(config.info.color, Some((1, 1, 1)), "{what}");
            assert_eq!(config.info.full_range, Some(false), "{what}");
            let keys: Vec<usize> = (0..units.len()).filter(|n| units[*n].key).collect();
            assert!(keys.len() >= 3, "{what}: {keys:?}");
            assert!(
                keys.windows(2)
                    .all(|pair| (30..=31).contains(&(pair[1] - pair[0]))),
                "{what}: {keys:?}"
            );
            assert!(units.iter().all(|unit| unit.key == unit.config.is_some()));

            let pictures = decode(&units);
            assert_eq!(pictures.len(), units.len(), "{what}");
            // Decoding can also begin at any key frame.
            assert_eq!(decode(&units[keys[1]..]).len(), units.len() - keys[1]);
            for (n, (_, wanted)) in BARS.iter().enumerate() {
                let color = color_at(pictures.last().unwrap(), (640, 360), n * 80 + 40, 180);
                assert!(near(color, *wanted), "{what} bar {n}: {color:?} {wanted:?}");
            }
        }
    }
}

#[test]
#[ignore = "needs an X server"]
fn a_covered_window_is_still_seen() {
    let window = TestWindow::open(100, 100, 400, 300);
    window.fill(400, 300, 0x00ff00);
    let capture = capture(window.target()).unwrap();
    assert!(shows(&capture, (400, 300), 0x00ff00));
    let cover = TestWindow::open(0, 0, 800, 600);
    cover.fill(800, 600, 0xff0000);
    pause(300);
    // It is told to paint itself again, which a real program does by itself.
    window.fill(400, 300, 0x0000ff);
    assert!(shows(&capture, (400, 300), 0x0000ff));
    window.fill(400, 300, 0xffff00);
    assert!(shows(&capture, (400, 300), 0xffff00));
    let picture = capture.latest().unwrap();
    assert_eq!(pixel(&picture, 399, 299), 0xffff00);
    // Partly beyond the edge of the screen, too.
    window.configure(&ConfigureWindowAux::new().x(-200).y(-100));
    window.fill(400, 300, 0x123456);
    assert!(shows(&capture, (400, 300), 0x123456));
}

#[test]
#[ignore = "needs an X server"]
fn a_window_is_followed_until_it_is_closed() {
    let window = TestWindow::open(100, 100, 400, 300);
    window.fill(400, 300, 0x00ff00);
    let mut spec = spec(Some(window.target()));
    spec.encoder = EncoderChoice::Software;
    // Follows a new shape after 0.3 seconds.
    spec.pacing = Pacing::Live;
    let engine = VideoEngine::new();
    let (pipeline, log) = start(&engine, spec);
    let capture = capture(window.target()).unwrap();
    assert!(shows(&capture, (400, 300), 0x00ff00));
    for (width, height, color) in [(700, 500, 0xff0000), (320, 200, 0x0000ff)] {
        window.configure(&ConfigureWindowAux::new().width(width).height(height));
        window.fill(width as u16, height as u16, color);
        assert!(shows(&capture, (width, height), color), "{width}x{height}");
        pause(700);
    }
    let last = frames(&log).last().cloned().unwrap();
    assert_eq!((last.width, last.height), (320, 200));

    // Not on the screen is not gone.
    window.conn.unmap_window(window.id).unwrap();
    window.sync();
    pause(1300);
    assert!(!capture.is_closed());
    window.conn.map_window(window.id).unwrap();
    window.sync();
    window.fill(320, 200, 0x445566);
    assert!(shows(&capture, (320, 200), 0x445566));

    assert_eq!(closed(&log), 0);
    window.conn.destroy_window(window.id).unwrap();
    window.sync();
    assert!(within(1000, || capture.is_closed() && closed(&log) == 1));
    // The stream goes on in black.
    let sent = pipeline.stats().frames;
    assert!(within(1000, || pipeline.stats().frames > sent + 5));
    pipeline.stop();
    assert!(failure(&log).is_none());
    let again = super::linux::capture(window.target());
    assert!(matches!(again.err(), Some(VideoError::SourceGone)));
}

/// The thread that asks for a source also stops and pauses all pipelines.
#[test]
#[ignore = "needs an X server"]
fn nobody_waits_for_a_server_that_another_program_has_for_itself() {
    let window = TestWindow::open(100, 100, 400, 300);
    let id = format!("window:{}", window.id);
    let all = sources();
    let screen = all.iter().find(|source| source.display.is_some()).unwrap();
    assert_eq!(resolve(&screen.id), Some(screen.target));
    assert_eq!(resolve(&id), Some(window.target()));

    window.conn.grab_server().unwrap();
    window.sync();
    let since = Instant::now();
    // It cannot tell that this one is not there.
    for (id, target) in [
        (screen.id.as_str(), Some(screen.target)),
        (id.as_str(), Some(window.target())),
        ("screen:0", None),
    ] {
        assert_eq!(resolve(id), target);
    }
    let took = since.elapsed();
    window.conn.ungrab_server().unwrap();
    window.sync();
    assert!(took < Duration::from_millis(600), "{took:?}");

    assert!(within(2000, || resolve("window:1").is_none()));
    assert_eq!(resolve(&id), Some(window.target()));
    window.conn.destroy_window(window.id).unwrap();
    window.sync();
    assert_eq!(resolve(&id), None);
}

#[test]
#[ignore = "needs an X server"]
fn a_still_window_costs_nothing_and_the_pointer_is_drawn() {
    let window = TestWindow::open(100, 100, 400, 300);
    window.fill(400, 300, 0x00ff00);
    window.set_pointer(50, 50);
    let capture = capture(window.target()).unwrap();
    assert!(shows(&capture, (400, 300), 0x00ff00));
    pause(300);
    let (before, id) = (cpu(), capture.newest().unwrap().0);
    pause(2500);
    let used = cpu() - before;
    println!("a still window used {used:?} in 2.5 seconds");
    assert!(used < Duration::from_millis(150));
    assert_eq!(capture.newest().unwrap().0, id);

    // The pointer is a white square of 16x16 with its tip in the middle.
    window.set_pointer(300, 250);
    let drawn = |x: usize, y: usize, color: u32| {
        within(1000, || {
            capture.latest().is_some_and(|picture| {
                pixel(&picture, x, y) == color && pixel(&picture, x + 20, y) == 0x00ff00
            })
        })
    };
    assert!(drawn(200, 150, 0xffffff));
    window.set_pointer(150, 150);
    assert!(drawn(50, 50, 0xffffff));
    assert!(drawn(200, 150, 0x00ff00));
    // Away from the window.
    window.set_pointer(700, 50);
    assert!(drawn(50, 50, 0x00ff00));
}

/// Two monitors side by side. Drawing on one does not disturb the other, and one that is
/// disconnected ends its capture.
#[test]
#[ignore = "needs an X server"]
fn monitors_are_told_apart_and_can_go_away() {
    let window = TestWindow::open(0, 0, 1800, 400);
    window.fill(1800, 400, 0x00ff00);
    let root = window.conn.setup().roots[0].root;
    let names = [(b"left", 0), (b"rite", 900)].map(|(name, x)| {
        let atom = window
            .conn
            .intern_atom(false, name)
            .unwrap()
            .reply()
            .unwrap()
            .atom;
        let info = MonitorInfo {
            name: atom,
            primary: x == 0,
            automatic: false,
            x,
            y: 0,
            width: 900,
            height: 400,
            width_in_millimeters: 0,
            height_in_millimeters: 0,
            outputs: Vec::new(),
        };
        window
            .conn
            .randr_set_monitor(root, info)
            .unwrap()
            .check()
            .unwrap();
        atom
    });
    let listed = sources();
    let screens: Vec<_> = listed.iter().filter_map(|s| s.display.as_ref()).collect();
    println!("{listed:?}");
    let [left, right] = names.map(|name| CaptureTarget::Monitor(name as isize));
    let of_right = listed.iter().find(|source| source.target == right).unwrap();
    assert!(screens.len() >= 2);
    assert_eq!(resolve(&of_right.id), Some(right));

    let [left, right] = [left, right].map(|target| capture(target).unwrap());
    window.set_pointer(1700, 390);
    window.fill(900, 400, 0x0000ff);
    assert!(shows(&left, (900, 400), 0x0000ff) && shows(&right, (900, 400), 0x00ff00));
    pause(300);
    let before = right.newest().unwrap();
    window.fill(900, 400, 0xff0000);
    assert!(shows(&left, (900, 400), 0xff0000));
    pause(300);
    assert_eq!(right.newest().unwrap(), before);

    for (name, capture) in names.into_iter().rev().zip([right, left]) {
        assert!(!capture.is_closed());
        window
            .conn
            .randr_delete_monitor(root, name)
            .unwrap()
            .check()
            .unwrap();
        // Also while something moves on the screen all the time.
        let color = std::cell::Cell::new(0);
        assert!(within(3000, || {
            color.set(color.get() ^ 0xff);
            window.fill(1800, 400, color.get());
            pause(10);
            capture.is_closed()
        }));
    }
    assert!(resolve(&of_right.id).is_none());
}

/// Xvfb has such monitors, and the server refuses to give a picture of more than there is.
#[test]
#[ignore = "needs an X server"]
fn a_monitor_larger_than_the_screen_is_cut_at_its_edge() {
    let window = TestWindow::open(0, 0, 400, 300);
    window.fill(400, 300, 0x00ff00);
    let screen = &window.conn.setup().roots[0];
    let (width, height) = (screen.width_in_pixels, screen.height_in_pixels);
    let name = window.conn.intern_atom(false, b"huge").unwrap();
    let name = name.reply().unwrap().atom;
    let info = MonitorInfo {
        name,
        primary: false,
        automatic: false,
        x: 0,
        y: 0,
        width: width + 40,
        height: height + 24,
        width_in_millimeters: 0,
        height_in_millimeters: 0,
        outputs: Vec::new(),
    };
    let set = window.conn.randr_set_monitor(screen.root, info);
    set.unwrap().check().unwrap();
    let target = CaptureTarget::Monitor(name as isize);
    let listed = sources();
    let huge = listed.iter().find(|source| source.target == target);
    let size = huge.and_then(|source| source.display.as_ref());
    let size = size.map(|display| (display.width, display.height));
    let capture = capture(target).unwrap();
    let arrived = within(3000, || capture.newest().is_some());
    let gone = window.conn.randr_delete_monitor(screen.root, name);
    gone.unwrap().check().unwrap();
    assert_eq!(size, Some((width.into(), height.into())));
    assert!(arrived);
}

#[test]
#[ignore = "needs an X server"]
fn the_list_has_only_windows_that_people_know() {
    let window = TestWindow::open(100, 100, 400, 300);
    let named = |title: &str| sources().into_iter().any(|source| source.name == title);
    let conn = &window.conn;
    // Such windows are menus and tips.
    let title = "Farscreen test \u{1f5a5}";
    let atom = |name: &str| {
        conn.intern_atom(false, name.as_bytes())
            .unwrap()
            .reply()
            .unwrap()
            .atom
    };
    let set = |name: &str, kind: u32, values: &[u32]| {
        let replace = PropMode::REPLACE;
        conn.change_property32(replace, window.id, atom(name), kind, values)
            .unwrap();
        window.sync();
    };
    let utf8 = atom("UTF8_STRING");
    conn.change_property8(
        PropMode::REPLACE,
        window.id,
        atom("_NET_WM_NAME"),
        utf8,
        title.as_bytes(),
    )
    .unwrap();
    window.sync();
    assert!(!named(title));
    let ordinary = x11rb::protocol::xproto::ChangeWindowAttributesAux::new().override_redirect(0);
    conn.change_window_attributes(window.id, &ordinary).unwrap();
    window.sync();
    assert!(named(title));
    let id = format!("window:{}", window.id);
    assert_eq!(resolve(&id), Some(window.target()));
    let engine = VideoEngine::new();
    assert!(engine.thumbnail(window.target()).unwrap().is_some());

    set(
        "_NET_WM_PID",
        AtomEnum::CARDINAL.into(),
        &[std::process::id()],
    );
    assert!(!named(title), "one of our own");
    set("_NET_WM_PID", AtomEnum::CARDINAL.into(), &[1]);
    assert!(named(title));
    set("WM_STATE", atom("WM_STATE"), &[3, 0]);
    assert!(!named(title));
    // Minimised windows have no picture.
    assert!(engine.thumbnail(window.target()).unwrap().is_none());
    set("WM_STATE", atom("WM_STATE"), &[1, 0]);
    set(
        "_NET_WM_STATE",
        AtomEnum::ATOM.into(),
        &[atom("_NET_WM_STATE_SKIP_TASKBAR")],
    );
    assert!(!named(title));
    conn.destroy_window(window.id).unwrap();
    window.sync();
    assert!(resolve(&id).is_none());
}

/// x264 follows a new bitrate without a key frame and without a new encoder.
#[test]
#[ignore = "needs an X server"]
fn software_follows_the_bitrate() {
    let window = NoiseWindow::open();
    for rate_control in [RateControl::Steady, RateControl::PeakLimited] {
        let video = |bitrate_kbps| VideoParams {
            max_width: 640,
            max_height: 360,
            fps: 30,
            bitrate_kbps,
            underscan_percent: 0.0,
        };
        let engine = VideoEngine::new();
        let spec = PipelineSpec {
            video: video(1000),
            pacing: Pacing::Constant,
            profile: Profile::High,
            rate_control,
            encoder: EncoderChoice::Software,
            ..spec(Some(window.target()))
        };
        let (pipeline, log) = start(&engine, spec);
        let mut rates = Vec::new();
        for kbps in [1000, 3000, 600] {
            pipeline.configure(video(kbps));
            pause(1000);
            let from = frames(&log).len();
            pause(3000);
            let units = frames(&log).split_off(from);
            let bytes: usize = units.iter().map(|unit| unit.annex_b().len()).sum();
            let seconds = units
                .last()
                .unwrap()
                .time
                .since(units[0].time)
                .as_secs_f64();
            rates.push((kbps, bytes as f64 * 8.0 / 1000.0 / seconds));
        }
        println!("{rate_control:?}: {rates:?}, {:?}", pipeline.stats());
        for (wanted, got) in &rates {
            assert!(
                (0.75..1.25).contains(&(got / f64::from(*wanted))),
                "{rates:?}"
            );
        }
        assert_eq!(pipeline.stats().restarts, 0);
        assert_eq!(super::started(&log), [false]);
        assert_eq!(frames(&log).iter().filter(|unit| unit.key).count(), 1);
        pipeline.stop();
        assert!(failure(&log).is_none());
    }
}

#[test]
#[ignore = "needs an X server"]
fn nothing_stays_behind() {
    let window = TestWindow::open(100, 100, 400, 300);
    window.fill(400, 300, 0x00ff00);
    let engine = VideoEngine::new();
    let mut counts = Vec::new();
    for _ in 0..6 {
        for encoder in [EncoderChoice::Auto, EncoderChoice::Software] {
            let spec = PipelineSpec {
                encoder,
                ..spec(Some(window.target()))
            };
            let (pipeline, _) = start(&engine, spec);
            pipeline.request_key_frame();
            pause(200);
            pipeline.stop();
        }
        assert!(engine.release_idle(Duration::from_secs(3)));
        assert!(!engine.holds_anything());
        pause(200);
        counts.push(threads_and_files());
    }
    println!("threads and files: {counts:?}");
    // GStreamer keeps a few threads for its next pipeline.
    assert!(counts[5].0 <= counts[1].0 + 1 && counts[5].1 <= counts[1].1 + 1);
}

#[test]
#[ignore = "needs an X server"]
fn thumbnails_are_made_of_screens_and_windows() {
    let window = TestWindow::open(100, 100, 800, 400);
    window.paint_bars(800, 400);
    let engine = VideoEngine::new();
    for target in [window.target(), main_screen()] {
        let since = Instant::now();
        let jpeg = engine.thumbnail(target).unwrap().expect("a picture");
        println!("{} bytes in {:?}", jpeg.len(), since.elapsed());
        assert_eq!(jpeg[..3], [0xff, 0xd8, 0xff]);
    }
    let missing = engine.thumbnail(CaptureTarget::Window(0x0bad_0000));
    assert!(
        matches!(missing, Err(VideoError::SourceGone)),
        "{missing:?}"
    );
}
