//! Screen and window capture. Several pipelines can share one capture.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::Mutex;

#[cfg(target_os = "linux")]
pub use self::linux::portal::{Share, ShareId};
#[cfg(target_os = "linux")]
use crate::portal::Choice;
use crate::signal::Signal;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
pub(crate) use self::linux::{Backend, Capture, Picture, portal};
#[cfg(windows)]
pub(crate) use self::windows::{Capture, Picture};

/// What to capture. Holds raw handle values, so it can travel between threads.
#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CaptureTarget {
    /// HMONITOR
    Monitor(isize),
    /// HWND
    Window(isize),
}

/// What to capture. Holds raw ids, so it can travel between threads.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CaptureTarget {
    /// The atom of a RandR monitor's name. 0 is the whole screen of an X server without monitors.
    Monitor(isize),
    /// The XID of a window.
    Window(isize),
    /// What somebody picks in the desktop's own dialog, where Wayland shows the windows. Two
    /// pipelines with the same choice show the same thing.
    Portal(Choice),
    /// What the desktop shares already, and nothing once that has ended, see [`Share`]. The name of a
    /// choice does not tell two shares apart when the user has chosen something new in between.
    Shared(ShareId),
}

#[cfg(target_os = "linux")]
impl CaptureTarget {
    /// The choice under which users know this, if the desktop shares it.
    pub(crate) fn choice(self) -> Option<Choice> {
        match self {
            Self::Portal(choice) => Some(choice),
            Self::Shared(id) => Some(id.choice()),
            _ => None,
        }
    }
}

pub(crate) fn next_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// A pipeline that wants pictures.
pub(crate) struct Listener {
    key: u64,
    fps: u32,
    /// Set for every new picture; None for pipelines that look by themselves.
    signal: Option<Arc<Signal>>,
}

/// Everybody who wants pictures of one capture.
#[derive(Default)]
pub(crate) struct Listeners(Mutex<Vec<Listener>>);

impl Listeners {
    /// Tells those who want to know that there is something new.
    fn wake(&self) {
        for listener in self.0.lock().iter() {
            if let Some(signal) = &listener.signal {
                signal.set();
            }
        }
    }
}

impl Capture {
    pub fn subscribe(self: &Arc<Self>, signal: Option<Arc<Signal>>, fps: u32) -> Subscription {
        let key = next_id();
        self.listeners()
            .0
            .lock()
            .push(Listener { key, fps, signal });
        self.limit_rate();
        Subscription {
            capture: Arc::clone(self),
            key,
        }
    }
}

/// Windows knows only one reason for an end, and asks nobody.
#[cfg(windows)]
impl Capture {
    pub fn failure(&self) -> Option<crate::error::VideoError> {
        None
    }

    pub fn is_asking(&self) -> bool {
        false
    }

    pub fn is_outdated(&self) -> bool {
        false
    }
}

/// A pipeline's share of a capture. The capture ends with the last one.
pub(crate) struct Subscription {
    pub capture: Arc<Capture>,
    key: u64,
}

impl Subscription {
    pub fn set_fps(&self, fps: u32) {
        let mut listeners = self.capture.listeners().0.lock();
        for listener in listeners.iter_mut().filter(|l| l.key == self.key) {
            listener.fps = fps;
        }
        drop(listeners);
        self.capture.limit_rate();
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        let mut listeners = self.capture.listeners().0.lock();
        listeners.retain(|listener| listener.key != self.key);
        let shared = !listeners.is_empty();
        drop(listeners);
        if shared {
            self.capture.limit_rate();
        }
    }
}
