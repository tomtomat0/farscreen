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
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITORINFO};
use windows::Win32::System::WinRT::Direct3D11::IDirect3DDxgiInterfaceAccess;
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::IsWindow;
use windows::core::{Interface, Ref, factory};

use crate::clock::{Timestamp, ticks};
use crate::d3d::{Device, monitor_handle, texture_size};
use crate::error::{Context, Result, VideoError};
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
    /// The part of the texture, from the top left, that holds the picture.
    pub size: Size,
    pub time: Timestamp,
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
            // While a window is being resized the two differ; only the overlap is a picture.
            size: Size::new(
                buffer.width.min(content.Width.max(1) as u32),
                buffer.height.min(content.Height.max(1) as u32),
            ),
            time: Timestamp(frame.0.SystemRelativeTime()?.duration),
            id: next_id(),
            blank: false,
            _frame: Some(frame),
        })
    }

    /// A copy that does not occupy one of the capture's few buffers.
    pub fn detach(&self, device: &Device) -> Result<Self> {
        Ok(Self {
            texture: device.copy_bgra(&self.texture, self.size)?,
            size: self.size,
            time: self.time,
            id: next_id(),
            blank: self.blank,
            _frame: None,
        })
    }

    pub fn black(device: &Device, size: Size) -> Result<Self> {
        let pixels = vec![0; size.width as usize * size.height as usize * 4];
        Ok(Self {
            texture: device.bgra_texture(size, Some(&pixels))?,
            size,
            time: Timestamp::now(),
            id: next_id(),
            blank: true,
            _frame: None,
        })
    }
}

fn next_id() -> u64 {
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

    pub fn latest_id(&self) -> Option<u64> {
        let latest = self.shared.latest.lock();
        latest.picture.as_ref().map(|picture| picture.id)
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

    /// Windows copies every screen update for us, up to the refresh rate of the screen. Twice
    /// the wanted rate keeps pictures fresh without paying for the rest.
    fn limit_rate(&self) {
        let fps = self.shared.listeners.lock().iter().map(|l| l.fps).max();
        let interval = Duration::from_secs(1) / (fps.unwrap_or(1).max(1) * 2);
        let span = TimeSpan {
            duration: ticks(interval),
        };
        if let Err(err) = self.session.SetMinUpdateInterval(span) {
            tracing::debug!(%err, "the capture rate cannot be limited");
        }
    }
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
