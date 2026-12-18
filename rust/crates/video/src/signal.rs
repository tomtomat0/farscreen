//! Waiting for "something happened" or a precise moment, whichever comes first.

use std::time::Duration;

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateEventW, CreateWaitableTimerExW, INFINITE,
    SetEvent, SetWaitableTimer, TIMER_ALL_ACCESS, WaitForMultipleObjects,
};
use windows::core::PCWSTR;

use crate::clock::{Timestamp, ticks};
use crate::error::{Context, Result};

/// An event that any thread can set and one thread waits for. Setting it twice before the wait
/// wakes once.
pub(crate) struct Signal(HANDLE);

// Event handles may be used from every thread.
unsafe impl Send for Signal {}
unsafe impl Sync for Signal {}

impl Signal {
    pub fn new() -> Result<Self> {
        unsafe { CreateEventW(None, false, false, PCWSTR::null()) }
            .context("create an event")
            .map(Self)
    }

    pub fn set(&self) {
        let _ = unsafe { SetEvent(self.0) };
    }
}

impl Drop for Signal {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Wakes within about half a millisecond of the wanted time. Plain waits with a timeout round up
/// to the system timer (up to 15.6 ms), which is a whole frame at 60 fps.
pub(crate) struct PreciseTimer(HANDLE);

unsafe impl Send for PreciseTimer {}

impl PreciseTimer {
    pub fn new() -> Result<Self> {
        unsafe {
            CreateWaitableTimerExW(
                None,
                PCWSTR::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS.0,
            )
        }
        .context("create a timer")
        .map(Self)
    }

    /// Returns at `until` or when `signal` is set.
    pub fn wait(&self, signal: &Signal, until: Timestamp) {
        let left = until.since(Timestamp::now());
        if left == Duration::ZERO {
            return;
        }
        // Negative means relative to now.
        let due = -ticks(left);
        let armed = unsafe { SetWaitableTimer(self.0, &due, 0, None, None, false) }.is_ok();
        let timeout = if armed {
            INFINITE
        } else {
            left.as_millis() as u32 + 1
        };
        unsafe { WaitForMultipleObjects(&[signal.0, self.0], false, timeout) };
    }
}

impl Drop for PreciseTimer {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}
