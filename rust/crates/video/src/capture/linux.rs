//! Screen and window capture on Linux. Pictures are in ordinary memory.
//!
//! What all ways of capturing share is here: the newest picture, those who wait for one, and the
//! rate. How pictures are made is up to a [`Grabber`].

mod outputs;
mod pipewire;
pub(crate) mod portal;
mod x11;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bytes::Bytes;
use parking_lot::Mutex;

use super::{CaptureTarget, Listeners, next_id};
use crate::clock::Timestamp;
use crate::device::Device;
use crate::error::{Result, VideoError};
use crate::feed::PixelFormat;
use crate::geometry::Size;
use crate::planes::Planes;

/// No capture makes more pictures than this per second.
const MAX_RATE: u32 = 120;

/// The two ways to get pictures of the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Backend {
    /// Asks the X server.
    X11,
    /// Asks the desktop's portal, the only way where Wayland shows the windows.
    Portal,
}

impl Backend {
    /// The one that fits this desktop. `FARSCREEN_CAPTURE` overrides it.
    pub fn choose() -> Self {
        let get = |name: &str| std::env::var(name).ok();
        Self::from_environment(get)
    }

    fn from_environment(get: impl Fn(&str) -> Option<String>) -> Self {
        match get("FARSCREEN_CAPTURE").as_deref() {
            Some("x11") => return Self::X11,
            Some("portal") => return Self::Portal,
            Some("") | None => {}
            Some(other) => tracing::warn!(other, "FARSCREEN_CAPTURE is neither x11 nor portal"),
        }
        let wayland = get("XDG_SESSION_TYPE").is_some_and(|kind| kind == "wayland")
            || get("WAYLAND_DISPLAY").is_some_and(|name| !name.is_empty());
        if wayland { Self::Portal } else { Self::X11 }
    }
}

/// One way of capturing, at work. It puts pictures on its [`Board`] until it is dropped, and
/// closes the board when the source is gone.
trait Grabber: Send + Sync {
    /// The shortest time between two pictures from now on. Without a change of the source no
    /// picture is needed at all.
    fn set_step(&self, step: Duration);

    /// For what the desktop shares.
    fn share(&self) -> Option<portal::Share> {
        None
    }
}

/// Where a [`Grabber`] leaves its pictures.
#[derive(Default)]
struct Board {
    latest: Mutex<Option<Arc<Picture>>>,
    listeners: Listeners,
    /// The time between two pictures while the source changes all the time.
    step: Mutex<Duration>,
    /// The desktop asks somebody what to show.
    asking: AtomicBool,
    /// Somebody wants to choose something else, so nobody new may share this.
    outdated: AtomicBool,
    closed: AtomicBool,
    failure: Mutex<Option<VideoError>>,
}

impl Board {
    fn show(&self, picture: Picture) {
        let old = self.latest.lock().replace(Arc::new(picture));
        self.listeners.wake();
        // Can free megabytes, so not under the lock.
        drop(old);
    }

    /// The window was closed, the screen disconnected, or the connection to the desktop ended.
    fn close(&self, failure: Option<VideoError>) {
        *self.failure.lock() = failure.filter(|err| !matches!(err, VideoError::SourceGone));
        self.closed.store(true, Ordering::Release);
        self.asking.store(false, Ordering::Release);
        self.listeners.wake();
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    fn is_asking(&self) -> bool {
        self.asking.load(Ordering::Acquire)
    }
}

/// A picture in ordinary memory.
pub(crate) struct Picture {
    pub planes: Planes,
    pub format: PixelFormat,
    /// The part of the planes, from the top left, that holds the picture.
    pub size: Size,
    /// When it was read from the screen. For fed pictures it comes from the producer.
    pub time: Timestamp,
    pub arrived: Timestamp,
    /// Unique in the process, so that "have I sent this one" is a comparison.
    pub id: u64,
    pub blank: bool,
}

impl Picture {
    /// BGRA rows of `stride` bytes, read from the screen at `time`.
    fn captured(data: Bytes, size: Size, stride: usize, time: Timestamp) -> Self {
        let planes = Planes {
            data,
            stride,
            size,
            nv12: false,
        };
        let stamps = (next_id(), time, Timestamp::now());
        Self::fed(planes, size, PixelFormat::Bgra, stamps)
    }

    /// `stamps` are the id, the time and the arrival.
    pub fn fed(
        planes: Planes,
        size: Size,
        format: PixelFormat,
        (id, time, arrived): (u64, Timestamp, Timestamp),
    ) -> Self {
        Self {
            planes,
            format,
            size,
            time,
            arrived,
            id,
            blank: false,
        }
    }

    /// A copy of a captured picture that does not occupy one of the capture's few buffers.
    pub fn detach(&self, device: &Device) -> Result<Self> {
        let mut copy = Self::from_pixels(device, self.size, &self.read(device)?)?;
        (copy.time, copy.arrived, copy.blank) = (self.time, self.arrived, self.blank);
        Ok(copy)
    }

    /// The picture as BGRA in rows without gaps.
    pub fn read(&self, device: &Device) -> Result<Vec<u8>> {
        self.read_reduced(device, self.size)
            .map(|(pixels, _)| pixels)
    }

    /// The same, but halved, quartered and so on while it stays at least as large as `wanted`.
    /// Returns the pixels and their size.
    pub fn read_reduced(&self, _: &Device, wanted: Size) -> Result<(Vec<u8>, Size)> {
        if self.format != PixelFormat::Bgra {
            return Err(VideoError::BadPicture("only captured pictures can be read"));
        }
        let Size { width, height } = self.size;
        let factor = (width / wanted.width.max(1)).min(height / wanted.height.max(1));
        let factor = factor.max(1) as usize;
        let size = Size::new(width / factor as u32, height / factor as u32);
        let length = size.width as usize * 4;
        let mut pixels = Vec::with_capacity(length * size.height as usize);
        let row = |y: usize| &self.planes.data[y * self.planes.stride..][..length * factor];
        if factor == 1 {
            (0..size.height as usize).for_each(|y| pixels.extend_from_slice(row(y)));
            return Ok((pixels, size));
        }
        let count = (factor * factor) as u32;
        let mut sums = vec![0u32; length];
        for y in 0..size.height as usize {
            sums.fill(0);
            for from in y * factor..(y + 1) * factor {
                let blocks = row(from).chunks_exact(factor * 4);
                for (sum, block) in sums.as_chunks_mut::<4>().0.iter_mut().zip(blocks) {
                    for pixel in block.as_chunks::<4>().0 {
                        for (sum, value) in sum.iter_mut().zip(pixel) {
                            *sum += u32::from(*value);
                        }
                    }
                }
            }
            pixels.extend(sums.iter().map(|sum| ((sum + count / 2) / count) as u8));
        }
        Ok((pixels, size))
    }

    pub fn black(device: &Device, size: Size) -> Result<Self> {
        let pixels = vec![0; size.width as usize * size.height as usize * 4];
        Ok(Self {
            blank: true,
            ..Self::from_pixels(device, size, &pixels)?
        })
    }

    /// From BGRA pixels in rows without gaps.
    pub fn from_pixels(_: &Device, size: Size, pixels: &[u8]) -> Result<Self> {
        let now = Timestamp::now();
        let data = Bytes::copy_from_slice(pixels);
        Ok(Self::captured(data, size, size.width as usize * 4, now))
    }
}

pub(crate) struct Capture {
    device: Arc<Device>,
    board: Arc<Board>,
    grabber: Box<dyn Grabber>,
}

impl Capture {
    pub fn start(device: Arc<Device>, target: CaptureTarget) -> Result<Arc<Self>> {
        let (board, grabber): (Arc<Board>, Box<dyn Grabber>) = match target {
            CaptureTarget::Portal(choice) => {
                let (board, portal) = portal::start(choice)?;
                (board, Box::new(portal))
            }
            CaptureTarget::Shared(id) => {
                let (board, portal) = portal::go_on(id)?;
                (board, Box::new(portal))
            }
            target => {
                let board = Arc::new(Board::default());
                let grabber = x11::start(target, Arc::clone(&board))?;
                (board, Box::new(grabber))
            }
        };
        Ok(Arc::new(Self {
            device,
            board,
            grabber,
        }))
    }

    pub fn latest(&self) -> Option<Arc<Picture>> {
        self.board.latest.lock().clone()
    }

    /// Id and drawing time of the newest picture.
    pub fn newest(&self) -> Option<(u64, Timestamp)> {
        let latest = self.board.latest.lock();
        let picture = latest.as_ref()?;
        Some((picture.id, picture.time))
    }

    /// The window was closed, the screen was disconnected, or [`Capture::failure`] says why.
    pub fn is_closed(&self) -> bool {
        self.board.is_closed()
    }

    /// Why a closed capture ended if the source was not just closed.
    pub fn failure(&self) -> Option<VideoError> {
        self.board.failure.lock().clone()
    }

    /// The desktop asks somebody what to show, which can take a minute.
    pub fn is_asking(&self) -> bool {
        self.board.is_asking()
    }

    /// What the desktop shares for this, to come back to it.
    pub fn share(&self) -> Option<portal::Share> {
        self.grabber.share()
    }

    /// Goes on for those who have it, but whoever starts now gets another one.
    pub fn is_outdated(&self) -> bool {
        self.board.outdated.load(Ordering::Acquire)
    }

    pub fn device(&self) -> &Arc<Device> {
        &self.device
    }

    pub fn is_on(&self, device: &Arc<Device>) -> bool {
        Arc::ptr_eq(&self.device, device)
    }

    pub(super) fn listeners(&self) -> &Listeners {
        &self.board.listeners
    }

    /// The time between two pictures while the source changes all the time.
    pub fn step(&self) -> Duration {
        *self.board.step.lock()
    }

    /// Sets how often the source is copied for us: as often as the fastest pipeline sends. Unlike
    /// Windows, which copies when the screen refreshes, a grabber keeps to an even rhythm of its
    /// own, so that no choice among more pictures is needed.
    pub fn limit_rate(&self) {
        // Held all the time, so that of two callers the later one has the last word.
        let mut now = self.board.step.lock();
        let listeners = self.board.listeners.0.lock();
        let fps = listeners.iter().map(|listener| listener.fps).max();
        drop(listeners);
        let step = Duration::from_secs(1) / fps.unwrap_or(1).clamp(1, MAX_RATE);
        if *now != step {
            tracing::debug!(?step, "capture rate");
            *now = step;
            self.grabber.set_step(step);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_desktop_decides_how_to_capture() {
        let choose = |set: &[(&str, &str)]| {
            Backend::from_environment(|name| {
                let found = set.iter().find(|(known, _)| *known == name);
                found.map(|(_, value)| (*value).to_owned())
            })
        };
        assert_eq!(choose(&[]), Backend::X11);
        assert_eq!(choose(&[("XDG_SESSION_TYPE", "x11")]), Backend::X11);
        assert_eq!(choose(&[("XDG_SESSION_TYPE", "wayland")]), Backend::Portal);
        assert_eq!(choose(&[("WAYLAND_DISPLAY", "wayland-0")]), Backend::Portal);
        assert_eq!(choose(&[("WAYLAND_DISPLAY", "")]), Backend::X11);
        let wayland = ("XDG_SESSION_TYPE", "wayland");
        let forced = [wayland, ("FARSCREEN_CAPTURE", "x11")];
        assert_eq!(choose(&forced), Backend::X11);
        assert_eq!(choose(&[("FARSCREEN_CAPTURE", "portal")]), Backend::Portal);
        assert_eq!(
            choose(&[wayland, ("FARSCREEN_CAPTURE", "mirror")]),
            Backend::Portal
        );
    }

    #[test]
    fn pictures_are_read_smaller() {
        let device = Device::open(crate::device::adapter_of(None, &[]).unwrap()).unwrap();
        let size = Size::new(5, 4);
        // Rows with a gap at the end, as an X server may give them.
        let mut rows = vec![99u8; 24 * 4];
        for y in 0..4 {
            for x in 0..5 {
                rows[y * 24 + x * 4..][..4].copy_from_slice(&[
                    (x * 10) as u8,
                    (y * 10) as u8,
                    7,
                    0,
                ]);
            }
        }
        let picture = Picture::captured(rows.into(), size, 24, Timestamp(5));
        let whole = picture.read(&device).unwrap();
        assert_eq!(whole.len(), 5 * 4 * 4);
        assert_eq!(whole[whole.len() - 4..], [40, 30, 7, 0]);
        let (half, half_size) = picture.read_reduced(&device, Size::new(2, 2)).unwrap();
        assert_eq!(half_size, Size::new(2, 2));
        assert_eq!(half[..4], [5, 5, 7, 0]);
        assert_eq!(half[12..], [25, 25, 7, 0]);
        let copy = picture.detach(&device).unwrap();
        assert_ne!(copy.id, picture.id);
        assert_eq!(copy.time, Timestamp(5));
    }
}
