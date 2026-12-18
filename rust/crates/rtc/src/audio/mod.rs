//! What the computer plays, as an unbroken stream of stereo samples.

mod capture;
mod endpoint;
mod opus;
mod resampler;
mod timeline;

pub use self::opus::{OPUS_BLOCK_FRAMES, OPUS_SAMPLE_RATE, OpusEncoder};
pub use capture::{CaptureHealth, LocalMute, PcmBlock, PcmSpec, Subscription, SystemAudio};
pub use endpoint::{MixFormat, SoundSource};
