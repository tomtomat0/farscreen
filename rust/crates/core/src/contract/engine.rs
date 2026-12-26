//! Capture, encoding and playing of files.

use super::newer_player;
use crate::{Event, Events, Opened, Result, Task};
use bytes::Bytes;
use farscreen_model::{
    CaptureSource, FarscreenError, PlaybackState, RtcSignal, SessionStats, SourceSpec,
};
use std::fmt;
use std::ops::{Add, Sub};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

// ---- pictures and sound -------------------------------------------------------------------------------

/// 100 ns steps of the performance counter, on Linux of `CLOCK_MONOTONIC`: the clock of capture,
/// sound and encoder. All media is stamped with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MediaTime(pub i64);

impl MediaTime {
    /// Zero when `earlier` is later.
    pub fn since(self, earlier: Self) -> Duration {
        Duration::from_nanos(u64::try_from(self.0 - earlier.0).unwrap_or(0) * 100)
    }

    /// The same moment on this clock. `now` is one moment read from both clocks, which run at the
    /// same speed.
    pub fn from_instant(at: Instant, now: (Instant, Self)) -> Self {
        match now.0.checked_duration_since(at) {
            Some(ago) => now.1 - ago,
            None => now.1 + at.duration_since(now.0),
        }
    }
}

impl Add<Duration> for MediaTime {
    type Output = Self;
    fn add(self, time: Duration) -> Self {
        Self(self.0 + (time.as_nanos() / 100) as i64)
    }
}

impl Sub<Duration> for MediaTime {
    type Output = Self;
    fn sub(self, time: Duration) -> Self {
        Self(self.0 - (time.as_nanos() / 100) as i64)
    }
}

/// Parameter sets without start codes, and the size of the picture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct H264Config {
    pub sps: Bytes,
    pub pps: Bytes,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone)]
pub struct EncodedPicture {
    pub annex_b: Bytes,
    /// Every picture has it. The engine keeps it from the last key frame, the only place where
    /// the encoder tells it.
    pub config: Arc<H264Config>,
    pub key: bool,
    pub captured: MediaTime,
    pub encoded: MediaTime,
}

/// Interleaved stereo.
#[derive(Debug, Clone)]
pub struct PcmBlock {
    pub samples: Arc<[i16]>,
    /// Counts sample pairs since the start and never goes back. A gap means lost sound.
    pub first_frame: u64,
    pub silent: bool,
    pub captured: MediaTime,
}

/// The one conversion from the samples of the sound device. Values outside -1 to 1 are cut off.
pub fn pcm_from_f32(samples: &[f32]) -> Arc<[i16]> {
    let convert = |s: &f32| (s.clamp(-1.0, 1.0) * f32::from(i16::MAX)).round() as i16;
    samples.iter().map(convert).collect()
}

/// Raw AAC-LC stereo of 1024 sample pairs, without ADTS.
#[derive(Debug, Clone)]
pub struct AacFrame {
    pub data: Bytes,
    /// Capture time of its first sample, already net of the encoder's delay: Windows' encoder
    /// takes that off itself (measured, WP16).
    pub captured: MediaTime,
}

#[derive(Debug, Clone)]
pub enum MediaPacket {
    Picture(EncodedPicture),
    Sound(AacFrame),
}

/// Called on a media thread: must return at once and never block. After the sink behind it was
/// closed, pictures go nowhere.
pub trait VideoWriter: Send {
    fn write(&mut self, picture: EncodedPicture);
}

/// Like [`VideoWriter`], for sound.
pub trait PcmWriter: Send {
    fn write(&mut self, block: PcmBlock);
    /// The receiver drops what it still has to play. The engine calls it on the same thread and
    /// in order with the sound, after a pause, a seek and a change of the input.
    fn flush(&mut self);
}

/// A writer together with the sound it takes.
pub struct PcmTarget {
    pub sample_rate: u32,
    /// Every block has exactly this many sample pairs.
    pub block_frames: u32,
    pub writer: Box<dyn PcmWriter>,
}

impl fmt::Debug for PcmTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "PcmTarget({} Hz, {})",
            self.sample_rate, self.block_frames
        )
    }
}

// ---- pipelines ----------------------------------------------------------------------------------------

/// Upper limits. The picture keeps its shape and is never made larger.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VideoParams {
    pub max_width: u32,
    pub max_height: u32,
    pub max_fps: u32,
    pub bitrate_kbps: u32,
    /// Prefer smooth motion over sharp text.
    pub motion: bool,
    pub underscan_percent: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioParams {
    /// For AAC and Opus.
    pub bitrate_kbps: u32,
    /// Silence the speakers of this computer meanwhile.
    pub mute_local: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum EngineInput {
    Desktop { source_id: String, audio: bool },
    Audio,
    File(FileInput),
}

#[derive(Debug, Clone, PartialEq)]
pub struct FileInput {
    pub path: PathBuf,
    /// Decode with this ffmpeg, because Windows cannot.
    pub ffmpeg: Option<PathBuf>,
    pub has_video: bool,
    /// Where to begin. This and every position of the player count from the start of the file,
    /// also after ffmpeg had to start again for a seek.
    pub start_sec: f64,
}

pub enum PipelineOutput {
    /// One WebRTC connection. Signals go through [`Pipeline::signal`] and
    /// [`PipelineEvent::Signal`].
    Rtc,
    /// H.264 and AAC for `streams`. A full queue drops pictures up to the next key frame.
    Packets {
        to: mpsc::Sender<MediaPacket>,
        key_frame_every: Duration,
    },
    Pcm(PcmTarget),
    /// Pictures and sound at once, for AirPlay. Failing sound does not end the picture.
    Mirror {
        video: Box<dyn VideoWriter>,
        sound: Option<PcmTarget>,
        /// Besides those that are asked for, so that a receiver that lost data recovers.
        key_frame_every: Duration,
    },
}

impl fmt::Debug for PipelineOutput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rtc => f.write_str("Rtc"),
            Self::Packets { .. } => f.write_str("Packets"),
            Self::Pcm(target) => write!(f, "Pcm({target:?})"),
            Self::Mirror { sound, .. } => write!(f, "Mirror {{ sound: {sound:?} }}"),
        }
    }
}

#[derive(Debug)]
pub struct PipelineSpec {
    pub input: EngineInput,
    pub video: Option<VideoParams>,
    pub audio: Option<AudioParams>,
    pub output: PipelineOutput,
    /// Starts as after `set_paused`: black and silent, never with what is on the screen now.
    pub paused: bool,
}

/// `None` leaves that part as it is.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PipelineChange {
    pub input: Option<EngineInput>,
    pub video: Option<Option<VideoParams>>,
    pub audio: Option<Option<AudioParams>>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PlayerAction {
    Play,
    Pause,
    /// Seconds from the start of the file.
    Seek(f64),
}

/// Where the file player is, in seconds from the start of the file.
#[derive(Debug, Clone, PartialEq)]
pub struct PlayerStatus {
    pub state: PlaybackState,
    pub position_sec: f64,
    pub duration_sec: Option<f64>,
    /// For the user, with the state `Error`.
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtcLink {
    Connecting,
    Connected,
    /// May come back by itself.
    Disconnected,
    Failed,
    Closed,
}

/// What a running pipeline shows, from the moment on when the dialog of a Linux desktop is over in
/// which the user could choose something else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shown {
    pub source_id: String,
    /// The user did not choose this after all, so the pipeline goes on with what it showed before.
    pub instead_of: Option<String>,
}

#[derive(Debug, Clone)]
pub enum PipelineEvent {
    /// Media flows. Comes again when the size changes, or when sound is lost or returns.
    Running {
        width: u32,
        height: u32,
        sound: bool,
    },
    Signal(RtcSignal),
    Link(RtcLink),
    /// Complete every time: what is `None` is not known, also when it was before.
    Stats(SessionStats),
    Player(PlayerStatus),
    /// Follows a change of the input to a source that the desktop's own dialog picks. Until then
    /// the pipeline repeats the last picture of the source before.
    Shows(Shown),
    /// The last event. `None` after `stop`, `SourceGone` when the captured window or screen is
    /// gone, and any other error is a failure. A file that is over does not stop its pipeline;
    /// `Player` tells that.
    ///
    /// In TypeScript the state `ended` meant that the source is gone, and `stop` was silent.
    Stopped(Option<Rc<FarscreenError>>),
}

impl Event for PipelineEvent {
    fn replaces(&self, older: &Self) -> bool {
        match (self, older) {
            (Self::Running { .. }, Self::Running { .. }) | (Self::Stats(_), Self::Stats(_)) => true,
            (Self::Player(new), Self::Player(old)) => newer_player(new, old),
            _ => false,
        }
    }

    fn comes_after(&self, older: &Self) -> bool {
        matches!((self, older), (Self::Player(_), Self::Player(_)))
    }

    fn is_last(&self) -> bool {
        matches!(self, Self::Stopped(_))
    }
}

/// A running capture or file. The handle only sends messages to the engine's own thread, so none
/// of this ever waits, and neither does dropping it, which also stops the pipeline.
pub trait Pipeline {
    fn update(&self, change: PipelineChange);
    /// Concerns only this pipeline, also when it shares its capture or encoder with others.
    fn set_paused(&self, paused: bool);
    fn request_key_frame(&self);
    fn signal(&self, signal: RtcSignal);
    fn player(&self, action: PlayerAction);
    /// Returns when no thread writes any more. Can be called again.
    fn stop(&self) -> Task<()>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EngineCapabilities {
    /// This PC can encode H.264.
    pub video: bool,
    pub system_audio: bool,
}

/// The JPEG for this source was renewed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewReady {
    pub source_id: String,
    pub version: u64,
}

impl Event for PreviewReady {
    fn replaces(&self, older: &Self) -> bool {
        self.source_id == older.source_id
    }
}

/// How long the user may take to answer the dialog in which a Linux desktop asks what to share.
/// The engine ends a start that waits longer, and sessions wait this much longer for a source that
/// may ask.
pub const ANSWER_LIMIT: Duration = Duration::from_secs(62);

pub trait EngineClient {
    /// Looks for an encoder on first use, which can take a second, and remembers the answer.
    fn capabilities(&self) -> Task<EngineCapabilities>;
    /// What [`capabilities`](Self::capabilities) found, once it did.
    fn known_capabilities(&self) -> Option<EngineCapabilities>;
    /// Returns once the pipeline runs: capture or file are open and deliver. An `Rtc` output does
    /// not wait for its connection. Fails with `SourceGone` when the window or screen disappears
    /// before that, and when the user declines the dialog in which the desktop asks what to share.
    ///
    /// A file opens paused on its first picture at `start_sec` and waits for
    /// [`PlayerAction::Play`], which the session sends once the receiver is there.
    ///
    /// Refused from [`stop_all`](Self::stop_all) until [`allow_start`](Self::allow_start).
    /// Dropping the task also stops a pipeline that comes up too late.
    fn start(&self, spec: PipelineSpec) -> Task<Result<Opened<dyn Pipeline, PipelineEvent>>>;
    /// The user picked this source, perhaps once more, or a receiver for it. Only then may the next
    /// start open the desktop's dialog; every other one, after a failure for example, goes on
    /// with what is shared already or fails with `SourceGone`. "Something new" opens the dialog
    /// again in any case: at its next start, and at once in pipelines that show it.
    fn source_chosen(&self, _source: &SourceSpec) {}
    /// The same for what the user picked earlier, when it starts over by itself because the dialog went away
    /// without an answer. If the desktop's part for it has gone, that is given time, as the whole desktop may
    /// be ending.
    fn source_tried_again(&self, source: &SourceSpec) {
        self.source_chosen(source);
    }
    /// Nothing starts any more for what the user picked last, so that does not count for a later start.
    fn nothing_chosen(&self) {}
    /// Keeps previews of these sources up to date. Replaces the list given before.
    fn set_preview_sources(&self, sources: &[String], every: Duration, max_width: u32);
    /// The JPEG and its version.
    fn preview(&self, source_id: &str) -> Option<(Bytes, u64)>;
    fn previews(&self) -> &Events<PreviewReady>;
    /// For standby and shutdown: from this call on nothing can be started, and every pipeline
    /// stops without its user being asked. The refusal begins with the call, not with the await.
    fn stop_all(&self) -> Task<()>;
    /// After standby.
    fn allow_start(&self);
}

/// Screens and windows that can be sent.
pub trait SourcesService {
    fn list(&self) -> Vec<CaptureSource>;
    /// Looks again. Calls that overlap share one pass.
    fn refresh(&self) -> Task<Vec<CaptureSource>>;
    /// JPEG.
    fn thumbnail(&self, source_id: &str) -> Option<Bytes>;
    /// Keeps list and thumbnails up to date while somebody looks at them. One user only: app
    /// shares it between the panel and the phones.
    fn set_watching(&self, watching: bool);
    /// The list or a thumbnail changed.
    fn events(&self) -> &Events<()>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events;
    use crate::testing::drain;

    #[test]
    fn times_convert_between_the_clocks() {
        let now = (Instant::now(), MediaTime(50_000_000));
        let earlier = now.0.checked_sub(Duration::from_millis(250)).unwrap();
        let later = now.0 + Duration::from_millis(10);
        assert_eq!(MediaTime::from_instant(earlier, now), MediaTime(47_500_000));
        assert_eq!(MediaTime::from_instant(later, now), MediaTime(50_100_000));
        assert_eq!(MediaTime(30).since(MediaTime(10)), Duration::from_micros(2));
        assert_eq!(MediaTime(10).since(MediaTime(30)), Duration::ZERO);
    }

    #[test]
    fn samples_convert_without_wrapping() {
        let pcm = pcm_from_f32(&[0.0, 1.0, -1.0, 7.0, -7.0, 0.5, f32::NAN]);
        assert_eq!(*pcm, [0, 32767, -32767, 32767, -32767, 16384, 0]);
    }

    #[test]
    fn a_slow_listener_misses_no_end_of_a_file() {
        let player = |state, position_sec| {
            PipelineEvent::Player(PlayerStatus {
                state,
                position_sec,
                duration_sec: None,
                error: None,
            })
        };
        use PlaybackState::{Ended, Playing};
        let (send, mut stream) = events();
        for event in [
            player(Playing, 1.0),
            player(Playing, 2.0),
            player(Ended, 3.0),
            player(Playing, 0.0),
            player(Ended, 3.0),
        ] {
            send.send(event);
        }
        for _ in 0..3 {
            send.send(PipelineEvent::Stats(SessionStats::default()));
        }
        let left: Vec<_> = (drain(&mut stream).into_iter())
            .map(|event| match event {
                PipelineEvent::Player(status) => status.state.as_str(),
                PipelineEvent::Stats(_) => "stats",
                _ => "other",
            })
            .collect();
        assert_eq!(left, ["playing", "ended", "playing", "ended", "stats"]);
    }
}
