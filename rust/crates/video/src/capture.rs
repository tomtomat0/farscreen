//! Screen and window capture with Windows.Graphics.Capture. Pictures stay on the graphics card;
//! several pipelines can share one capture.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use parking_lot::Mutex;
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Gdi::{
    DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW, GetMonitorInfoW, HMONITOR,
    MONITOR_DEFAULTTONEAREST, MONITORINFO, MONITORINFOEXW, MonitorFromWindow,
};
use windows::Win32::System::WinRT::Direct3D11::IDirect3DDxgiInterfaceAccess;
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::{GetWindowThreadProcessId, IsWindow};
use windows::core::{Interface, PCWSTR, Ref, factory};

use crate::clock::{Timestamp, ticks};
use crate::d3d::{Device, monitor_handle, texture_size};
use crate::error::{Context, Result, VideoError};
use crate::feed::PixelFormat;
use crate::geometry::Size;
use crate::signal::Signal;

/// What to capture. Holds raw handle values, so it can travel between threads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CaptureTarget {
    /// HMONITOR
    Monitor(isize),
    /// HWND
    Window(isize),
}

/// One buffer is the newest picture, one may still be read by a pipeline, one is for Windows.
const BUFFERS: i32 = 3;
const FORMAT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;

/// Gives the buffer back to the capture on every way out.
struct Frame(Direct3D11CaptureFrame);

impl Drop for Frame {
    fn drop(&mut self) {
        let _ = self.0.Close();
    }
}

/// A picture on the graphics card.
pub(crate) struct Picture {
    pub texture: ID3D11Texture2D,
    pub format: PixelFormat,
    /// The part of the texture, from the top left, that holds the picture.
    pub size: Size,
    /// When it was drawn, or a little later: Windows gives the time when the screen shows it. For
    /// fed pictures it comes from the producer.
    pub time: Timestamp,
    pub arrived: Timestamp,
    /// Unique in the process, so that "have I sent this one" is a comparison.
    pub id: u64,
    pub blank: bool,
    /// The capture buffer behind `texture`, held while the picture is in use.
    _frame: Option<Frame>,
}

// Capture frames are agile objects.
unsafe impl Send for Picture {}
unsafe impl Sync for Picture {}

impl Picture {
    fn captured(frame: Frame) -> windows::core::Result<Self> {
        let access: IDirect3DDxgiInterfaceAccess = frame.0.Surface()?.cast()?;
        let texture: ID3D11Texture2D = unsafe { access.GetInterface() }?;
        let buffer = texture_size(&texture);
        let content = frame.0.ContentSize()?;
        Ok(Self {
            texture,
            format: PixelFormat::Bgra,
            // While a window is being resized the two differ; only the overlap is a picture.
            size: Size::new(
                buffer.width.min(content.Width.max(1) as u32),
                buffer.height.min(content.Height.max(1) as u32),
            ),
            time: Timestamp(frame.0.SystemRelativeTime()?.duration),
            arrived: Timestamp::now(),
            id: next_id(),
            blank: false,
            _frame: Some(frame),
        })
    }

    /// In a texture of ours; `stamps` are the id, the time and the arrival.
    pub fn fed(
        texture: ID3D11Texture2D,
        size: Size,
        format: PixelFormat,
        (id, time, arrived): (u64, Timestamp, Timestamp),
    ) -> Self {
        Self {
            texture,
            format,
            size,
            time,
            arrived,
            id,
            blank: false,
            _frame: None,
        }
    }

    /// A copy of a captured picture that does not occupy one of the capture's few buffers.
    pub fn detach(&self, device: &Device) -> Result<Self> {
        Ok(Self {
            texture: device.copy_bgra(&self.texture, self.size)?,
            format: self.format,
            size: self.size,
            time: self.time,
            arrived: self.arrived,
            id: next_id(),
            blank: self.blank,
            _frame: None,
        })
    }

    pub fn black(device: &Device, size: Size) -> Result<Self> {
        let pixels = vec![0; size.width as usize * size.height as usize * 4];
        Ok(Self {
            blank: true,
            ..Self::from_pixels(device, size, &pixels)?
        })
    }

    /// From BGRA pixels in rows without gaps.
    pub fn from_pixels(device: &Device, size: Size, pixels: &[u8]) -> Result<Self> {
        Ok(Self {
            texture: device.bgra_texture(size, Some(pixels))?,
            format: PixelFormat::Bgra,
            size,
            time: Timestamp::now(),
            arrived: Timestamp::now(),
            id: next_id(),
            blank: false,
            _frame: None,
        })
    }
}

pub(crate) fn next_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

struct Listener {
    key: u64,
    fps: u32,
    /// Set for every new picture; None for pipelines that look by themselves.
    signal: Option<Arc<Signal>>,
}

struct Shared {
    device: Arc<Device>,
    pool_size: Mutex<SizeInt32>,
    latest: Mutex<Latest>,
    listeners: Mutex<Vec<Listener>>,
    rate: Mutex<Rate>,
}

/// How often pictures arrive at most.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Rate {
    /// Refreshes per picture.
    every: u32,
    refresh: Duration,
    /// Time between two pictures while the source changes all the time.
    step: Duration,
}

struct Latest {
    picture: Option<Arc<Picture>>,
    stopped: bool,
}

pub(crate) struct Capture {
    shared: Arc<Shared>,
    target: CaptureTarget,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    arrived_token: i64,
}

// The pool is free-threaded and the other objects are agile.
unsafe impl Send for Capture {}
unsafe impl Sync for Capture {}

impl Capture {
    pub fn start(device: Arc<Device>, target: CaptureTarget) -> Result<Arc<Self>> {
        if !is_supported() {
            return Err(VideoError::CaptureUnsupported);
        }
        let item = capture_item(target)?;
        let size = usable(item.Size().context("read the source size")?);
        let pool =
            Direct3D11CaptureFramePool::CreateFreeThreaded(&device.winrt, FORMAT, BUFFERS, size)
                .context("create the capture buffers")?;
        let session = pool
            .CreateCaptureSession(&item)
            .context("create the capture session")?;
        let _ = session.SetIsCursorCaptureEnabled(true);
        // Only Windows 11 can hide the yellow border; older versions refuse and keep it.
        if let Err(err) = session.SetIsBorderRequired(false) {
            tracing::debug!(%err, "the capture border stays visible");
        }

        let shared = Arc::new(Shared {
            device,
            pool_size: Mutex::new(size),
            latest: Mutex::new(Latest {
                picture: None,
                stopped: false,
            }),
            listeners: Mutex::new(Vec::new()),
            rate: Mutex::new(Rate::default()),
        });
        // Weak: Windows may keep the handler longer than the capture lives.
        let weak = Arc::downgrade(&shared);
        let arrived_token = pool
            .FrameArrived(&TypedEventHandler::new(
                move |pool: Ref<Direct3D11CaptureFramePool>, _| {
                    if let (Some(shared), Some(pool)) = (weak.upgrade(), pool.as_ref()) {
                        shared.on_frame(pool);
                    }
                    Ok(())
                },
            ))
            .context("watch the capture buffers")?;
        let capture = Arc::new(Self {
            shared,
            target,
            pool,
            session,
            arrived_token,
        });
        capture
            .session
            .StartCapture()
            .context("start the capture")?;
        Ok(capture)
    }

    pub fn latest(&self) -> Option<Arc<Picture>> {
        self.shared.latest.lock().picture.clone()
    }

    /// Id and drawing time of the newest picture.
    pub fn newest(&self) -> Option<(u64, Timestamp)> {
        let latest = self.shared.latest.lock();
        let picture = latest.picture.as_ref()?;
        Some((picture.id, picture.time))
    }

    /// The window was closed or the screen was disconnected. Windows has an event for this, but
    /// it needs a thread with a message loop; asking costs microseconds.
    pub fn is_closed(&self) -> bool {
        match self.target {
            CaptureTarget::Window(raw) => !unsafe { IsWindow(Some(HWND(raw as *mut _))) }.as_bool(),
            CaptureTarget::Monitor(raw) => {
                let mut info = MONITORINFO {
                    cbSize: size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                !unsafe { GetMonitorInfoW(monitor_handle(raw), &mut info) }.as_bool()
            }
        }
    }

    pub fn device(&self) -> &Arc<Device> {
        &self.shared.device
    }

    pub fn is_on(&self, device: &Arc<Device>) -> bool {
        Arc::ptr_eq(&self.shared.device, device)
    }

    pub fn subscribe(self: &Arc<Self>, signal: Option<Arc<Signal>>, fps: u32) -> Subscription {
        let key = next_id();
        self.shared
            .listeners
            .lock()
            .push(Listener { key, fps, signal });
        self.limit_rate();
        Subscription {
            capture: Arc::clone(self),
            key,
        }
    }

    /// The time between two pictures while the source changes all the time.
    pub fn step(&self) -> Duration {
        self.shared.rate.lock().step
    }

    /// Sets how often Windows copies the source for us. To be called again now and then: windows
    /// move to other screens, and laptops change their refresh rate with the power supply.
    pub fn limit_rate(&self) {
        let refresh = self.refresh();
        let listeners = self.shared.listeners.lock();
        let wanted = listeners
            .iter()
            .map(|listener| refreshes_per_picture(refresh, listener.fps, listener.signal.is_some()))
            .min();
        drop(listeners);
        let every = wanted.unwrap_or(1);
        let mut rate = self.shared.rate.lock();
        if (rate.every, rate.refresh) == (every, refresh) {
            return;
        }
        let pause = shortest_pause(refresh, every);
        let span = TimeSpan {
            duration: ticks(pause),
        };
        let step = match self.session.SetMinUpdateInterval(span) {
            Ok(()) if every > 1 => pause,
            Ok(()) => refresh,
            Err(err) => {
                // Not before Windows 11 24H2. Then every refresh arrives.
                tracing::debug!(%err, "the capture rate cannot be limited");
                refresh
            }
        };
        tracing::debug!(every, ?refresh, ?pause, ?step, "capture rate");
        *rate = Rate {
            every,
            refresh,
            step,
        };
    }

    /// The refresh interval of the screen that shows the source.
    fn refresh(&self) -> Duration {
        let monitor = match self.target {
            CaptureTarget::Monitor(raw) => monitor_handle(raw),
            CaptureTarget::Window(raw) => unsafe {
                MonitorFromWindow(HWND(raw as *mut _), MONITOR_DEFAULTTONEAREST)
            },
        };
        let hertz = refresh_rate(monitor).unwrap_or(60);
        Duration::from_secs(1) / hertz
    }
}

/// Windows leaks a handle for every item it makes. Thumbnails of all windows every few seconds
/// would add up, so the items of windows are kept until these close. Items of screens are not:
/// nothing tells reliably whether a monitor handle still means the same screen.
fn capture_item(target: CaptureTarget) -> Result<GraphicsCaptureItem> {
    /// A window handle can be used again, but hardly by the same thread.
    type Window = (isize, u32);
    static KNOWN: Mutex<Vec<(Window, GraphicsCaptureItem)>> = Mutex::new(Vec::new());
    let thread = |raw| unsafe { GetWindowThreadProcessId(HWND(raw as *mut _), None) };

    let mut known = KNOWN.lock();
    known.retain(|((raw, owner), _)| thread(*raw) == *owner);
    if let CaptureTarget::Window(raw) = target
        && let Some((_, item)) = known.iter().find(|((other, _), _)| *other == raw)
    {
        return Ok(item.clone());
    }
    let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
        .context("open screen capture")?;
    let item: GraphicsCaptureItem = match target {
        CaptureTarget::Monitor(raw) => unsafe { interop.CreateForMonitor(monitor_handle(raw)) },
        CaptureTarget::Window(raw) => unsafe { interop.CreateForWindow(HWND(raw as *mut _)) },
    }
    // The call has no other likely reason to fail than a handle that is no longer valid.
    .map_err(|err| {
        tracing::info!(%err, ?target, "capture source not available");
        VideoError::SourceGone
    })?;
    if let CaptureTarget::Window(raw) = target {
        known.push(((raw, thread(raw)), item.clone()));
    }
    Ok(item)
}

/// In Hz. Windows reports 0 or 1 where it does not know.
fn refresh_rate(monitor: HMONITOR) -> Option<u32> {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    let mut mode = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    unsafe {
        GetMonitorInfoW(monitor, (&raw mut info).cast()).ok().ok()?;
        let name = PCWSTR(info.szDevice.as_ptr());
        EnumDisplaySettingsW(name, ENUM_CURRENT_SETTINGS, &mut mode)
            .ok()
            .ok()?;
    }
    (mode.dmDisplayFrequency > 1).then_some(mode.dmDisplayFrequency)
}

/// How many refreshes of the screen share one picture. Every picture is a copy of the whole
/// source, which costs the graphics card time, so not more than needed. But pictures that Windows
/// holds back for a while come late and at uneven times, and choosing among all of them gives
/// the most even movement. `live` pipelines, which send pictures as they come, need that most.
fn refreshes_per_picture(refresh: Duration, fps: u32, live: bool) -> u32 {
    let refreshes = 1.0 / f64::from(fps.max(1)) / refresh.as_secs_f64();
    let choices = if live { 4.0 } else { 2.0 };
    // More than about 120 per second is more than anyone can see.
    let fast_screen = 0.01 / refresh.as_secs_f64();
    // The small addition is for rates like 59.94 Hz.
    ((refreshes / choices).max(fast_screen) + 0.05).max(1.0) as u32
}

/// What to ask Windows for. It cuts the time down to milliseconds, and counts from when the last
/// picture was due. Slightly too long, and every now and then a picture would be missing.
fn shortest_pause(refresh: Duration, every: u32) -> Duration {
    if every <= 1 {
        return refresh / 2;
    }
    let wanted = refresh * every - Duration::from_micros(200);
    Duration::from_millis(wanted.as_millis() as u64)
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.pool.RemoveFrameArrived(self.arrived_token);
        let _ = self.session.Close();
        let mut latest = self.shared.latest.lock();
        latest.stopped = true;
        latest.picture = None;
        drop(latest);
        let _ = self.pool.Close();
    }
}

impl Shared {
    fn on_frame(&self, pool: &Direct3D11CaptureFramePool) {
        let mut newest = None;
        while let Ok(frame) = pool.TryGetNextFrame() {
            let content = frame.ContentSize().map(usable).ok();
            match Picture::captured(Frame(frame)) {
                // Replacing an older one closes it.
                Ok(picture) => newest = Some((picture, content)),
                Err(err) => tracing::debug!(%err, "dropped a captured picture"),
            }
        }
        let Some((picture, content)) = newest else {
            return;
        };
        {
            let mut latest = self.latest.lock();
            if latest.stopped {
                return;
            }
            latest.picture = Some(Arc::new(picture));
        }
        if let Some(content) = content {
            let mut size = self.pool_size.lock();
            if *size != content {
                match pool.Recreate(&self.device.winrt, FORMAT, BUFFERS, content) {
                    Ok(()) => *size = content,
                    Err(err) => tracing::warn!(%err, "cannot follow the new source size"),
                }
            }
        }
        for listener in self.listeners.lock().iter() {
            if let Some(signal) = &listener.signal {
                signal.set();
            }
        }
    }
}

/// A pipeline's share of a capture. The capture ends with the last one.
pub(crate) struct Subscription {
    pub capture: Arc<Capture>,
    key: u64,
}

impl Subscription {
    pub fn set_fps(&self, fps: u32) {
        let mut listeners = self.capture.shared.listeners.lock();
        for listener in listeners.iter_mut().filter(|l| l.key == self.key) {
            listener.fps = fps;
        }
        drop(listeners);
        self.capture.limit_rate();
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        let mut listeners = self.capture.shared.listeners.lock();
        listeners.retain(|listener| listener.key != self.key);
        let shared = !listeners.is_empty();
        drop(listeners);
        if shared {
            self.capture.limit_rate();
        }
    }
}

/// Asked once, because Windows leaks a handle with every call.
fn is_supported() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| GraphicsCaptureSession::IsSupported().unwrap_or(false))
}

/// Buffers cannot be empty, but minimised windows report a size of zero.
fn usable(size: SizeInt32) -> SizeInt32 {
    SizeInt32 {
        Width: size.Width.max(1),
        Height: size.Height.max(1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_capture_rate_fits_the_screen() {
        let every = |hertz: u32, fps, live| {
            refreshes_per_picture(Duration::from_secs(1) / hertz, fps, live)
        };
        assert_eq!(every(60, 60, true), 1);
        assert_eq!(every(60, 30, false), 1);
        assert_eq!(every(120, 60, true), 1);
        assert_eq!(every(120, 60, false), 1);
        assert_eq!(every(120, 30, true), 1);
        assert_eq!(every(120, 30, false), 2);
        assert_eq!(every(165, 60, true), 1);
        assert_eq!(every(240, 60, true), 2);
        assert_eq!(every(240, 30, false), 4);
        assert_eq!(every(60, 1, false), 30);
    }

    #[test]
    fn windows_is_never_asked_for_too_few_pictures() {
        for hertz in [50, 60, 75, 100, 120, 144, 165, 240, 360] {
            let refresh = Duration::from_secs(1) / hertz;
            for every in 1..8 {
                let pause = shortest_pause(refresh, every);
                assert!(pause < refresh * every, "{hertz} {every}");
                assert!(pause > refresh * (every - 1), "{hertz} {every}");
            }
        }
    }
}
