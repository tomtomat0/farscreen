//! Reading media files.

mod aiff;
#[cfg(windows)]
mod layout;
#[cfg(any(windows, test))]
mod mp4;
mod shared;
mod sound;
#[cfg(windows)]
mod source_reader;
mod worker;

use std::fmt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;

use crate::error::Result;
use shared::{LIMIT, Shared};

/// Decodes the first sound track and the first picture track of a file ahead of time, on a thread
/// of its own. Can be used from several threads.
///
/// Every time counts from the start of the file. Reading goes on by itself until about a second of
/// sound and three pictures are waiting. Where Windows gives no answer for 5 s, the reader ends
/// with [`CodecError::NoAnswer`](crate::CodecError::NoAnswer), so nothing here waits for longer.
/// Dropping the reader never waits.
///
/// On Linux this only reads AIFF. Every other file gives
/// [`CodecError::Unsupported`](crate::CodecError::Unsupported), because ffmpeg plays it.
pub struct FileReader {
    info: FileInfo,
    shared: Arc<Shared>,
}

/// What is to be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Wanted {
    /// Decode the sound.
    pub sound: bool,
    /// Decode the pictures.
    pub picture: bool,
}

impl Wanted {
    /// Sound and pictures.
    pub const ALL: Self = Self {
        sound: true,
        picture: true,
    };
}

/// What a file has, as far as Windows can decode it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FileInfo {
    /// What the file says. Files without a container, like `.aac`, only have a guess.
    pub duration: Option<Duration>,
    /// The first sound track.
    pub sound: Track<SoundFormat>,
    /// The first picture track. Cover art of music files is not one.
    pub picture: Track<PictureFormat>,
}

impl FileInfo {
    /// Everything in the file can be decoded here.
    pub fn is_playable(&self) -> bool {
        let (sound, picture) = (self.sound.ready(), self.picture.ready());
        let failed = self.sound == Track::Unreadable || self.picture == Track::Unreadable;
        !failed && (sound.is_some() || picture.is_some())
    }
}

/// One track of sound or pictures.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Track<T> {
    /// The file has none, it was not asked for, or Windows does not even know this kind of track.
    /// So compare with what the container says before playing a film as sound only.
    Missing,
    /// There is one, but Windows has no decoder for it or the decoder returns nothing.
    Unreadable,
    /// Its beginning was decoded.
    Ready(T),
}

impl<T> Track<T> {
    /// The format, when the track can be read.
    pub fn ready(&self) -> Option<&T> {
        match self {
            Self::Ready(format) => Some(format),
            _ => None,
        }
    }
}

/// How decoded sound comes: always stereo, as 32-bit floating point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SoundFormat {
    /// That of the file. It never changes while reading.
    pub sample_rate: u32,
}

/// How decoded pictures come: always NV12.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PictureFormat {
    /// Always even, like the height.
    pub width: u32,
    /// Upright, after any turn the file asks for.
    pub height: u32,
    /// Shape of one pixel, as width and height. Not 1 to 1 for films from DVDs, for example.
    pub pixel_shape: (u32, u32),
    /// How to turn the pixels into RGB.
    pub matrix: ColorMatrix,
    /// Black is 0 and not 16.
    pub full_range: bool,
    /// What the file claims. Media Foundation is often wrong about Matroska files.
    pub frames_per_second: Option<f64>,
}

/// How the colours were turned into brightness and colour difference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorMatrix {
    /// Standard definition, and the guess when a file says nothing.
    Bt601,
    /// High definition.
    Bt709,
    /// Ultra high definition.
    Bt2020,
}

/// Interleaved stereo, -1 to 1.
#[derive(Clone, PartialEq)]
pub struct Sound {
    /// When its first sample is to be heard.
    pub time: Duration,
    /// The file's own rate: nothing is resampled.
    pub sample_rate: u32,
    /// Left and right in turn.
    pub samples: Vec<f32>,
}

impl Sound {
    /// How long it is to be heard.
    pub fn duration(&self) -> Duration {
        sound::duration(self.samples.len() / 2, self.sample_rate)
    }
}

impl fmt::Debug for Sound {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (time, pairs) = (self.time, self.samples.len() / 2);
        write!(f, "Sound({time:?}, {pairs} at {} Hz)", self.sample_rate)
    }
}

/// NV12, upright, without gaps between the rows: `width * height` bytes of brightness, then half as many of
/// colour.
#[derive(Clone, PartialEq)]
pub struct Picture {
    /// When it is to be shown. It stays until the next one.
    pub time: Duration,
    /// Can change from one picture to the next.
    pub format: PictureFormat,
    /// NV12 without gaps: brightness rows of `width` bytes, then half as many rows of colour.
    pub data: Bytes,
}

impl fmt::Debug for Picture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (time, format) = (self.time, &self.format);
        write!(f, "Picture({time:?}, {}x{})", format.width, format.height)
    }
}

/// The answer to a read.
#[derive(Debug, Clone, PartialEq)]
pub enum Next<T> {
    /// The next piece, in order.
    Ready(T),
    /// Nothing is decoded yet.
    NotYet,
    /// The track is over, or it is not read. After a seek there may be more.
    End,
}

impl FileReader {
    /// Finds out what of this file Windows can decode, by decoding the beginning. The extension
    /// of the name does not matter, and a codec that is only said to work is not believed.
    ///
    /// A file without anything readable gives
    /// [`CodecError::Unsupported`](crate::CodecError::Unsupported). Blocks, usually well below a
    /// second.
    ///
    /// Tracks that Windows does not know at all are [`Track::Missing`]: Media Foundation does not
    /// list an FFV1 picture track in Matroska, for example. So a film can look like sound only;
    /// compare with what the container parser found.
    pub fn probe(path: &Path) -> Result<FileInfo> {
        Ok(Self::open(path, Wanted::ALL)?.info)
    }

    /// Returns when the beginning of every wanted track is decoded, usually well below a second.
    /// Tracks that cannot be read are left out, see [`info`](Self::info); it fails when nothing
    /// is left.
    pub fn open(path: &Path, wanted: Wanted) -> Result<Self> {
        let shared = Arc::new(Shared::new(LIMIT));
        worker::start(path, wanted, shared.clone())?;
        Self::when_open(shared)
    }

    fn when_open(shared: Arc<Shared>) -> Result<Self> {
        match shared.wait_for_info() {
            Ok(info) => Ok(Self { info, shared }),
            Err(err) => {
                shared.stop();
                Err(err)
            }
        }
    }

    /// What [`open`](Self::open) found.
    pub fn info(&self) -> &FileInfo {
        &self.info
    }

    /// The next piece of sound. Waits for it up to `wait`.
    pub fn sound(&self, wait: Duration) -> Result<Next<Sound>> {
        self.shared.next(wait, |state| &mut state.sound)
    }

    /// The next picture. Waits for it up to `wait`.
    pub fn picture(&self, wait: Duration) -> Result<Next<Picture>> {
        self.shared.next(wait, |state| &mut state.picture)
    }

    /// Goes on at `to`. Returns at once; from now on only what belongs there is returned: sound
    /// that begins exactly at `to`, and first the picture that is shown at that moment, whose
    /// time can be earlier.
    pub fn seek(&self, to: Duration) {
        self.shared.seek(to);
    }
}

impl Drop for FileReader {
    fn drop(&mut self) {
        self.shared.stop();
    }
}

#[cfg(test)]
mod tests;
