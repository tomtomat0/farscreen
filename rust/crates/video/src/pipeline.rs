//! The public side of a pipeline: how to start one, steer it and receive its pictures.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use bytes::Bytes;
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use parking_lot::Mutex;
#[cfg(windows)]
use windows::Win32::Graphics::Direct3D11::ID3D11Device;

use crate::capture::{Capture, CaptureTarget};
use crate::catalog::{self, EncoderInfo};
use crate::clock::Timestamp;
use crate::device::{Adapter, AdapterId, Device, adapter_of, adapters};
use crate::encoder::{Profile, RateControl};
use crate::error::{Result, VideoError};
use crate::faults::{Faults, Spot};
use crate::feed::FrameFeed;
use crate::geometry::Size;
use crate::h264::{StreamConfig, annex_b_to_avcc};
use crate::ladder::Ladder;
use crate::media::Runtime;
use crate::outlet::Outlet;
use crate::pacing::Pacing;
use crate::signal::{PreciseTimer, Signal};
use crate::warm::Warm;
use crate::worker::{Command, Taken, Worker};

/// How long stopping may take. Opening an encoder, which cannot be interrupted, takes up to two
/// seconds on a busy computer.
const STOP: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VideoParams {
    /// Upper bounds; pictures are never enlarged. They become smaller by themselves while the
    /// bitrate does not suffice for the size.
    pub max_width: u32,
    pub max_height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    /// 0 to 10: shrink the picture and pad with black for TVs that crop the edges.
    pub underscan_percent: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum EncoderChoice {
    /// The graphics card that shows the source, then other ones, then software. After a failure
    /// the next one takes over, and a graphics card gets its place back when it works again,
    /// also one that failed at the start.
    #[default]
    Auto,
    Software,
    /// Only encoders whose name contains this text.
    Named(String),
}

/// Where the pictures of a pipeline come from.
#[derive(Debug, Clone)]
pub enum PipelineSource {
    Capture(CaptureTarget),
    /// Pictures that a producer makes, at its own pace.
    Frames(FrameFeed),
}

impl From<CaptureTarget> for PipelineSource {
    fn from(target: CaptureTarget) -> Self {
        Self::Capture(target)
    }
}

impl From<FrameFeed> for PipelineSource {
    fn from(feed: FrameFeed) -> Self {
        Self::Frames(feed)
    }
}

impl PipelineSource {
    pub(crate) fn target(&self) -> Option<CaptureTarget> {
        match self {
            Self::Capture(target) => Some(*target),
            Self::Frames(_) => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PipelineSpec {
    /// None shows black until [`Pipeline::set_source`].
    pub source: Option<PipelineSource>,
    pub video: VideoParams,
    pub pacing: Pacing,
    pub profile: Profile,
    pub rate_control: RateControl,
    /// None sends key frames only at the start and on request.
    pub key_frame_interval: Option<Duration>,
    pub encoder: EncoderChoice,
}

/// One encoded picture.
#[derive(Debug, Clone)]
pub struct AccessUnit {
    /// The presentation time, and `captureMs` of the Electron version; strictly increasing and
    /// steady, also for repeats. For a capture it is when the picture was sent to the encoder. A
    /// fed picture keeps the time it was given, unless that is not later than the one before:
    /// then time goes on from there, at half speed until it has caught up.
    pub time: Timestamp,
    /// When Windows or a Wayland desktop drew the picture, when it was read from the screen of an
    /// X server, or the time a fed picture was given. Stays the same while a still picture is
    /// repeated.
    pub picture_time: Timestamp,
    pub encoded: Timestamp,
    pub key: bool,
    /// The same picture as before, sent again.
    pub repeated: bool,
    /// What a decoder needs to start here; present with every key frame.
    pub config: Option<Arc<StreamConfig>>,
    pub width: u32,
    pub height: u32,
    pub(crate) annex_b: Bytes,
}

impl AccessUnit {
    /// Byte stream form with start codes. Key frames contain their parameter sets.
    pub fn annex_b(&self) -> &Bytes {
        &self.annex_b
    }

    /// Length-prefixed form for MP4, FLV and AirPlay; goes with `StreamConfig::avcc`.
    pub fn avcc(&self) -> Bytes {
        annex_b_to_avcc(&self.annex_b)
    }
}

#[derive(Debug, Clone)]
pub enum VideoEvent {
    /// An encoder was opened. Comes again when the picture size or the encoder changes; a key
    /// frame with a new configuration follows.
    Started {
        encoder: EncoderInfo,
        width: u32,
        height: u32,
    },
    Frame(AccessUnit),
    /// The window was closed or the screen disconnected. The last picture is repeated until the
    /// pipeline is stopped or gets another source. On Linux with Wayland it also comes when the
    /// user ends the sharing or does not allow it; that is not asked again before
    /// [`Pipeline::set_source`].
    SourceClosed,
    /// The desktop shares this: the user has answered its dialog, or it did not have to ask. The
    /// pictures that follow are of it. Comes again when it is opened anew.
    #[cfg(target_os = "linux")]
    SourceShared(crate::portal::Choice, crate::portal::Share),
    /// No encoder works, or there was a panic in this crate or in the callback itself
    /// ([`VideoError::Panicked`]). The pipeline has ended.
    Failed(VideoError),
}

/// Counters since the start; callers take differences.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    pub frames: u64,
    /// Of `frames`, those that repeat an unchanged picture.
    pub repeated: u64,
    pub key_frames: u64,
    pub bytes: u64,
    /// Pictures that left late because the encoder was busy.
    pub delayed: u64,
    /// How often the encoder failed and was opened again or replaced.
    pub restarts: u64,
    pub width: u32,
    pub height: u32,
}

#[derive(Default)]
pub(crate) struct Counters {
    pub frames: AtomicU64,
    pub repeated: AtomicU64,
    pub key_frames: AtomicU64,
    pub bytes: AtomicU64,
    pub delayed: AtomicU64,
    pub restarts: AtomicU64,
    pub width: AtomicU32,
    pub height: AtomicU32,
    /// Why the source was reported closed last, see [`Pipeline::capture_failure`].
    pub capture_failure: Mutex<Option<VideoError>>,
    /// See [`Pipeline::is_asking`].
    pub asking: AtomicBool,
    /// See [`Pipeline::shape`].
    pub shape: Mutex<Option<Shape>>,
}

/// The size of the pictures of a pipeline and how it came about: the shape that the source had, and a
/// reduction for a low bitrate.
#[derive(Debug, Clone)]
pub struct Shape {
    pub(crate) full: Size,
    pub(crate) ladder: Ladder,
}

pub(crate) type Sink = Arc<Outlet<VideoEvent>>;

/// Hands out pipelines and lets them share graphics devices and captures. Cheap to clone.
///
/// The encoder of a stopped pipeline stays open for ten seconds, so that the next start takes a
/// fraction of the time. After that the engine holds nothing but a list of the encoders. The
/// process keeps more: graphics drivers stay loaded, and Intel's leaks about three handles per
/// encoder. Measured on a laptop with Intel and NVIDIA graphics: 128 MB private working set right
/// after a stop, 47 MB after 13 s, 9.5 MB after 45 s, against 1 MB before the first pipeline.
///
/// On Linux this holds for encoders of a graphics card only. A software encoder opens within
/// milliseconds and is closed at once.
#[derive(Clone, Default)]
pub struct VideoEngine {
    shared: Arc<Shared>,
}

#[derive(Default)]
struct Shared {
    pool: Mutex<Pool>,
    warm: Warm,
    faults: Faults,
}

/// One open thing per key. Opening it can take long or never end inside a driver, so each has a
/// lock of its own, and the lock of the whole pool is held only to find that.
#[derive(Default)]
struct Pool {
    devices: HashMap<AdapterId, Cell<Device>>,
    captures: HashMap<(AdapterId, CaptureTarget), Cell<Capture>>,
}

type Cell<T> = Arc<Mutex<Weak<T>>>;

/// Finds the cell of `key`, and forgets those that are neither used nor open.
fn cell<K: Eq + std::hash::Hash + Copy, T>(cells: &mut HashMap<K, Cell<T>>, key: K) -> Cell<T> {
    let idle = |cell: &Cell<T>| {
        Arc::strong_count(cell) == 1 && cell.try_lock().is_some_and(|open| open.strong_count() == 0)
    };
    cells.retain(|other, cell| *other == key || !idle(cell));
    Arc::clone(cells.entry(key).or_default())
}

/// The graphics device that a pipeline without a capture uses first. A producer that decodes on
/// it saves a trip through ordinary memory for every picture, see
/// [`CardPicture`](crate::CardPicture). It stays open while this exists, also in standby.
#[cfg(windows)]
pub struct GraphicsDevice(pub(crate) Arc<Device>);

#[cfg(windows)]
impl GraphicsDevice {
    pub fn d3d11(&self) -> &ID3D11Device {
        &self.0.d3d
    }
}

impl VideoEngine {
    pub fn new() -> Self {
        Self::default()
    }

    /// Every H.264 encoder of this computer in the order `EncoderChoice::Auto` tries them for
    /// `source`. The first call in a process can take more than a second, because Windows wakes
    /// every graphics card for it, and on Linux each encoder is tried out; without it that second
    /// is part of the first start. Later calls take a few milliseconds. Where the computer is only too
    /// busy for its encoders, this fails with `VideoError::Busy`.
    pub fn encoders(source: Option<CaptureTarget>) -> Result<Vec<EncoderInfo>> {
        let _runtime = Runtime::enter()?;
        let adapters = adapters()?;
        let home = adapter_of(source, &adapters).map(|adapter| adapter.id);
        let found = catalog::encoders(&adapters, home);
        #[cfg(target_os = "linux")]
        if let Some(busy) = catalog::busy().filter(|_| found.is_empty()) {
            return Err(busy);
        }
        Ok(found)
    }

    /// Closes the encoder that a stopped pipeline may have left for the next one, and waits up to
    /// `wait` until that and whatever stopped pipelines still close is done. Returns whether it
    /// is. For standby; [`Pipeline::suspend`] does it too.
    pub fn release_idle(&self, wait: Duration) -> bool {
        self.shared.warm.clear(wait)
    }

    /// See [`GraphicsDevice`]. Not on Linux, where pictures are in ordinary memory. Blocks while
    /// Windows opens the device, which can take half a second when the graphics card sleeps.
    #[cfg(windows)]
    pub fn graphics_device(&self) -> Result<GraphicsDevice> {
        crate::mf::start_com()?;
        let adapters = adapters()?;
        let adapter = adapter_of(None, &adapters).ok_or_else(|| {
            VideoError::NoEncoder("this computer has no graphics card that Windows can use".into())
        })?;
        self.device(adapter).map(GraphicsDevice)
    }

    /// Returns at once; progress and problems arrive in `sink`. The callback runs on the
    /// pipeline's own threads: it must be quick and must not stop, suspend or drop the pipeline.
    ///
    /// When the graphics card goes away (a driver update, docking, standby), the stream pauses and
    /// goes on with a key frame, for a while in software if need be.
    pub fn start(
        &self,
        spec: PipelineSpec,
        sink: impl FnMut(VideoEvent) + Send + 'static,
    ) -> Result<Pipeline> {
        self.launch(spec, sink, false, None, None)
    }

    /// The same, and paused before anything is sent: black in the shape of the source, until
    /// [`Pipeline::set_paused`].
    pub fn start_paused(
        &self,
        spec: PipelineSpec,
        sink: impl FnMut(VideoEvent) + Send + 'static,
    ) -> Result<Pipeline> {
        self.launch(spec, sink, true, None, None)
    }

    /// The same, but it shows what a running pipeline captures of that source at this moment. Black
    /// where none does. With the `shape` of that pipeline its stream goes on in the same size, although the
    /// source may have another one by now.
    pub fn start_frozen(
        &self,
        spec: PipelineSpec,
        shape: Option<Shape>,
        sink: impl FnMut(VideoEvent) + Send + 'static,
    ) -> Result<Pipeline> {
        let target = spec.source.as_ref().and_then(PipelineSource::target);
        let now = target.and_then(|target| self.newest(target));
        self.launch(spec, sink, true, now, shape)
    }

    /// The newest picture that a capture of exactly this has.
    fn newest(&self, target: CaptureTarget) -> Option<Taken> {
        let pool = self.shared.pool.lock();
        let cells = pool.captures.iter().filter(|((_, of), _)| *of == target);
        // One that is just being opened has no picture yet.
        let open = cells.filter_map(|(_, cell)| cell.try_lock()?.upgrade());
        open.filter_map(|capture| Some((capture.latest()?, Arc::clone(capture.device()))))
            .max_by_key(|(picture, _)| picture.arrived)
    }

    fn launch(
        &self,
        spec: PipelineSpec,
        sink: impl FnMut(VideoEvent) + Send + 'static,
        paused: bool,
        begin_with: Option<Taken>,
        shape: Option<Shape>,
    ) -> Result<Pipeline> {
        let (commands, inbox) = crossbeam_channel::unbounded();
        if paused {
            // There before the thread takes its first look.
            let _ = commands.send(Command::Paused(true));
        }
        let signal = Arc::new(Signal::new()?);
        let counters = Arc::new(Counters::default());
        let sink = Arc::new(Outlet::new(Box::new(sink)));
        let (running, ended) = crossbeam_channel::bounded::<()>(0);
        let worker = Worker::new(
            self.clone(),
            spec,
            inbox,
            Arc::clone(&signal),
            PreciseTimer::new()?,
            Arc::clone(&sink),
            Arc::clone(&counters),
        )
        .showing(begin_with, shape);
        let thread = std::thread::Builder::new()
            .name("farscreen-video".into())
            .spawn(move || {
                // Dropped at the end, also after a panic.
                let _running: Sender<()> = running;
                worker.run();
            })
            .map_err(|err| VideoError::Thread(err.to_string()))?;
        Ok(Pipeline {
            engine: self.clone(),
            commands,
            signal,
            counters,
            sink,
            ended,
            thread: Some(thread),
        })
    }

    pub(crate) fn warm(&self) -> &Warm {
        &self.shared.warm
    }

    pub(crate) fn faults(&self) -> &Faults {
        &self.shared.faults
    }

    /// A graphics device, a capture or an encoder is still open, or being opened or closed.
    #[cfg(test)]
    pub(crate) fn holds_anything(&self) -> bool {
        fn open<T>(cell: &Cell<T>) -> bool {
            cell.try_lock().is_none_or(|open| open.strong_count() > 0)
        }
        let pool = self.shared.pool.lock();
        pool.devices.values().any(open)
            || pool.captures.values().any(open)
            || !self.shared.warm.is_empty()
    }

    pub(crate) fn device(&self, adapter: &Adapter) -> Result<Arc<Device>> {
        let cell = cell(&mut self.shared.pool.lock().devices, adapter.id);
        let mut open = cell.lock();
        if let Some(device) = open.upgrade().filter(|device| !device.is_lost()) {
            return Ok(device);
        }
        let device = Arc::new(Device::open(adapter)?);
        *open = Arc::downgrade(&device);
        Ok(device)
    }

    pub(crate) fn capture(
        &self,
        device: &Arc<Device>,
        target: CaptureTarget,
    ) -> Result<Arc<Capture>> {
        let key = (device.adapter, target);
        let cell = cell(&mut self.shared.pool.lock().captures, key);
        let mut open = cell.lock();
        if let Some(capture) = open.upgrade()
            && !capture.is_closed()
            && !capture.is_outdated()
            && capture.is_on(device)
        {
            return Ok(capture);
        }
        self.faults().check(Spot::Capture)?;
        let capture = Capture::start(Arc::clone(device), target)?;
        *open = Arc::downgrade(&capture);
        Ok(capture)
    }

    /// Captures of `target` that run now. Skips one that is just being started.
    pub(crate) fn running_captures(&self, target: CaptureTarget) -> Vec<Arc<Capture>> {
        // What was shared before goes by the name of its choice.
        #[cfg(target_os = "linux")]
        let shows = |other: CaptureTarget, target: CaptureTarget| {
            other == target
                || other
                    .choice()
                    .is_some_and(|c| target == CaptureTarget::Portal(c))
        };
        #[cfg(windows)]
        let shows = |other: CaptureTarget, target: CaptureTarget| other == target;
        let pool = self.shared.pool.lock();
        let cells = pool
            .captures
            .iter()
            .filter(|((_, other), _)| shows(*other, target));
        let cells: Vec<Cell<Capture>> = cells.map(|(_, cell)| Arc::clone(cell)).collect();
        drop(pool);
        let open = cells.iter().filter_map(|cell| cell.try_lock()?.upgrade());
        open.filter(|capture| !capture.is_closed()).collect()
    }
}

/// A running pipeline. Dropping it stops it.
pub struct Pipeline {
    engine: VideoEngine,
    commands: Sender<Command>,
    signal: Arc<Signal>,
    counters: Arc<Counters>,
    sink: Sink,
    /// Disconnected when the thread is done.
    ended: Receiver<()>,
    thread: Option<JoinHandle<()>>,
}

impl Pipeline {
    /// Switches to another screen, window or feed without a break in the stream.
    pub fn set_source(&self, source: Option<PipelineSource>) {
        self.send(Command::Source(source));
    }

    /// A new bitrate takes effect within a second and costs a key frame only when it is raised
    /// far. A new size or frame rate always comes with a key frame.
    pub fn configure(&self, video: VideoParams) {
        self.send(Command::Video(video));
    }

    /// Freezes the picture. The stream goes on with repeats. What happens on the screen meanwhile
    /// is never sent: where there is no picture to freeze, the stream shows black.
    pub fn set_paused(&self, paused: bool) {
        self.send(Command::Paused(paused));
    }

    /// For standby: lets go of the capture, the encoder and the graphics card, and sends nothing
    /// until [`Pipeline::resume`]. Waits up to `wait` for that to be done and returns whether it
    /// is. Windows gives programs about two seconds. All other settings can still be changed, and
    /// take effect after resuming.
    ///
    /// A [`FrameFeed`] keeps its newest picture, taken off the graphics card.
    pub fn suspend(&self, wait: Duration) -> bool {
        let until = Instant::now() + wait;
        let (working, released) = crossbeam_channel::bounded(0);
        self.send(Command::Suspend(working));
        let done = released.recv_timeout(wait) == Err(RecvTimeoutError::Disconnected);
        // Also what the pipeline left to close, such as an attempt to return to the card.
        let rest = until.saturating_duration_since(Instant::now());
        self.engine.release_idle(rest) && done
    }

    /// Goes on after [`Pipeline::suspend`], with a key frame.
    pub fn resume(&self) {
        self.send(Command::Resume);
    }

    /// Stops sending pictures without losing any that are already encoded, for a network that has
    /// to catch up. When released, the newest picture leaves at once.
    pub fn set_held(&self, held: bool) {
        self.send(Command::Held(held));
    }

    /// The next picture is a key frame, and with live pacing it leaves at once.
    pub fn request_key_frame(&self) {
        self.send(Command::KeyFrame);
    }

    /// Why the last [`VideoEvent::SourceClosed`] came: the error when the system refused to capture
    /// a screen or window that may still be there (no permission, not supported, a failed call),
    /// `None` when the source is gone. Set before the event is sent; cleared when a source opens.
    pub fn capture_failure(&self) -> Option<VideoError> {
        self.counters.capture_failure.lock().clone()
    }

    /// The desktop asks the user what to show, which can take a minute. Always false on Windows.
    pub fn is_asking(&self) -> bool {
        self.counters.asking.load(Ordering::Relaxed)
    }

    /// For [`VideoEngine::start_frozen`]. None before the first picture of the source.
    pub fn shape(&self) -> Option<Shape> {
        self.counters.shape.lock().clone()
    }

    pub fn stats(&self) -> Stats {
        let counters = &self.counters;
        Stats {
            frames: counters.frames.load(Ordering::Relaxed),
            repeated: counters.repeated.load(Ordering::Relaxed),
            key_frames: counters.key_frames.load(Ordering::Relaxed),
            bytes: counters.bytes.load(Ordering::Relaxed),
            delayed: counters.delayed.load(Ordering::Relaxed),
            restarts: counters.restarts.load(Ordering::Relaxed),
            width: counters.width.load(Ordering::Relaxed),
            height: counters.height.load(Ordering::Relaxed),
        }
    }

    /// Ends the pipeline. No callback runs afterwards. Usually takes a few milliseconds; if a
    /// driver does not return, its thread is left behind after five seconds.
    pub fn stop(mut self) {
        self.finish();
    }

    fn send(&self, command: Command) {
        // Fails only when the pipeline has ended, which its callback has reported.
        let _ = self.commands.send(command);
        self.signal.set();
    }

    fn finish(&mut self) {
        let Some(thread) = self.thread.take() else {
            return;
        };
        self.send(Command::Stop);
        let ended = self.ended.recv_timeout(STOP) == Err(RecvTimeoutError::Disconnected);
        // Even a thread that is left behind must not call back any more.
        self.sink.close();
        if !ended {
            tracing::error!("the video thread is stuck in a driver and was left behind");
        } else if thread.join().is_err() {
            tracing::error!("the video thread panicked");
        }
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        self.finish();
    }
}
