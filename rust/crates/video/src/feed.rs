//! Pictures that a producer makes itself, like a player for files, in place of a capture.

#[cfg(windows)]
use std::any::Any;
use std::fmt;
use std::sync::Arc;

#[cfg(windows)]
use ::windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use bytes::Bytes;
use parking_lot::Mutex;

use crate::capture::next_id;
use crate::clock::Timestamp;
use crate::error::{Result, VideoError};
use crate::geometry::Size;
use crate::planes::Planes;
use crate::signal::Signal;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
pub(crate) use self::linux::Uploader;
#[cfg(windows)]
pub use self::windows::CardPicture;
#[cfg(windows)]
pub(crate) use self::windows::Uploader;

/// The largest edge that Direct3D 11 takes. More than any encoder does.
const MAX_EDGE: u32 = 16_384;

/// How the numbers of an NV12 picture stand for colours. Films up to 576 lines usually use BT.601,
/// larger ones BT.709.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Colors {
    pub matrix: Matrix,
    /// 0 to 255 in place of 16 to 235. Many phones record that way.
    pub full_range: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Matrix {
    Bt601,
    #[default]
    Bt709,
}

/// What the numbers of a picture mean.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PixelFormat {
    Bgra,
    Nv12(Colors),
}

/// An NV12 picture in ordinary memory: the rows of brightness, then half as many rows of colour.
pub struct Nv12 {
    pub data: Bytes,
    /// Bytes from one row to the next.
    pub stride: u32,
    /// Rows of brightness in `data`. Decoders often add some below the picture (1088 for 1080).
    pub rows: u32,
    /// The picture itself, from the top left.
    pub width: u32,
    pub height: u32,
    pub colors: Colors,
}

/// One picture for a [`FrameFeed`].
pub struct FeedPicture {
    time: Timestamp,
    size: Size,
    format: PixelFormat,
    content: Content,
}

enum Content {
    Memory(Planes),
    #[cfg(windows)]
    Card {
        texture: ID3D11Texture2D,
        slice: u32,
        _keep: Option<Box<dyn Any + Send + Sync>>,
    },
}

// Textures are free-threaded, and contexts are only used with multithread protection.
#[cfg(windows)]
unsafe impl Send for Content {}
#[cfg(windows)]
unsafe impl Sync for Content {}

impl FeedPicture {
    /// `time` is when the picture is to be shown, on the clock of [`Timestamp::now`] like the
    /// sound that belongs to it. It becomes [`AccessUnit::time`](crate::AccessUnit::time).
    pub fn nv12(time: Timestamp, picture: Nv12) -> Result<Self> {
        let Nv12 {
            data,
            stride,
            rows,
            width,
            height,
            colors,
        } = picture;
        let wrong = |what| Err(VideoError::BadPicture(what));
        if width == 0 || height == 0 || stride > MAX_EDGE || rows > MAX_EDGE {
            return wrong("its size is out of range");
        }
        if !rows.is_multiple_of(2) || width.next_multiple_of(2) > stride || height > rows {
            return wrong("stride and rows do not fit its size");
        }
        let planes = Planes {
            data,
            stride: stride as usize,
            size: Size::new(width.next_multiple_of(2), rows),
            nv12: true,
        };
        if planes.data.len() < planes.needed() {
            return wrong("it has too few bytes");
        }
        Ok(Self {
            time,
            size: Size::new(width, height),
            format: PixelFormat::Nv12(colors),
            content: Content::Memory(planes),
        })
    }
}

/// A picture in a feed.
pub(crate) struct Fed {
    /// Unique among all pictures, also captured ones.
    pub id: u64,
    pub picture: FeedPicture,
    pub arrived: Timestamp,
}

impl Fed {
    pub fn time(&self) -> Timestamp {
        self.picture.time
    }

    /// The same picture without a hold on any graphics card.
    pub fn settled(self: &Arc<Self>) -> Result<Arc<Self>> {
        if matches!(self.picture.content, Content::Memory(_)) {
            return Ok(Arc::clone(self));
        }
        let FeedPicture {
            time, size, format, ..
        } = self.picture;
        let content = Content::Memory(self.picture.in_memory()?);
        Ok(Arc::new(Self {
            id: self.id,
            arrived: self.arrived,
            picture: FeedPicture {
                time,
                size,
                format,
                content,
            },
        }))
    }
}

/// Takes pictures from a producer to the pipelines that show it as
/// [`PipelineSource::Frames`](crate::PipelineSource::Frames). Cheap to clone.
///
/// The producer sets the pace: a picture leaves as soon as it is pushed, though never much more
/// often than [`VideoParams::fps`](crate::VideoParams::fps). There is no queue. When the encoder
/// is behind, the newest picture takes the place of one that still waits. While nothing is pushed
/// for an eighth of a second or longer, pipelines repeat the last picture by themselves.
#[derive(Clone, Default)]
pub struct FrameFeed {
    shared: Arc<Shared>,
}

#[derive(Default)]
struct Shared {
    latest: Mutex<Option<Arc<Fed>>>,
    listeners: Mutex<Vec<(u64, Arc<Signal>)>>,
}

impl fmt::Debug for FrameFeed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("FrameFeed")
    }
}

impl FrameFeed {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns at once; the work is done by the pipelines. Times should increase.
    pub fn push(&self, picture: FeedPicture) {
        let fed = Arc::new(Fed {
            id: next_id(),
            picture,
            arrived: Timestamp::now(),
        });
        let old = self.shared.latest.lock().replace(fed);
        for (_, signal) in self.shared.listeners.lock().iter() {
            signal.set();
        }
        // Can free megabytes or call the producer's code, so not under a lock.
        drop(old);
    }

    pub(crate) fn latest(&self) -> Option<Arc<Fed>> {
        self.shared.latest.lock().clone()
    }

    /// Takes the newest picture off its graphics card, for standby.
    pub(crate) fn settle(&self) {
        let Some(latest) = self.latest() else { return };
        let settled = latest.settled();
        if let Err(err) = &settled {
            tracing::warn!(%err, "the producer's picture is lost");
        }
        let mut now = self.shared.latest.lock();
        if now.as_ref().is_some_and(|now| now.id == latest.id) {
            *now = settled.ok();
        }
        drop(now);
    }

    /// Sets `signal` for every new picture until the result is dropped.
    pub(crate) fn subscribe(&self, signal: Arc<Signal>) -> FeedSubscription {
        let key = next_id();
        self.shared.listeners.lock().push((key, signal));
        FeedSubscription {
            feed: self.clone(),
            key,
        }
    }
}

pub(crate) struct FeedSubscription {
    pub feed: FrameFeed,
    key: u64,
}

impl Drop for FeedSubscription {
    fn drop(&mut self) {
        let mut listeners = self.feed.shared.listeners.lock();
        listeners.retain(|(key, _)| *key != self.key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nv12(width: u32, height: u32, stride: u32, rows: u32, length: usize) -> Result<()> {
        let picture = Nv12 {
            data: Bytes::from(vec![0; length]),
            stride,
            rows,
            width,
            height,
            colors: Colors::default(),
        };
        FeedPicture::nv12(Timestamp(0), picture).map(|_| ())
    }

    #[test]
    fn pictures_that_do_not_fit_their_memory_are_refused() {
        assert!(nv12(1920, 1080, 1920, 1088, 1920 * 1632).is_ok());
        assert!(nv12(1920, 1080, 2048, 1080, 2048 * 1620).is_ok());
        // The last row may end with the picture.
        assert!(nv12(1920, 1080, 2048, 1080, 2048 * 1619 + 1920).is_ok());
        assert!(nv12(1920, 1080, 2048, 1080, 2048 * 1619 + 1919).is_err());
        assert!(nv12(1919, 1079, 1920, 1080, 1920 * 1620).is_ok());
        assert!(nv12(1921, 1080, 1921, 1080, 1 << 22).is_err());
        assert!(nv12(1920, 1080, 1919, 1080, 1 << 22).is_err());
        assert!(nv12(1920, 1081, 1920, 1080, 1 << 22).is_err());
        assert!(nv12(1920, 1079, 1920, 1079, 1 << 22).is_err());
        assert!(nv12(0, 1080, 1920, 1080, 1 << 22).is_err());
        assert!(nv12(u32::MAX, 2, u32::MAX, 2, 100).is_err());
        assert!(nv12(2, 2, 2, u32::MAX - 1, 100).is_err());
    }

    #[test]
    fn only_the_newest_picture_is_kept() {
        let feed = FrameFeed::new();
        assert!(feed.latest().is_none());
        let data = Bytes::from(vec![0; 6]);
        for n in 0..3 {
            let picture = Nv12 {
                data: data.clone(),
                stride: 2,
                rows: 2,
                width: 2,
                height: 2,
                colors: Colors::default(),
            };
            feed.push(FeedPicture::nv12(Timestamp(n), picture).unwrap());
        }
        assert_eq!(feed.latest().unwrap().time(), Timestamp(2));
        let subscription = feed.subscribe(Arc::new(Signal::new().unwrap()));
        assert_eq!(feed.shared.listeners.lock().len(), 1);
        drop(subscription);
        assert!(feed.shared.listeners.lock().is_empty());
    }
}
