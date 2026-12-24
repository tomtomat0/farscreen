//! Receives the pictures of a PipeWire node through GStreamer's `pipewiresrc`.
//!
//! Only pictures in ordinary memory are agreed on. Every desktop has to offer them, and a picture
//! that stays on the graphics card may have a layout that only the card can read. Each one is
//! copied: PipeWire has few buffers, and the desktop waits when they are held.

use std::ops::ControlFlow;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_app::gst_base;
use gstreamer_video as gst_video;
use gstreamer_video::VideoFormat;
use parking_lot::Mutex;
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;
use tokio::sync::{Notify, oneshot};

use super::Picture;
use super::outputs::transform_at;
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
/// The kind of memory that programs share by a file descriptor, from `gst/allocators/gstfdmemory.h`.
const SHARED: &str = "fd";
/// How long an unfinished picture has to stay the same to be a finished one.
const SETTLED: Duration = Duration::from_millis(250);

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
    source: gst_base::BaseSrc,
    newest: Arc<Mutex<Option<gst::Sample>>>,
    end: Arc<Mutex<Option<String>>>,
    turn: Arc<Mutex<Turn>>,
    /// Whether [`Stream::ask`] may still call the element. Held while it does.
    open: Arc<Mutex<bool>>,
    /// Dropped last.
    _runtime: Runtime,
}

/// What lives as long as the pipeline does, which may be longer than its [`Stream`]: one that hangs cannot be
/// stopped and stays behind.
struct Held {
    /// Every buffer that came, until nobody else has it any more. So the last reference is always dropped on
    /// the thread that brings the pictures.
    ///
    /// On any other thread this ends in a deadlock now and then. For a buffer that comes back, `pipewiresrc`
    /// locks its pool and then its loop. An empty buffer it throws away by itself, holding the loop, and
    /// locks the pool for that (seen from 1.4.7 to 1.6.11). GNOME sends one whenever it has nothing to draw on
    /// an extra screen.
    buffers: Vec<gst::Buffer>,
    /// The buffers of the desktop behind those that came, as addresses.
    known: Vec<usize>,
    /// What the pictures look like. With anything new, the desktop makes new buffers.
    caps: Option<gst::Caps>,
    /// The connection to PipeWire. The element works on a copy of it, but knows its connections by the number
    /// of this one. Free too early, that number could lead the next stream to a connection that hangs.
    _remote: OwnedFd,
}

impl Held {
    /// To be called on the thread that brings the pictures. Returns what may go to others: the buffer, or a copy
    /// of it.
    fn keep(&mut self, buffer: gst::Buffer, caps: &gst::Caps) -> gst::Buffer {
        self.buffers.retain_mut(|held| held.get_mut().is_none());
        if self.caps.as_ref() != Some(caps) {
            self.caps = Some(caps.clone());
            self.known.clear();
        }
        let origin = buffer.meta::<gst::ParentBufferMeta>();
        let origin = origin.map(|meta| meta.parent().as_ptr() as usize);
        self.known
            .extend(origin.filter(|at| !self.known.contains(at)));
        // They go back when the next one comes. The desktop needs one for that, and may have only a few. This is
        // so for the first picture, and hardly ever later. One that is damaged may be finished later, and
        // what is on the card must be seen to be there.
        let is_last = origin.is_some() && self.buffers.len() + 1 >= self.known.len();
        let on_card = buffer.n_memory() > 0 && buffer.peek_memory(0).is_type(ON_CARD);
        let damaged = buffer.flags().contains(gst::BufferFlags::CORRUPTED);
        if is_last
            && !on_card
            && !damaged
            && let Some(copy) = copy_of(&buffer)
        {
            return copy;
        }
        self.buffers.push(buffer.clone());
        buffer
    }
}

/// With memory of its own.
fn copy_of(buffer: &gst::BufferRef) -> Option<gst::Buffer> {
    let mut copy = buffer.copy_deep().ok()?;
    // It would still keep the desktop's buffer.
    copy.get_mut()?.foreach_meta_mut(|mut meta| {
        ControlFlow::Continue(match meta.downcast_ref::<gst::ParentBufferMeta>() {
            Some(_) => gst::buffer::BufferMetaForeachAction::Remove,
            None => gst::buffer::BufferMetaForeachAction::Keep,
        })
    });
    Some(copy)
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
        let source: gst_base::BaseSrc = source.downcast().ok().context(WHAT)?;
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
        set(source.upcast_ref(), "client-name", "Farscreen");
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
            .eos(move |_| ended("the stream has ended".into(), &over, &news_of_end));
        // It says which formats are wanted. The pictures do not get into it, see below.
        let sink = gst_app::AppSink::builder()
            .caps(&caps)
            .sync(false)
            .async_(false)
            .callbacks(callbacks.build())
            .build();

        let pipeline = gst::Pipeline::new();
        pipeline
            .add_many([source.upcast_ref(), sink.upcast_ref::<gst::Element>()])
            .context(WHAT)?;
        source.link(&sink).context(WHAT)?;
        // From this beginning on, times are those of CLOCK_MONOTONIC. Without a clock nothing waits for
        // the time of a picture: the portal for wlroots may begin with a damaged one of time 0, and the
        // next one would then be due after as long as this computer runs already.
        pipeline.use_clock(None::<&gst::Clock>);
        pipeline.set_start_time(gst::ClockTime::NONE);
        pipeline.set_base_time(gst::ClockTime::ZERO);
        #[cfg(test)]
        tests::damage(&sink);
        let turn = Arc::new(Mutex::new(Turn::default()));
        let turned = Arc::clone(&turn);
        let pad = sink.static_pad("sink").context(WHAT)?;
        pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
            if let Some(event) = info.event()
                && let gst::EventView::Tag(event) = event.view()
                && let Some(way) = event.tag().get::<gst::tags::ImageOrientation>()
            {
                *turned.lock() = Turn::of(way.get());
            }
            gst::PadProbeReturn::Ok
        });
        let newest = Arc::new(Mutex::new(None));
        let arrived = Arc::clone(&newest);
        let held = Mutex::new(Held {
            buffers: Vec::new(),
            known: Vec::new(),
            caps: None,
            _remote: remote,
        });
        // The picture waits here until it is wanted, and a newer one takes its place.
        pad.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
            if let (Some(buffer), Some(caps)) = (info.take_buffer(), pad.current_caps()) {
                let old = arrived.lock().take();
                drop(old);
                let buffer = held.lock().keep(buffer, &caps);
                let sample = gst::Sample::builder().buffer(&buffer).caps(&caps);
                *arrived.lock() = Some(sample.build());
                news.notify_one();
            }
            gst::PadProbeReturn::Handled
        });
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
            source,
            newest,
            end,
            turn,
            open: Arc::new(Mutex::new(true)),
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

    /// What has to be done with the pictures to see them upright.
    pub fn turn(&self) -> Turn {
        *self.turn.lock()
    }

    /// The newest picture, if there is one that was not taken yet.
    pub fn take(&self) -> Option<gst::Sample> {
        self.newest.lock().take()
    }

    /// Answers as soon as the element has got the lock of its loop, which it needs for everything. When its
    /// threads hang, one of them has that lock for ever and there is no answer. A screen on which nothing
    /// moves looks the same otherwise, as no pictures come from it for hours.
    ///
    /// Asked for on a thread of its own, which stays behind without an answer.
    pub fn ask(&self) -> oneshot::Receiver<()> {
        let (tell, answer) = oneshot::channel();
        let (source, open) = (self.source.clone(), Arc::clone(&self.open));
        let asking = std::thread::Builder::new().name("farscreen-ask".into());
        let asking = asking.spawn(move || {
            let open = open.lock();
            if *open && let Some(go_on) = source.class().as_ref().unlock_stop {
                // SAFETY: the element is what this function of its class is for, and it is not stopped as
                // long as `open` is held. It ends a standstill for a flush. There is none, so nothing but the
                // lock is asked for.
                unsafe { go_on(source.as_ptr()) };
            }
            drop(open);
            let _ = tell.send(());
        });
        if let Err(err) = asking {
            tracing::warn!(%err, "cannot see whether the stream of the screen still works");
        }
        answer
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
        // A question that is still on its way would tell the element to go on. One without an answer holds this
        // for ever.
        if let Some(mut open) = self.open.try_lock_for(CLOSE) {
            *open = false;
        }
        shut(&self.pipeline, "a stream of the screen", CLOSE);
    }
}

/// What became of a sample.
pub(super) enum Taken {
    Picture(Picture),
    /// The desktop says that it could not finish this one. See [`Unfinished`].
    Damaged,
    /// Every buffer is in use; trying again a moment later helps.
    Busy,
    /// There is no picture in it.
    Nothing,
    /// This desktop's pictures cannot be read at all.
    Unreadable(VideoError),
}

/// How a picture has to be turned: mirrored first, left to right, and then turned clockwise. Desktops with
/// wlroots hand out the pictures of a rotated monitor as they are on the monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) struct Turn {
    mirrored: bool,
    quarters: u8,
}

impl Turn {
    /// From the tag "image-orientation".
    fn of(way: &str) -> Self {
        let (mirrored, way) = match way.strip_prefix("flip-") {
            Some(way) => (true, way),
            None => (false, way),
        };
        let quarters = match way {
            "rotate-90" => 1,
            "rotate-180" => 2,
            "rotate-270" => 3,
            _ => 0,
        };
        Self { mirrored, quarters }
    }

    /// From the number that Wayland has for the way a monitor is turned. With a mirrored one it counts the
    /// quarters the other way round than here.
    fn of_output(transform: u32) -> Self {
        let (mirrored, quarters) = (transform & 4 != 0, (transform & 3) as u8);
        Self {
            mirrored,
            quarters: if mirrored {
                (4 - quarters) % 4
            } else {
                quarters
            },
        }
    }

    fn size(self, size: Size) -> Size {
        match self.quarters % 2 {
            0 => size,
            _ => Size::new(size.height, size.width),
        }
    }

    /// Where the pixel at (x, y) of the upright picture is in one of this size.
    fn origin(self, size: Size, (x, y): (usize, usize)) -> (usize, usize) {
        let (right, bottom) = (size.width as usize - 1, size.height as usize - 1);
        let (x, y) = match self.quarters {
            0 => (x, y),
            1 => (y, bottom - x),
            2 => (right - x, bottom - y),
            _ => (right - y, x),
        };
        (if self.mirrored { right - x } else { x }, y)
    }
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

    pub fn copy(&self, sample: &gst::Sample, turn: Turn) -> Taken {
        let (Some(buffer), Some(caps)) = (sample.buffer(), sample.caps()) else {
            return Taken::Nothing;
        };
        // Some desktops send such a buffer when only the pointer has moved.
        if buffer.size() == 0 {
            return Taken::Nothing;
        }
        if buffer.flags().contains(gst::BufferFlags::CORRUPTED) {
            return Taken::Damaged;
        }
        self.read(buffer, caps, turn)
    }

    /// Whatever the desktop says about the picture.
    fn read(&self, buffer: &gst::BufferRef, caps: &gst::CapsRef, turn: Turn) -> Taken {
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
                let mut size = layout.size();
                if turn != Turn::default() {
                    let Some(mut upright) = self.buffers.take(|| Ok(Vec::new()))? else {
                        return Ok(None);
                    };
                    turned(&target, size, turn, &mut upright);
                    size = turn.size(size);
                    target = upright;
                }
                let time = stamp(buffer.pts(), Timestamp::now());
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

impl Picture {
    /// Whether it is memory as it was made. A screen that is black can look the same.
    pub(super) fn is_empty(&self) -> bool {
        is_empty(&self.planes.data)
    }
}

/// A picture that the desktop handed out before it was finished, held until it is.
///
/// While it starts, `pipewiresrc` makes the desktop stop and go on at once. The portal for wlroots gives
/// away the buffer that it has at that moment, marked as damaged, although the compositor is still about
/// to copy the screen into it. That copy arrives a moment later, but nobody is told, or the portal takes the
/// news for its next buffer and sends that one as good, with nothing in it. The next copy is made only when
/// something changes on the screen, so this may be the only picture for hours.
///
/// Nothing strange can be seen in it: the memory was made for this stream, is empty at first, and only the
/// desktop writes into it. It counts once there is something in it that does not change any more.
///
/// The portal learns how the monitor is turned just before the copy, so this buffer says "not at all". The
/// compositor is asked instead.
pub(super) struct Unfinished {
    /// Mapped all the time, so that the memory stays what it is when the desktop takes the buffer away.
    buffer: gst::MappedBuffer<gst::buffer::Readable>,
    caps: gst::Caps,
    /// As the compositor says.
    turn: Option<Turn>,
    /// As it was at the last look.
    seen: Option<Picture>,
    /// When to look again.
    pub next: Instant,
}

impl Unfinished {
    /// None if it is not in memory that the desktop shares with us, which alone may be kept and read later.
    /// `place` is where the desktop says that the monitor is.
    pub fn of(sample: &gst::Sample, place: Option<(i32, i32)>) -> Option<Self> {
        let buffer = sample.buffer()?;
        let shared = buffer.n_memory() == 1 && buffer.peek_memory(0).is_type(SHARED);
        #[cfg(test)]
        let shared = shared || tests::is_damaging();
        let mut held = shared.then(|| Self::hold(sample)).flatten()?;
        held.turn = place.and_then(transform_at).map(Turn::of_output);
        Some(held)
    }

    fn hold(sample: &gst::Sample) -> Option<Self> {
        Some(Self {
            buffer: sample.buffer_owned()?.into_mapped_buffer_readable().ok()?,
            caps: sample.caps_owned()?,
            turn: None,
            seen: None,
            next: Instant::now() + SETTLED,
        })
    }

    /// Whether nobody has written anything into it yet.
    pub fn is_empty(&self) -> bool {
        is_empty(&self.buffer)
    }

    /// The picture, once it is finished. To be called at [`Self::next`]. `told` is what the desktop has said
    /// with the pictures.
    pub fn look(&mut self, copier: &Copier, told: Turn) -> Option<Picture> {
        self.next = Instant::now() + SETTLED;
        if self.is_empty() {
            return None;
        }
        let turn = self.turn.unwrap_or(told);
        let Taken::Picture(picture) = copier.read(self.buffer.buffer(), &self.caps, turn) else {
            return None;
        };
        let before = self.seen.take();
        if before.is_some_and(|before| before.planes.data == picture.planes.data) {
            return Some(picture);
        }
        self.seen = Some(picture);
        None
    }
}

fn is_empty(data: &[u8]) -> bool {
    data.iter().all(|byte| *byte == 0)
}

/// Turns a picture of this size whose rows have no gaps.
fn turned(data: &[u8], size: Size, turn: Turn, target: &mut Vec<u8>) {
    /// Of a square that is read at once, as the rows of a picture are far apart in memory.
    const SIDE: usize = 32;
    target.resize(data.len(), 0);
    let from = data.as_chunks::<4>().0;
    let to = target.as_chunks_mut::<4>().0;
    let upright = turn.size(size);
    let (width, height) = (upright.width as usize, upright.height as usize);
    for top in (0..height).step_by(SIDE) {
        for left in (0..width).step_by(SIDE) {
            for y in top..height.min(top + SIDE) {
                for x in left..width.min(left + SIDE) {
                    let (column, row) = turn.origin(size, (x, y));
                    to[y * width + x] = from[row * size.width as usize + column];
                }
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
pub(super) mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use super::*;

    /// Pictures arrive marked as damaged, as from the portal for wlroots. `pipewiresink`, which plays the
    /// desktop, cannot mark them, and its memory is of another kind.
    pub static DAMAGED: AtomicBool = AtomicBool::new(false);

    /// How many arrived so.
    pub static MARKED: AtomicUsize = AtomicUsize::new(0);

    pub(super) fn is_damaging() -> bool {
        DAMAGED.load(Ordering::Acquire)
    }

    pub(super) fn damage(sink: &gst_app::AppSink) {
        let pad = sink.static_pad("sink").unwrap();
        pad.add_probe(gst::PadProbeType::BUFFER, |_, info| {
            if let Some(buffer) = info.buffer_mut() {
                let buffer = buffer.make_mut();
                if is_damaging() {
                    buffer.set_flags(gst::BufferFlags::CORRUPTED);
                    MARKED.fetch_add(1, Ordering::AcqRel);
                }
                gst::ParentBufferMeta::add(buffer, &gst::Buffer::from_slice(Witness));
            }
            gst::PadProbeReturn::Ok
        });
    }

    /// Goes with a buffer and sees which thread lets go of it.
    struct Witness;

    /// The names of those threads.
    pub static LET_GO: Mutex<Vec<String>> = Mutex::new(Vec::new());

    impl AsRef<[u8]> for Witness {
        fn as_ref(&self) -> &[u8] {
            &[]
        }
    }

    impl Drop for Witness {
        fn drop(&mut self) {
            let name = std::fs::read_to_string("/proc/thread-self/comm").unwrap();
            LET_GO.lock().push(name);
        }
    }

    /// Makes the next `pipewiresrc` that gets a picture hang while it holds the lock of its loop, as in the
    /// deadlock that [`Held`] is about, until this is dropped.
    pub struct Hanging {
        end: Option<std::sync::mpsc::Sender<()>>,
        spy: Option<gst::log::DebugLogFunction>,
    }

    impl Hanging {
        pub fn begin() -> Self {
            let (end, ended) = std::sync::mpsc::channel::<()>();
            let ended = Mutex::new(Some(ended));
            let category = gst::DebugCategory::get(SOURCE).unwrap();
            // It writes this line where it holds the lock.
            let spy = gst::log::add_log_function(move |from, _, _, _, _, _, message| {
                let is_it = from.name() == SOURCE
                    && (message.get()).is_some_and(|text| text.starts_with("got new buffer"));
                // Taken out first, so that the others can go on.
                let first = if is_it { ended.lock().take() } else { None };
                if let Some(ended) = first {
                    let _ = ended.recv();
                }
            });
            category.set_threshold(gst::DebugLevel::Log);
            Self {
                end: Some(end),
                spy: Some(spy),
            }
        }
    }

    impl Drop for Hanging {
        fn drop(&mut self) {
            gst::DebugCategory::get(SOURCE).unwrap().reset_threshold();
            // The spy must return first, as newer GStreamer versions (1.28) wait here until it has.
            self.end.take();
            if let Some(spy) = self.spy.take() {
                gst::log::remove_log_function(spy);
            }
        }
    }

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

    /// Three by two pixels:  0 1 2
    ///                       3 4 5
    #[test]
    fn pictures_are_turned_as_the_desktop_says() {
        let size = Size::new(3, 2);
        let data: Vec<u8> = (0..6).flat_map(|n| [n; 4]).collect();
        for (way, wide, wanted) in [
            ("rotate-0", 3, [0, 1, 2, 3, 4, 5]),
            ("rotate-90", 2, [3, 0, 4, 1, 5, 2]),
            ("rotate-180", 3, [5, 4, 3, 2, 1, 0]),
            ("rotate-270", 2, [2, 5, 1, 4, 0, 3]),
            ("flip-rotate-0", 3, [2, 1, 0, 5, 4, 3]),
            ("flip-rotate-90", 2, [5, 2, 4, 1, 3, 0]),
            ("flip-rotate-180", 3, [3, 4, 5, 0, 1, 2]),
            ("flip-rotate-270", 2, [0, 3, 1, 4, 2, 5]),
            ("something new", 3, [0, 1, 2, 3, 4, 5]),
        ] {
            let turn = Turn::of(way);
            let mut upright = Vec::new();
            turned(&data, size, turn, &mut upright);
            assert_eq!(turn.size(size).width, wide, "{way}");
            let pixels: Vec<u8> = upright.iter().copied().step_by(4).collect();
            assert_eq!(pixels, wanted, "{way}");
        }
    }

    /// The portal passes the compositor's number on, and these are the tags that GStreamer makes of it.
    #[test]
    fn the_number_of_wayland_means_the_same_turn() {
        let ways = [
            "rotate-0",
            "rotate-90",
            "rotate-180",
            "rotate-270",
            "flip-rotate-0",
            "flip-rotate-270",
            "flip-rotate-180",
            "flip-rotate-90",
        ];
        for (number, way) in ways.into_iter().enumerate() {
            assert_eq!(Turn::of_output(number as u32), Turn::of(way), "{way}");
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
        let Taken::Picture(first) = copier.copy(&sample(pixels.clone(), &|_| {}), Turn::default())
        else {
            panic!("no picture");
        };
        assert_eq!((first.size, first.planes.stride), (Size::new(3, 2), 12));
        assert_eq!(first.planes.data[12..16], [18, 17, 16, 19]);
        let Taken::Picture(picture) = copier.copy(&sample(pixels.clone(), &meta), Turn::default())
        else {
            panic!("no picture");
        };
        assert_eq!((picture.size, picture.planes.stride), (Size::new(2, 2), 8));
        assert_eq!(picture.planes.data[8..12], [22, 21, 20, 23]);

        let empty = |buffer: &mut gst::BufferRef| {
            buffer.set_flags(gst::BufferFlags::CORRUPTED);
        };
        assert!(matches!(
            copier.copy(&sample(pixels.clone(), &empty), Turn::default()),
            Taken::Damaged
        ));
        assert!(matches!(
            copier.copy(&sample(vec![0; 9], &|_| {}), Turn::default()),
            Taken::Nothing
        ));
        // Six pictures can be held, no more.
        let mut held = vec![first, picture];
        while let Taken::Picture(picture) =
            copier.copy(&sample(pixels.clone(), &|_| {}), Turn::default())
        {
            held.push(picture);
        }
        assert_eq!(held.len(), BUFFERS);
        assert!(matches!(
            copier.copy(&sample(pixels.clone(), &|_| {}), Turn::default()),
            Taken::Busy
        ));
    }

    /// Memory that somebody else goes on writing into.
    struct Written(Arc<[std::cell::UnsafeCell<u8>]>);

    // SAFETY: the test reads and writes on one thread.
    unsafe impl Send for Written {}
    unsafe impl Sync for Written {}

    impl AsRef<[u8]> for Written {
        fn as_ref(&self) -> &[u8] {
            // SAFETY: a cell is laid out like what is in it.
            unsafe { std::slice::from_raw_parts(self.0.as_ptr().cast(), self.0.len()) }
        }
    }

    #[test]
    fn an_unfinished_picture_counts_when_it_does_not_change_any_more() {
        let _runtime = Runtime::enter().unwrap();
        let copier = Copier::new();
        let info = gst_video::VideoInfo::builder(VideoFormat::Bgrx, 2, 2);
        let caps = info.build().unwrap().to_caps().unwrap();
        let memory: Arc<[_]> = (0..16).map(|_| std::cell::UnsafeCell::new(0)).collect();
        let write = |at: usize| {
            // SAFETY: nobody reads at this moment.
            unsafe { *memory[at].get() = 7 }
        };
        let mut buffer = gst::Buffer::from_slice(Written(Arc::clone(&memory)));
        let marked = buffer.get_mut().unwrap();
        marked.set_flags(gst::BufferFlags::CORRUPTED);
        let sample = gst::Sample::builder().buffer(&buffer).caps(&caps).build();
        let look = |held: &mut Unfinished| {
            let picture = held.look(&copier, Turn::default());
            picture.map(|picture| picture.planes.data.to_vec())
        };
        // Memory of this process is no buffer of the desktop.
        assert!(Unfinished::of(&sample, None).is_none());

        let mut held = Unfinished::hold(&sample).unwrap();
        for _ in 0..3 {
            assert!(held.is_empty());
            assert!(look(&mut held).is_none(), "nothing was drawn");
        }
        write(3);
        assert!(!held.is_empty());
        assert!(look(&mut held).is_none(), "it may be half a picture");
        write(12);
        assert!(look(&mut held).is_none(), "it has changed");
        let mut wanted = vec![0; 16];
        (wanted[3], wanted[12]) = (7, 7);
        assert_eq!(look(&mut held), Some(wanted));
    }

    /// They go back only when another one comes, for which the desktop needs one.
    #[test]
    fn the_desktop_always_has_a_buffer_left() {
        let _runtime = Runtime::enter().unwrap();
        let caps = gst::Caps::new_empty_simple("video/x-raw");
        for size in 1..5 {
            let mut held = Held {
                buffers: Vec::new(),
                known: Vec::new(),
                caps: None,
                _remote: std::fs::File::open("/dev/null").unwrap().into(),
            };
            let mut pool: Vec<_> = (0..size).map(|i| gst::Buffer::from_slice([i])).collect();
            let mut in_use = Vec::new();
            let mut copies = 0;
            for turn in 0..40 {
                let free = (pool.iter_mut()).position(|buffer| buffer.get_mut().is_some());
                let origin = pool.remove(free.expect("none is left"));
                let mut buffer = gst::Buffer::from_slice([7, turn]);
                gst::ParentBufferMeta::add(buffer.get_mut().unwrap(), &origin);
                pool.push(origin);
                let given = held.keep(buffer, &caps);
                assert_eq!(given.map_readable().unwrap().as_slice(), [7, turn]);
                let is_copy = given.meta::<gst::ParentBufferMeta>().is_none();
                copies += usize::from(is_copy && turn >= 10);
                // One is waiting and another one is being read.
                in_use.push(given);
                if in_use.len() > 1 {
                    in_use.remove(0);
                }
            }
            assert_eq!(copies == 0, size > 2, "{copies} copies with {size} buffers");
        }
    }
}
