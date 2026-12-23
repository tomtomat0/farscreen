//! Media queue, probing, subtitles and conversion.
//!
//! - [`Library`]: the queue of files, which implements `MediaLibrary` of core.
//! - [`probe`]: container parsers that name codecs as ffprobe does, since the drivers compare
//!   those names, and the merge of ffprobe's own answer.
//! - [`subtitles`]: subtitle files next to a film, turned into WebVTT.
//! - `convert`, `tools` and `prepare`: ffmpeg and delivery to receivers (package 15).
//! - [`decoder_factory`]: files that Windows cannot decode, decoded by ffmpeg for the engine. On
//!   Linux it decodes every file the engine plays.

#![deny(unsafe_code)]
#![deny(clippy::await_holding_refcell_ref)]

mod convert;
pub mod formats;
pub mod languages;
mod library;
mod parse_audio;
mod parse_misc;
mod parse_mkv;
mod parse_mp4;
mod prepare;
pub mod probe;
pub mod queue;
pub mod source;
pub mod subtitles;
mod tools;

pub use library::{Decodable, DecodeProbe, Decoded, Library, MediaDeps, MediaOptions};
// The decoder types are core's contract (5.2); they are named here too for callers of media.
pub use tools::decode::{
    DecodeRequest, DecoderFactory, FfmpegDecoder, Nv12Frame, PCM_CHANNELS, PCM_RATE, PcmChunk,
    decoder_factory,
};
