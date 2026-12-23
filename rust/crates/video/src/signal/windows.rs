//! Events and waitable timers of Windows.

use std::sync::Once;
use std::time::Duration;

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateEventW, CreateWaitableTimerExW, GetCurrentProcess,
    GetCurrentThread, INFINITE, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
    PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION, PROCESS_POWER_THROTTLING_STATE,
    ProcessPowerThrottling, SetEvent, SetProcessInformation, SetThreadPriority, SetWaitableTimer,
    THREAD_PRIORITY_ABOVE_NORMAL, TIMER_ALL_ACCESS, WaitForMultipleObjects,
};
use windows::core::PCWSTR;

use crate::clock::{Timestamp, ticks};
use crate::error::{Context, Result};

/// For the calling thread, for which a late wake-up is a late picture.
pub(crate) fn raise_priority() {
    let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL) };
}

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

/// Finer sleeps for this process, as long as one of these exists.
///
/// Intel's encoder sleeps between looks at whether a picture is done. With the usual timer of
/// Windows that makes it deliver 64 times per second at fixed moments. At 60 fps these drift
/// through the pictures, and about every 15th one had to wait and was shown twice or never.
pub(crate) struct FineTimer(());

impl FineTimer {
    pub fn start() -> Self {
        // Windows 11 ignores the wish of programs without a visible window, like one that sits in
        // the notification area, unless they insist.
        static INSIST: Once = Once::new();
        INSIST.call_once(|| {
            let state = PROCESS_POWER_THROTTLING_STATE {
                Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
                ControlMask: PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
                StateMask: 0,
            };
            // Fails before Windows 11, which does not need it.
            let _ = unsafe {
                SetProcessInformation(
                    GetCurrentProcess(),
                    ProcessPowerThrottling,
                    (&raw const state).cast(),
                    size_of_val(&state) as u32,
                )
            };
        });
        unsafe { timeBeginPeriod(1) };
        Self(())
    }
}

impl Drop for FineTimer {
    fn drop(&mut self) {
        unsafe { timeEndPeriod(1) };
    }
}
