//! Receives the pictures of a PipeWire node through GStreamer's `pipewiresrc`.
//!
//! Only pictures in ordinary memory are agreed on. Every desktop has to offer them, and a picture
//! that stays on the graphics card may have a layout that only the card can read. Each one is
//! copied: PipeWire has few buffers, and the desktop waits when they are held.

use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::sync::Arc;
use std::time::Duration;

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use gstreamer_video::VideoFormat;
use parking_lot::Mutex;
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;
use tokio::sync::Notify;

use super::Picture;
use crate::clock::Timestamp;
use crate::device::Pool;
use crate::error::{Context, Result, VideoError};
use crate::geometry::{Rect, Size};
use crate::media::{Runtime, set, shut};

/// One buffer holds the newest picture, one is filled, and pipelines may still read others.
const BUFFERS: usize = 6;
/// The time on a picture counts if it is not older than this.
const PLAUSIBLE: Duration = Duration::from_secs(1);
/// How long the end of a stream may take.
const CLOSE: Duration = Duration::from_secs(2);
/// The kind of memory that is a DMA-BUF, from `gst/allocators/gstdmabuf.h`.
const ON_CARD: &str = "dmabuf";
const SOURCE: &str = "pipewiresrc";

/// The error for a system without the plugin, which is a package of its own nearly everywhere.
pub(super) fn check_installed() -> Result<()> {
    let _runtime = Runtime::enter()?;
    match gst::ElementFactory::find(SOURCE) {
        Some(_) => Ok(()),
        None => Err(VideoError::Missing("GStreamer's plugin for PipeWire")),
    }
}

/// Pictures of one node, from when it is opened until it is dropped.
pub(super) struct Stream {
    pipeline: gst::Pipeline,
    sink: gst_app::AppSink,
    end: Arc<Mutex<Option<String>>>,
    /// The connection to PipeWire. The element works on a copy of it.
    _remote: OwnedFd,
    /// Dropped last.
    _runtime: Runtime,
}

impl Stream {
    /// `wake` is told about every new picture and about the end. The source may have another size
    /// than the wanted one. Blocks until PipeWire answers.
    pub fn open(
        remote: OwnedFd,
        node: u32,
        wanted: Option<Size>,
        wake: Arc<Notify>,
    ) -> Result<Self> {
        const WHAT: &str = "receive the screen";
        let runtime = Runtime::enter()?;
        let source = gst::ElementFactory::make(SOURCE).build().context(WHAT)?;
        for name in ["fd", "path", "stream-properties"] {
            if source.find_property(name).is_none() {
                return Err(VideoError::System {
                    what: WHAT,
                    detail: format!("this version of \"{SOURCE}\" has no \"{name}\""),
                });
            }
        }
        source.set_property("fd", remote.as_raw_fd());
        // Marked as old, but the number of a node is all that the portal tells.
        source.set_property("path", node.to_string());
        set(&source, "client-name", "Farscreen");
        // When the shared window is closed, PipeWire would look for something else to show, which
        // could be a camera.
        let stay = gst::Structure::builder("properties")
            .field("media.role", "Screen")
            .field("node.dont-reconnect", "true")
            .field("node.dont-fallback", "true")
            .field("node.dont-move", "true")
            .build();
        source.set_property("stream-properties", &stay);

        let formats = ["BGRx", "BGRA", "RGBx", "RGBA"];
        let any = gst::Structure::builder("video/x-raw")
            .field("format", gst::List::new(formats))
            .build();
        let mut caps = gst::Caps::builder_full();
        if let Some(size) = wanted {
            let mut first = any.clone();
            first.set("width", size.width as i32);
            first.set("height", size.height as i32);
            caps = caps.structure(first);
        }
        let caps = caps.structure(any).build();
        let end = Arc::new(Mutex::new(None));
        let ended = |what: String, end: &Mutex<Option<String>>, wake: &Notify| {
            // The first one is the cause of the others.
            end.lock().get_or_insert(what);
            wake.notify_one();
        };
        let news = Arc::clone(&wake);
        let (over, news_of_end) = (Arc::clone(&end), Arc::clone(&wake));
        let callbacks = gst_app::AppSinkCallbacks::builder()
            // The picture stays in the sink until it is wanted, and a newer one takes its place.
            .new_sample(move |_| {
                news.notify_one();
                Ok(gst::FlowSuccess::Ok)
            })
            .eos(move |_| ended("the stream has ended".into(), &over, &news_of_end));
        let sink = gst_app::AppSink::builder()
            .caps(&caps)
            .sync(false)
            .async_(false)
            .enable_last_sample(false)
            .max_buffers(1)
            .drop(true)
            .callbacks(callbacks.build())
            .build();

        let pipeline = gst::Pipeline::new();
        pipeline
            .add_many([&source, sink.upcast_ref()])
            .context(WHAT)?;
        source.link(&sink).context(WHAT)?;
        // With this clock and from this beginning on, times are those of CLOCK_MONOTONIC.
        pipeline.use_clock(Some(&gst::SystemClock::obtain()));
        pipeline.set_start_time(gst::ClockTime::NONE);
        pipeline.set_base_time(gst::ClockTime::ZERO);
        let over = Arc::clone(&end);
        if let Some(bus) = pipeline.bus() {
            // Errors arrive at once, and nothing piles up on the bus.
            bus.set_sync_handler(move |_, message| {
                if let gst::MessageView::Error(err) = message.view() {
                    let detail = match err.debug() {
                        Some(debug) => format!("{} ({debug})", err.error()),
                        None => err.error().to_string(),
                    };
                    ended(detail, &over, &wake);
                }
                gst::BusSyncReply::Drop
            });
        }
        // From here on, dropping it ends the stream.
        let stream = Self {
            pipeline,
            sink,
            end,
            _remote: remote,
            _runtime: runtime,
        };
        if let Err(err) = stream.pipeline.set_state(gst::State::Playing) {
            // What the element said about it is more use than "failed".
            return Err(VideoError::System {
                what: WHAT,
                detail: stream.end().unwrap_or_else(|| err.to_string()),
            });
        }
        Ok(stream)
    }

    /// Why no more pictures come.
    pub fn end(&self) -> Option<String> {
        self.end.lock().clone()
    }

    /// The newest picture, if there is one that was not taken yet.
    pub fn take(&self) -> Option<gst::Sample> {
        self.sink.try_pull_sample(gst::ClockTime::ZERO)
    }
}

/// Returns when PipeWire has ended or has closed this connection. `pipewiresrc` need not say so: the one
/// of 1.0.5 goes on waiting for pictures. Needs a runtime of tokio.
pub(super) async fn lost(remote: impl AsFd) {
    let remote = remote.as_fd();
    // SAFETY: the connection stays open while it is borrowed, and `watched` ends before that.
    let watched = unsafe { AsyncFd::register_with_interest(remote, Interest::READABLE) };
    let watched = match watched {
        Ok(watched) => watched,
        Err(err) => {
            let err = std::io::Error::from(err);
            tracing::warn!(%err, "the end of PipeWire will not be noticed");
            return std::future::pending().await;
        }
    };
    // Nothing is read here. That something came to read is news for the element only.
    while let Ok(mut state) = watched.readable().await {
        if state.ready().is_read_closed() {
            return;
        }
        state.clear_ready();
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        shut(&self.pipeline, "a stream of the screen", CLOSE);
    }
}

/// What became of a sample.
pub(super) enum Taken {
    Picture(Picture),
    /// Every buffer is in use; trying again a moment later helps.
    Busy,
    /// There is no picture in it.
    Nothing,
    /// This desktop's pictures cannot be read at all.
    Unreadable(VideoError),
}

/// Copies pictures out of the buffers of PipeWire.
pub(super) struct Copier {
    buffers: Pool<Vec<u8>>,
}

impl Copier {
    pub fn new() -> Self {
        Self {
            buffers: Pool::new(BUFFERS),
        }
    }

    pub fn copy(&self, sample: &gst::Sample) -> Taken {
        let (Some(buffer), Some(caps)) = (sample.buffer(), sample.caps()) else {
            return Taken::Nothing;
        };
        // Some desktops send such a buffer when only the pointer has moved.
        if buffer.flags().contains(gst::BufferFlags::CORRUPTED) || buffer.size() == 0 {
            return Taken::Nothing;
        }
        // The element takes these without being asked to, and nobody says how the card has arranged
        // the pixels. Read like ordinary memory they could be a jumble.
        if buffer.n_memory() > 0 && buffer.peek_memory(0).is_type(ON_CARD) {
            return Taken::Unreadable(VideoError::System {
                what: "read the pictures of the screen",
                detail: "the desktop hands them out only on the graphics card".into(),
            });
        }
        let picture = gst_video::VideoInfo::from_caps(caps)
            .context("read the format of the screen")
            .and_then(|info| {
                let mut target = match self.buffers.take(|| Ok(Vec::new()))? {
                    Some(target) => target,
                    None => return Ok(None),
                };
                let data = buffer.map_readable().context("read a picture")?;
                let mut layout = Layout::of(buffer, &info, data.len())?;
                if info.has_alpha() && buffer.meta::<gst_video::VideoCropMeta>().is_none() {
                    layout.trim(&data);
                }
                layout.copy(&data, &mut target)?;
                let time = stamp(buffer.pts(), Timestamp::now());
                let size = layout.size();
                let data = bytes::Bytes::from_owner(target);
                let stride = size.width as usize * 4;
                Ok(Some(Picture::captured(data, size, stride, time)))
            });
        match picture {
            Ok(Some(picture)) => Taken::Picture(picture),
            Ok(None) => Taken::Busy,
            Err(err) => {
                tracing::debug!(%err, "a picture of the screen cannot be used");
                Taken::Nothing
            }
        }
    }
}

/// When the desktop drew it, if it says so, else now.
fn stamp(time: Option<gst::ClockTime>, now: Timestamp) -> Timestamp {
    let time = time.map(|time| Timestamp((time.nseconds() / 100) as i64));
    time.filter(|time| *time <= now && now.since(*time) < PLAUSIBLE)
        .unwrap_or(now)
}

/// Where the picture is in a buffer.
#[derive(Debug, PartialEq, Eq)]
struct Layout {
    offset: usize,
    stride: usize,
    /// The part that counts. A desktop may keep the size of the buffers while a window becomes
    /// smaller.
    crop: Rect,
    /// Red is where blue should be.
    swapped: bool,
}

impl Layout {
    fn of(buffer: &gst::BufferRef, info: &gst_video::VideoInfo, length: usize) -> Result<Self> {
        let wrong = |what| Err(VideoError::BadPicture(what));
        let swapped = match info.format() {
            VideoFormat::Bgrx | VideoFormat::Bgra => false,
            VideoFormat::Rgbx | VideoFormat::Rgba => true,
            _ => return wrong("it has a format that nobody asked for"),
        };
        let whole = Size::new(info.width(), info.height());
        let (offset, stride) = match buffer.meta::<gst_video::VideoMeta>() {
            Some(meta) => (meta.offset()[0], meta.stride()[0]),
            None => (info.offset()[0], stride_without_meta(info, length)),
        };
        let Ok(stride) = usize::try_from(stride) else {
            return wrong("it is upside down");
        };
        let crop = buffer.meta::<gst_video::VideoCropMeta>();
        let crop = crop.map(|crop| crop.rect()).unwrap_or_default();
        Ok(Self {
            offset,
            stride,
            crop: inside(whole, crop),
            swapped,
        })
    }

    fn size(&self) -> Size {
        Size::new(self.crop.width, self.crop.height)
    }

    /// Leaves out what is empty at the right and at the bottom.
    ///
    /// GNOME draws a window into the corner of a buffer that is as large as the screen and says
    /// which part counts. `pipewiresrc` loses that (seen in 1.0.5, and 1.4.0 has the same code).
    /// The rest is transparent, and only windows come in a format that can tell.
    fn trim(&mut self, data: &[u8]) {
        let Rect { width, height, .. } = self.crop;
        let row = width as usize * 4;
        if row == 0 || self.stride < row {
            return;
        }
        let rows = data.get(self.offset..).unwrap_or_default();
        let rows = rows.chunks(self.stride).take(height as usize);
        let mut size = Size::new(0, 0);
        for (y, line) in rows.enumerate() {
            let pixels = line.get(..row).unwrap_or_default().as_chunks::<4>().0;
            let seen = |pixel: &[u8; 4]| pixel[3] != 0;
            // Only what could make the picture wider or higher is looked at.
            let known = size.width as usize;
            let more = pixels.get(known..).unwrap_or_default();
            if let Some(last) = more.iter().rposition(seen) {
                size = Size::new((known + last + 1) as u32, y as u32 + 1);
            } else if pixels.iter().take(known).any(seen) {
                size.height = y as u32 + 1;
            }
        }
        // A window that is entirely transparent is still a window.
        if size.width > 0 {
            self.crop.width = size.width;
            self.crop.height = size.height;
        }
    }

    /// Into rows without gaps.
    fn copy(&self, data: &[u8], target: &mut Vec<u8>) -> Result<()> {
        const SHORT: VideoError = VideoError::BadPicture("it has too few bytes");
        let row = self.crop.width as usize * 4;
        if row == 0 || self.stride < self.crop.x as usize * 4 + row {
            return Err(VideoError::BadPicture("its rows overlap"));
        }
        let begin = self.offset + self.crop.y as usize * self.stride + self.crop.x as usize * 4;
        let height = self.crop.height as usize;
        let rows = data.get(begin..).ok_or(SHORT)?.chunks(self.stride);
        // The last row may end with the picture.
        let rows = rows.take(height).filter_map(|chunk| chunk.get(..row));
        target.resize(row * height, 0);
        let mut copied = 0;
        for (to, from) in target.chunks_exact_mut(row).zip(rows) {
            copied += 1;
            if !self.swapped {
                to.copy_from_slice(from);
                continue;
            }
            let from = from.as_chunks::<4>().0.iter();
            for (to, from) in to.as_chunks_mut::<4>().0.iter_mut().zip(from) {
                let pixel = u32::from_le_bytes(*from);
                let swapped = pixel & 0xff00_ff00 | (pixel & 0xff) << 16 | pixel >> 16 & 0xff;
                *to = swapped.to_le_bytes();
            }
        }
        match copied == height {
            true => Ok(()),
            false => Err(SHORT),
        }
    }
}

/// Old versions of the element say nothing about longer rows.
fn stride_without_meta(info: &gst_video::VideoInfo, length: usize) -> i32 {
    let own = info.stride()[0];
    let height = info.height().max(1) as usize;
    let whole = length.is_multiple_of(height).then_some(length / height);
    let whole = whole.and_then(|stride| i32::try_from(stride).ok());
    // Rows are made longer to fit a graphics card, never by much.
    whole
        .filter(|stride| *stride > own && *stride - own <= 1024)
        .unwrap_or(own)
}

/// The part of a picture that is meant by x, y, width and height; all of it if they mean nothing.
fn inside(whole: Size, (x, y, width, height): (u32, u32, u32, u32)) -> Rect {
    let width = width.min(whole.width.saturating_sub(x));
    let height = height.min(whole.height.saturating_sub(y));
    if width == 0 || height == 0 {
        return Rect {
            x: 0,
            y: 0,
            width: whole.width,
            height: whole.height,
        };
    }
    Rect {
        x,
        y,
        width,
        height,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(offset: usize, stride: usize, crop: Rect) -> Layout {
        Layout {
            offset,
            stride,
            crop,
            swapped: false,
        }
    }

    fn rect(x: u32, y: u32, width: u32, height: u32) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn only_the_part_that_counts_is_copied() {
        // Four pixels and a gap in each of three rows, after five bytes of something else.
        let data: Vec<u8> = (0..5 + 20 * 3).map(|n| n as u8).collect();
        let mut target = vec![1; 3];
        let mut part = layout(5, 20, rect(1, 1, 2, 2));
        part.copy(&data, &mut target).unwrap();
        let wanted: Vec<u8> = (29..37).chain(49..57).collect();
        assert_eq!(target, wanted);
        part.swapped = true;
        part.copy(&data, &mut target).unwrap();
        assert_eq!(target[..5], [31, 30, 29, 32, 35]);

        // The last row need not have its gap.
        let whole = layout(5, 20, rect(0, 0, 4, 3));
        assert!(whole.copy(&data[..5 + 20 * 2 + 16], &mut target).is_ok());
        assert_eq!(target.len(), 48);
        assert!(whole.copy(&data[..5 + 20 * 2 + 15], &mut target).is_err());
        assert!(whole.copy(&data[..3], &mut target).is_err());
        for wrong in [
            layout(0, 12, rect(0, 0, 4, 3)),
            layout(0, 0, rect(0, 0, 0, 0)),
        ] {
            assert!(wrong.copy(&data, &mut target).is_err());
        }
    }

    #[test]
    fn an_empty_edge_is_left_out() {
        // Eight by six pixels in rows of ten.
        let mut data = vec![0; 40 * 6];
        let mut see = |x: usize, y: usize| data[y * 40 + x * 4 + 3] = 1;
        // The corners of a window can be transparent as well.
        for (x, y) in [(2, 0), (4, 1), (0, 2), (4, 2), (2, 3)] {
            see(x, y);
        }
        // Behind the end of the row, so it does not count.
        see(8, 5);
        let mut part = layout(0, 40, rect(0, 0, 8, 6));
        part.trim(&data);
        assert_eq!(part.crop, rect(0, 0, 5, 4));

        let mut empty = layout(0, 40, rect(0, 0, 8, 6));
        empty.trim(&[0; 240]);
        assert_eq!(empty.crop, rect(0, 0, 8, 6));
        empty.trim(&[]);
        assert_eq!(empty.crop, rect(0, 0, 8, 6));
    }

    #[test]
    fn a_meaningless_crop_is_ignored() {
        let whole = Size::new(100, 80);
        assert_eq!(inside(whole, (10, 20, 30, 40)), rect(10, 20, 30, 40));
        assert_eq!(inside(whole, (90, 0, 30, 100)), rect(90, 0, 10, 80));
        for nothing in [(0, 0, 0, 0), (100, 0, 5, 5), (u32::MAX, 3, u32::MAX, 5)] {
            assert_eq!(inside(whole, nothing), rect(0, 0, 100, 80));
        }
    }

    #[test]
    fn times_of_another_clock_are_not_used() {
        let now = Timestamp(100_000_000);
        let at = |nanoseconds| stamp(Some(gst::ClockTime::from_nseconds(nanoseconds)), now);
        assert_eq!(at(9_990_000_000), Timestamp(99_900_000));
        assert_eq!(at(0), now);
        assert_eq!(at(20_000_000_000), now);
        assert_eq!(stamp(None, now), now);
    }

    #[test]
    fn samples_become_pictures() {
        let _runtime = Runtime::enter().unwrap();
        let copier = Copier::new();
        let info = gst_video::VideoInfo::builder(VideoFormat::Rgbx, 3, 2);
        let info = info.build().unwrap();
        let sample = |bytes: Vec<u8>, change: &dyn Fn(&mut gst::BufferRef)| {
            let mut buffer = gst::Buffer::from_slice(bytes);
            change(buffer.get_mut().unwrap());
            gst::Sample::builder()
                .buffer(&buffer)
                .caps(&info.to_caps().unwrap())
                .build()
        };
        // Rows of 16 bytes in place of 12, with and without a word about it.
        let pixels: Vec<u8> = (0..32).collect();
        let meta = |buffer: &mut gst::BufferRef| {
            let flags = gst_video::VideoFrameFlags::empty();
            let (offset, stride) = ([0], [16]);
            gst_video::VideoMeta::add_full(
                buffer,
                flags,
                VideoFormat::Rgbx,
                3,
                2,
                &offset,
                &stride,
            )
            .unwrap();
            gst_video::VideoCropMeta::add(buffer, (1, 0, 2, 2));
        };
        let Taken::Picture(first) = copier.copy(&sample(pixels.clone(), &|_| {})) else {
            panic!("no picture");
        };
        assert_eq!((first.size, first.planes.stride), (Size::new(3, 2), 12));
        assert_eq!(first.planes.data[12..16], [18, 17, 16, 19]);
        let Taken::Picture(picture) = copier.copy(&sample(pixels.clone(), &meta)) else {
            panic!("no picture");
        };
        assert_eq!((picture.size, picture.planes.stride), (Size::new(2, 2), 8));
        assert_eq!(picture.planes.data[8..12], [22, 21, 20, 23]);

        let empty = |buffer: &mut gst::BufferRef| {
            buffer.set_flags(gst::BufferFlags::CORRUPTED);
        };
        assert!(matches!(
            copier.copy(&sample(pixels.clone(), &empty)),
            Taken::Nothing
        ));
        assert!(matches!(
            copier.copy(&sample(vec![0; 9], &|_| {})),
            Taken::Nothing
        ));
        // Six pictures can be held, no more.
        let mut held = vec![first, picture];
        while let Taken::Picture(picture) = copier.copy(&sample(pixels.clone(), &|_| {})) {
            held.push(picture);
        }
        assert_eq!(held.len(), BUFFERS);
        assert!(matches!(
            copier.copy(&sample(pixels.clone(), &|_| {})),
            Taken::Busy
        ));
    }
}
