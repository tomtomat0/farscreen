//! Screen and window capture, scaling and hardware H.264 encoding.
//!
//! [`VideoEngine::start`] runs one [`Pipeline`] per receiver: a captured screen or window goes
//! through the graphics card's scaler into its H.264 encoder, and finished pictures arrive in a
//! callback. Pipelines that show the same source share one capture. Nothing is loaded while no
//! pipeline runs.

mod capture;
mod clock;
mod convert;
mod d3d;
mod encoder;
mod error;
pub mod geometry;
pub mod h264;
mod mf;
mod pacing;
mod pipeline;
mod signal;
mod worker;

pub use capture::CaptureTarget;
pub use clock::Timestamp;
pub use d3d::{Adapter, AdapterId, adapters};
pub use encoder::{EncoderInfo, Profile, RateControl};
pub use error::VideoError;
pub use h264::StreamConfig;
pub use pacing::Pacing;
pub use pipeline::{
    AccessUnit, EncoderChoice, Pipeline, PipelineSpec, Stats, VideoEngine, VideoEvent, VideoParams,
};
