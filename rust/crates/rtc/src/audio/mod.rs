//! Sound as unbroken streams of stereo samples in real time: what the computer plays, or a file.

#[cfg(windows)]
mod apartment;
mod capture;
mod endpoint;
mod feed;
mod format;
#[cfg(all(test, target_os = "linux"))]
mod live;
mod mute;
mod opus;
#[cfg_attr(windows, path = "priority/windows.rs")]
#[cfg_attr(target_os = "linux", path = "priority/linux.rs")]
mod priority;
#[cfg(target_os = "linux")]
mod pulse;
mod resampler;
mod source;
mod timeline;

pub use self::opus::{OPUS_BLOCK_FRAMES, OPUS_SAMPLE_RATE, OpusEncoder};
pub use capture::SystemAudio;
pub use endpoint::SoundSource;
pub use feed::PcmFeed;
pub use format::MixFormat;
pub use mute::LocalMute;
pub use source::{CaptureHealth, PcmBlock, PcmSink, PcmSource, PcmSpec, Subscription};
