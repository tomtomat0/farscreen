//! Sleeping to the moment, for threads that pace media.
//!
//! tokio timers and `thread::sleep` round up to the system timer, up to 15.6 ms on Windows. A
//! high-resolution waitable timer wakes within about half a millisecond without changing the
//! timer of the whole system: never call `timeBeginPeriod` for this.

use std::io;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, GetCurrentThread, INFINITE,
    SetThreadPriority, SetWaitableTimer, THREAD_PRIORITY_HIGHEST, TIMER_ALL_ACCESS,
    WaitForSingleObject,
};
use windows::core::PCWSTR;

/// A waitable timer for one thread. Pacers wait for absolute moments, so lateness does not add
/// up, and send what is due in a burst when they wake late.
///
/// Call [`raise_thread_priority`] on the pacing thread first: at normal priority a busy computer
/// delayed wakes by 3 ms (median) and up to 28 ms in a test, with it they stayed below 1 ms.
pub struct PreciseTimer {
    handle: HANDLE,
    high_resolution: bool,
}

// A timer handle may be used from any thread; `&self` methods are not shared (no `Sync`), so two
// threads never arm the same timer.
unsafe impl Send for PreciseTimer {}

impl PreciseTimer {
    /// A high-resolution timer, or a plain one where Windows lacks them (before 10 1803).
    pub fn new() -> io::Result<Self> {
        let create = |flags| {
            // SAFETY: no attributes and no name; the handle is owned by the result.
            unsafe { CreateWaitableTimerExW(None, PCWSTR::null(), flags, TIMER_ALL_ACCESS.0) }
        };
        if let Ok(handle) = create(CREATE_WAITABLE_TIMER_HIGH_RESOLUTION) {
            return Ok(Self {
                handle,
                high_resolution: true,
            });
        }
        let handle = create(0).map_err(io::Error::other)?;
        tracing::warn!("no high-resolution timer, pacing will be coarse");
        Ok(Self {
            handle,
            high_resolution: false,
        })
    }

    /// False when only a plain timer was available, which wakes up to 15.6 ms late.
    pub fn is_high_resolution(&self) -> bool {
        self.high_resolution
    }

    /// Returns at `deadline`, at once when it has passed.
    pub fn sleep_until(&self, deadline: Instant) {
        let left = deadline.saturating_duration_since(Instant::now());
        if !left.is_zero() {
            self.sleep(left);
        }
    }

    /// Returns after `duration`.
    pub fn sleep(&self, duration: Duration) {
        if duration.is_zero() {
            return;
        }
        // In 100 ns steps; negative means relative to now.
        let steps = i64::try_from(duration.as_nanos().div_ceil(100)).unwrap_or(i64::MAX);
        let due = -steps;
        // SAFETY: the handle is a live timer and `due` outlives the call.
        let armed = unsafe { SetWaitableTimer(self.handle, &due, 0, None, None, false) };
        if armed.is_err() {
            std::thread::sleep(duration);
            return;
        }
        // SAFETY: the handle is a live timer, armed above.
        unsafe { WaitForSingleObject(self.handle, INFINITE) };
    }
}

/// Lets the calling thread run before ordinary threads when its timer fires, so a busy computer
/// delays it less. For pacing threads that sleep most of the time; affects only this thread.
pub fn raise_thread_priority() -> io::Result<()> {
    // SAFETY: the pseudo handle of the current thread needs no closing.
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) }
        .map_err(io::Error::other)
}

impl Drop for PreciseTimer {
    fn drop(&mut self) {
        // SAFETY: the handle is owned by this value and closed once.
        let _ = unsafe { CloseHandle(self.handle) };
    }
}
