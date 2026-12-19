//! Screen and window capture, scaling and hardware H.264 encoding.
//!
//! [`VideoEngine::start`] runs one [`Pipeline`] per receiver: a captured screen or window goes
//! through the graphics card's scaler into its H.264 encoder, and finished pictures arrive in a
//! callback. Pipelines that show the same source share one capture. Nothing is loaded while no
//! pipeline runs, except for a few seconds after the last one.
//!
//! [`sources::sources`] lists what can be captured, [`VideoEngine::thumbnail`] makes small
//! pictures of it.
//!
//! While a pipeline uses a graphics card, the process asks Windows for a timer of 1 ms and, on
//! Windows 11, for keeping it while no window is visible.

mod capture;
mod catalog;
mod clock;
mod comeback;
mod convert;
mod d3d;
mod encoder;
mod error;
mod faults;
pub mod geometry;
pub mod h264;
mod jpeg;
mod ladder;
mod mf;
mod outlet;
mod pacing;
mod pipeline;
mod recovery;
mod signal;
pub mod sources;
#[cfg(test)]
mod tests;
mod warm;
mod worker;

pub use capture::CaptureTarget;
pub use catalog::EncoderInfo;
pub use clock::Timestamp;
pub use d3d::{Adapter, AdapterId, adapters};
pub use encoder::{Profile, RateControl};
pub use error::VideoError;
pub use h264::StreamConfig;
pub use pacing::Pacing;
pub use pipeline::{
    AccessUnit, EncoderChoice, Pipeline, PipelineSpec, Stats, VideoEngine, VideoEvent, VideoParams,
};
