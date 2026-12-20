//! Live fMP4, MPEG-TS and HLS over HTTP, made from the H.264 and AAC of the engine.
//!
//! - [`LiveStreams`]: the [`LiveStreamService`](farscreen_core::LiveStreamService).
//! - [`packets`]: pictures and sound into container packets on one timeline.
//! - [`fmp4`], [`ts`], [`hls`]: the writers, pure and synchronous.

#![forbid(unsafe_code)]
#![deny(clippy::await_holding_refcell_ref)]

pub mod aac;
mod broadcast;
pub mod fmp4;
pub mod h264;
pub mod hls;
pub mod packets;
mod service;
pub mod ts;
mod web;

pub use broadcast::Broadcaster;
pub use service::{LiveDeps, LiveOptions, LiveStreams};
