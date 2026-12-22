//! Reading media files, encoding AAC and making JPEG pictures, all with parts of Windows.
//!
//! [`FileReader`] decodes sound and pictures of a file, [`AacEncoder`] encodes sound for streams,
//! [`jpeg()`] scales and packs a picture.
//!
//! COM stays up until the process ends, once any of them was used.

mod aac;
mod error;
mod jpeg;
mod mf;
mod mfapi;
mod reader;

pub use aac::{AAC_FRAME, AacEncoder};
pub use error::CodecError;
pub use jpeg::{Pixels, jpeg};
pub use reader::{
    ColorMatrix, FileInfo, FileReader, Next, Picture, PictureFormat, Sound, SoundFormat, Track,
    Wanted,
};
