//! Decoding a file with ffmpeg for the engine, when Windows cannot (section 5.2, item 4).
//!
//! media starts ffmpeg and implements [`FileDecoder`]; app hands media's [`DecoderFactory`] to
//! engine, which calls it on a thread of its own. So neither crate depends on the other. Unlike the
//! rest of the contract these are `Send`: they live on media threads, never on the core thread.

use std::io;
use std::path::PathBuf;
use std::sync::Arc;

/// What to decode, taken from a `FileInput` with `ffmpeg` set.
#[derive(Debug, Clone, PartialEq)]
pub struct DecodeRequest {
    /// The ffmpeg to use, by its full path.
    pub ffmpeg: PathBuf,
    /// The file.
    pub path: PathBuf,
    /// Where to begin, in seconds from the start of the file.
    pub start_sec: f64,
    /// Decode the sound.
    pub sound: bool,
    /// Decode the pictures.
    pub picture: bool,
}

/// Sound samples: s16, interleaved stereo at [`PcmChunk::RATE`].
#[derive(Debug, Clone, PartialEq)]
pub struct PcmChunk {
    /// Position of the first sample, in seconds from the start of the file.
    pub at_sec: f64,
    /// Left and right in turn.
    pub samples: Vec<i16>,
}

impl PcmChunk {
    /// Sample pairs per second.
    pub const RATE: u32 = 48_000;
    /// Channels, interleaved.
    pub const CHANNELS: u32 = 2;
}

/// One picture in NV12 with square pixels and even sides.
#[derive(Debug, Clone, PartialEq)]
pub struct Nv12Frame {
    /// Position, in seconds from the start of the file.
    pub at_sec: f64,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// The luma plane (`width` bytes a row), then U and V interleaved at half size.
    pub data: Vec<u8>,
}

/// An open file. Every call may block (ffmpeg decodes, a seek starts it again), so the engine
/// calls it on a thread of its own, never on the control thread. Dropping it ends ffmpeg.
pub trait FileDecoder: Send {
    /// Up to `max_frames` sample pairs; `None` at the end of the sound, or when none was asked
    /// for. Stamps count from the position of the last open or seek.
    fn read_pcm(&mut self, max_frames: usize) -> io::Result<Option<PcmChunk>>;
    /// The next picture; `None` at the end, or when none was asked for.
    fn read_picture(&mut self) -> io::Result<Option<Nv12Frame>>;
    /// Goes on from `at_sec`, in seconds from the start of the file.
    fn seek(&mut self, at_sec: f64) -> io::Result<()>;
    /// Width, height and pictures per second, when there are pictures.
    fn picture_format(&self) -> Option<(u32, u32, f64)>;
}

/// Opens a [`FileDecoder`]. Fails when the file has no picture although one was asked for.
pub type DecoderFactory =
    Arc<dyn Fn(&DecodeRequest) -> io::Result<Box<dyn FileDecoder>> + Send + Sync>;
