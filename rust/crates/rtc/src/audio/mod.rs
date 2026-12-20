//! Sound as unbroken streams of stereo samples in real time: what the computer plays, or a file.

mod apartment;
mod capture;
mod endpoint;
mod feed;
mod mute;
mod opus;
mod resampler;
mod source;
mod timeline;

pub use self::opus::{OPUS_BLOCK_FRAMES, OPUS_SAMPLE_RATE, OpusEncoder};
pub use capture::SystemAudio;
pub use endpoint::{MixFormat, SoundSource};
pub use feed::PcmFeed;
pub use mute::LocalMute;
pub use source::{CaptureHealth, PcmBlock, PcmSink, PcmSource, PcmSpec, Subscription};
