//! Reading media files, encoding AAC and making JPEG pictures, on Windows all with parts of it.
//!
//! [`FileReader`] decodes sound and pictures of a file, [`AacEncoder`] encodes sound for streams,
//! [`jpeg()`] scales and packs a picture.
//!
//! On Windows, COM stays up until the process ends, once any of them was used. On Linux, GStreamer
//! encodes AAC, and files other than AIFF are left to ffmpeg.

mod aac;
mod error;
mod jpeg;
#[cfg(windows)]
mod mf;
#[cfg(windows)]
mod mfapi;
mod reader;

pub use aac::{AAC_FRAME, AacEncoder};
pub use error::CodecError;
pub use jpeg::{Pixels, jpeg};
pub use reader::{
    ColorMatrix, FileInfo, FileReader, Next, Picture, PictureFormat, Sound, SoundFormat, Track,
    Wanted,
};
