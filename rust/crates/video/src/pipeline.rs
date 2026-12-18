//! The public side of a pipeline: how to start one, steer it and receive its pictures.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::thread::JoinHandle;
use std::time::Duration;

use bytes::Bytes;
use crossbeam_channel::Sender;
use parking_lot::Mutex;

use crate::capture::{Capture, CaptureTarget};
use crate::clock::Timestamp;
use crate::d3d::{Adapter, AdapterId, Device, adapter_of, adapters};
use crate::encoder::{self, EncoderInfo, Profile, RateControl};
use crate::error::{Result, VideoError};
use crate::h264::{StreamConfig, annex_b_to_avcc};
use crate::mf::Runtime;
use crate::pacing::Pacing;
use crate::signal::{PreciseTimer, Signal};
use crate::worker::{Command, Worker};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VideoParams {
    /// Upper bounds; pictures are never enlarged.
    pub max_width: u32,
    pub max_height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    /// 0 to 10: shrink the picture and pad with black for TVs that crop the edges.
    pub underscan_percent: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum EncoderChoice {
    /// The graphics card that shows the source, then other ones, then software.
    #[default]
    Auto,
    Software,
    /// Only encoders whose name contains this text.
    Named(String),
}

#[derive(Debug, Clone)]
pub struct PipelineSpec {
    /// None shows black until [`Pipeline::set_source`].
    pub source: Option<CaptureTarget>,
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
    /// When the picture was sent to the encoder; strictly increasing and steady, also for
    /// repeats. This is the presentation time, and `captureMs` of the Electron version.
    pub time: Timestamp,
    /// When Windows drew the picture. Stays the same while a still picture is repeated.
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
    /// pipeline is stopped or gets another source.
    SourceClosed,
    /// No encoder works. The pipeline has ended.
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
    pub width: AtomicU32,
    pub height: AtomicU32,
}

pub(crate) type Sink = Arc<Mutex<dyn FnMut(VideoEvent) + Send>>;

/// Hands out pipelines and lets them share graphics devices and captures. Cheap to clone.
#[derive(Clone, Default)]
pub struct VideoEngine {
    pool: Arc<Mutex<Pool>>,
}

#[derive(Default)]
struct Pool {
    devices: HashMap<AdapterId, Weak<Device>>,
    captures: HashMap<(AdapterId, CaptureTarget), Weak<Capture>>,
}

impl VideoEngine {
    pub fn new() -> Self {
        Self::default()
    }

    /// Every H.264 encoder of this computer in the order `EncoderChoice::Auto` tries them for
    /// `source`. The first call in a process can take more than a second.
    pub fn encoders(source: Option<CaptureTarget>) -> Result<Vec<EncoderInfo>> {
        let _runtime = Runtime::enter()?;
        let adapters = adapters()?;
        let home = adapter_of(source, &adapters).map(|adapter| adapter.id);
        Ok(encoder::list(&adapters, home))
    }

    /// Returns at once; progress and problems arrive in `sink`. The callback runs on the
    /// pipeline's own threads: it must be quick and must not stop or drop the pipeline.
    pub fn start(
        &self,
        spec: PipelineSpec,
        sink: impl FnMut(VideoEvent) + Send + 'static,
    ) -> Result<Pipeline> {
        let (commands, inbox) = crossbeam_channel::unbounded();
        let signal = Arc::new(Signal::new()?);
        let counters = Arc::new(Counters::default());
        let worker = Worker::new(
            self.clone(),
            spec,
            inbox,
            Arc::clone(&signal),
            PreciseTimer::new()?,
            Arc::new(Mutex::new(sink)),
            Arc::clone(&counters),
        );
        let thread = std::thread::Builder::new()
            .name("farscreen-video".into())
            .spawn(move || worker.run())
            .map_err(|err| VideoError::Thread(err.to_string()))?;
        Ok(Pipeline {
            commands,
            signal,
            counters,
            thread: Some(thread),
        })
    }

    pub(crate) fn device(&self, adapter: &Adapter) -> Result<Arc<Device>> {
        let mut pool = self.pool.lock();
        let open = pool.devices.get(&adapter.id).and_then(Weak::upgrade);
        if let Some(device) = open.filter(|device| !device.is_lost()) {
            return Ok(device);
        }
        let device = Arc::new(Device::open(adapter)?);
        pool.devices.retain(|_, device| device.strong_count() > 0);
        pool.devices.insert(adapter.id, Arc::downgrade(&device));
        Ok(device)
    }

    pub(crate) fn capture(
        &self,
        device: &Arc<Device>,
        target: CaptureTarget,
    ) -> Result<Arc<Capture>> {
        let mut pool = self.pool.lock();
        let key = (device.adapter, target);
        let running = pool.captures.get(&key).and_then(Weak::upgrade);
        if let Some(capture) = running
            && !capture.is_closed()
            && capture.is_on(device)
        {
            return Ok(capture);
        }
        let capture = Capture::start(Arc::clone(device), target)?;
        pool.captures
            .retain(|_, capture| capture.strong_count() > 0);
        pool.captures.insert(key, Arc::downgrade(&capture));
        Ok(capture)
    }
}

/// A running pipeline. Dropping it stops it.
pub struct Pipeline {
    commands: Sender<Command>,
    signal: Arc<Signal>,
    counters: Arc<Counters>,
    thread: Option<JoinHandle<()>>,
}

impl Pipeline {
    /// Switches to another screen or window without a break in the stream.
    pub fn set_source(&self, source: Option<CaptureTarget>) {
        self.send(Command::Source(source));
    }

    /// A new bitrate takes effect at once; a new size or frame rate opens the encoder again.
    pub fn configure(&self, video: VideoParams) {
        self.send(Command::Video(video));
    }

    /// Freezes the picture. The stream goes on with repeats.
    pub fn set_paused(&self, paused: bool) {
        self.send(Command::Paused(paused));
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

    pub fn stats(&self) -> Stats {
        let counters = &self.counters;
        Stats {
            frames: counters.frames.load(Ordering::Relaxed),
            repeated: counters.repeated.load(Ordering::Relaxed),
            key_frames: counters.key_frames.load(Ordering::Relaxed),
            bytes: counters.bytes.load(Ordering::Relaxed),
            delayed: counters.delayed.load(Ordering::Relaxed),
            width: counters.width.load(Ordering::Relaxed),
            height: counters.height.load(Ordering::Relaxed),
        }
    }

    /// Ends the pipeline and waits until the encoder is closed. No callback runs afterwards.
    pub fn stop(mut self) {
        self.finish();
    }

    fn send(&self, command: Command) {
        // Fails only when the pipeline has ended, which its callback has reported.
        let _ = self.commands.send(command);
        self.signal.set();
    }

    fn finish(&mut self) {
        if let Some(thread) = self.thread.take() {
            self.send(Command::Stop);
            if thread.join().is_err() {
                tracing::error!("the video thread panicked");
            }
        }
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        self.finish();
    }
}
