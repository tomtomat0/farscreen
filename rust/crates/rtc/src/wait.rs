//! Waiting for "something happened" or "it is time" with sub-millisecond precision.

use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CREATE_WAITABLE_TIMER_MANUAL_RESET, CreateEventW,
    CreateWaitableTimerExW, INFINITE, SetEvent, SetWaitableTimer, TIMER_ALL_ACCESS,
    WaitForMultipleObjects, WaitForSingleObject,
};
use windows::core::{PCWSTR, Result};

/// Auto-reset event: one `set` wakes one wait, also when it comes first.
pub(crate) struct Event(OwnedHandle);

impl Event {
    pub fn new() -> Result<Self> {
        // SAFETY: the new handle is owned by nobody else.
        unsafe {
            let handle = CreateEventW(None, false, false, PCWSTR::null())?;
            Ok(Self(OwnedHandle::from_raw_handle(handle.0)))
        }
    }

    pub fn set(&self) {
        // SAFETY: the handle is valid as long as `self`. Setting a valid event cannot fail.
        let _ = unsafe { SetEvent(self.handle()) };
    }

    pub fn handle(&self) -> HANDLE {
        HANDLE(self.0.as_raw_handle())
    }
}

/// The timeouts of normal waits are rounded to the system tick (up to 15.6 ms), which is far too
/// coarse for pacing packets. High-resolution timers are not, and leave the system tick alone.
pub(crate) struct Timer(OwnedHandle);

impl Timer {
    pub fn new() -> Result<Self> {
        let create = |flags: u32| unsafe {
            CreateWaitableTimerExW(None, PCWSTR::null(), flags, TIMER_ALL_ACCESS.0)
        };
        let manual = CREATE_WAITABLE_TIMER_MANUAL_RESET;
        // Windows before 10 1803 does not know the flag.
        let handle =
            create(manual | CREATE_WAITABLE_TIMER_HIGH_RESOLUTION).or_else(|_| create(manual))?;
        // SAFETY: the new handle is owned by nobody else.
        Ok(Self(unsafe { OwnedHandle::from_raw_handle(handle.0) }))
    }

    fn arm(&self, after: Duration) -> Result<()> {
        let ticks = i64::try_from(after.as_nanos() / 100)
            .unwrap_or(i64::MAX)
            .max(1);
        // SAFETY: the handle is valid; negative due times are relative.
        unsafe { SetWaitableTimer(self.handle(), &-ticks, 0, None, None, false) }
    }

    fn handle(&self) -> HANDLE {
        HANDLE(self.0.as_raw_handle())
    }
}

/// Waits for the event or the deadline. True when the event was set.
pub(crate) fn wait(event: &Event, timer: &Timer, deadline: Option<Instant>) -> bool {
    let left = deadline.map(|d| d.saturating_duration_since(Instant::now()));
    // SAFETY: both handles outlive the calls.
    unsafe {
        let result = match left {
            None => WaitForSingleObject(event.handle(), INFINITE),
            Some(Duration::ZERO) => WaitForSingleObject(event.handle(), 0),
            Some(left) if timer.arm(left).is_ok() => {
                WaitForMultipleObjects(&[event.handle(), timer.handle()], false, INFINITE)
            }
            Some(left) => {
                WaitForSingleObject(event.handle(), left.as_millis().clamp(1, 1000) as u32)
            }
        };
        result == WAIT_OBJECT_0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_timer_is_precise_and_the_event_is_remembered() {
        let (event, timer) = (Event::new().unwrap(), Timer::new().unwrap());
        let start = Instant::now();
        for i in 1..=20u32 {
            assert!(!wait(
                &event,
                &timer,
                Some(start + Duration::from_millis(2) * i)
            ));
        }
        let took = start.elapsed();
        assert!(took >= Duration::from_micros(39_900), "{took:?}");
        // With the plain system tick this would take over 300 ms.
        assert!(took < Duration::from_millis(120), "{took:?}");
        event.set();
        assert!(wait(
            &event,
            &timer,
            Some(Instant::now() + Duration::from_secs(5))
        ));
        assert!(!wait(&event, &timer, Some(Instant::now())));
    }
}
