//! Screen and window capture, scaling and hardware H.264 encoding.
//!
//! [`VideoEngine::start`] runs one [`Pipeline`] per receiver: a captured screen or window goes
//! through the graphics card's scaler into its H.264 encoder, and finished pictures arrive in a
//! callback. Pipelines that show the same source share one capture. In place of a capture, a
//! producer like a player for files can push its own pictures through a [`FrameFeed`].
//!
//! The engine holds nothing while no pipeline runs, except for the encoder of the last one, for
//! ten seconds. Graphics drivers stay loaded after that, see [`VideoEngine`].
//!
//! [`sources::sources`] lists what can be captured, [`VideoEngine::thumbnail`] makes small
//! pictures of it, and [`VideoEngine::snapshot`] of what a pipeline captures.
//!
//! On Windows, pipelines need a graphics card for scaling, also with the software encoder.
//! Computers and virtual machines that have only Microsoft's software renderer cannot run them.
//!
//! While a pipeline uses a hardware encoder, the process asks Windows for a timer of 1 ms and, on
//! Windows 11, for keeping it while no window is visible.
//!
//! On Linux, pictures come from an X server and are scaled by the processor, so no graphics card is
//! needed. Encoders are elements of GStreamer: those of graphics cards, then x264 and OpenH264. Each
//! has to encode a test picture before it is used.

mod capture;
mod catalog;
mod clock;
mod comeback;
mod convert;
#[cfg(windows)]
mod d3d;
mod encoder;
mod error;
mod faults;
mod feed;
pub mod geometry;
#[cfg(target_os = "linux")]
mod gst;
pub mod h264;
mod jpeg;
mod ladder;
#[cfg(target_os = "linux")]
mod memory;
#[cfg(windows)]
mod mf;
#[cfg(windows)]
mod mfapi;
mod outlet;
mod pacing;
mod pipeline;
mod planes;
#[cfg(target_os = "linux")]
pub mod portal;
mod recovery;
mod signal;
pub mod sources;
#[cfg(test)]
mod tests;
mod warm;
mod worker;
#[cfg(target_os = "linux")]
mod x11;

// The same names on both systems for the graphics device and the media library.
#[cfg(windows)]
use {d3d as device, mf as media};
#[cfg(target_os = "linux")]
use {gst as media, memory as device};

pub use capture::CaptureTarget;
pub use catalog::EncoderInfo;
pub use clock::Timestamp;
pub use device::{Adapter, AdapterId, adapters};
pub use encoder::{Profile, RateControl};
pub use error::VideoError;
#[cfg(windows)]
pub use feed::CardPicture;
pub use feed::{Colors, FeedPicture, FrameFeed, Matrix, Nv12};
pub use h264::StreamConfig;
pub use pacing::Pacing;
#[cfg(windows)]
pub use pipeline::GraphicsDevice;
pub use pipeline::{
    AccessUnit, EncoderChoice, Pipeline, PipelineSource, PipelineSpec, Shape, Stats, VideoEngine,
    VideoEvent, VideoParams,
};
pub use sources::Snapshot;
