//! One clock for everything: the performance counter of Windows or the monotonic clock of Linux,
//! which capture, audio and the encoder share.

use std::sync::OnceLock;
use std::time::Duration;

/// A moment on the performance counter in 100 ns steps. Windows.Graphics.Capture and WASAPI
/// stamp with the same clock, so their times compare directly. On Linux it is `CLOCK_MONOTONIC`,
/// which `Instant`, X11 captures and PipeWire use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Timestamp(pub i64);

impl Timestamp {
    pub fn now() -> Self {
        Self(system::monotonic())
    }

    pub fn since(self, earlier: Self) -> Duration {
        Duration::from_nanos((self.0 - earlier.0).max(0) as u64 * 100)
    }

    /// Milliseconds since the Unix epoch. The offset is taken once, so that a correction of the
    /// wall clock during a stream cannot make times jump.
    pub fn epoch_ms(self) -> f64 {
        static OFFSET: OnceLock<i64> = OnceLock::new();
        let offset = *OFFSET.get_or_init(|| system::since_epoch() - Self::now().0);
        (self.0 + offset) as f64 / 10_000.0
    }
}

impl std::ops::Add<Duration> for Timestamp {
    type Output = Self;
    fn add(self, rhs: Duration) -> Self {
        Self(self.0 + ticks(rhs))
    }
}

impl std::ops::Sub<Duration> for Timestamp {
    type Output = Self;
    fn sub(self, rhs: Duration) -> Self {
        Self(self.0 - ticks(rhs))
    }
}

pub(crate) fn ticks(duration: Duration) -> i64 {
    (duration.as_nanos() / 100) as i64
}

/// Both clocks of Windows, in 100 ns steps.
#[cfg(windows)]
mod system {
    use std::sync::OnceLock;

    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
    use windows::Win32::System::SystemInformation::GetSystemTimePreciseAsFileTime;

    const TICKS_PER_SECOND: i128 = 10_000_000;
    /// 1601-01-01 to 1970-01-01 in 100 ns steps.
    const FILETIME_TO_UNIX: i64 = 116_444_736_000_000_000;

    pub fn monotonic() -> i64 {
        static FREQUENCY: OnceLock<i64> = OnceLock::new();
        let frequency = *FREQUENCY.get_or_init(|| {
            let mut value = 0;
            // Cannot fail since Windows XP; the fallback is what every current PC reports.
            unsafe { QueryPerformanceFrequency(&mut value) }
                .map(|()| value)
                .unwrap_or(10_000_000)
        });
        let mut counter = 0;
        let _ = unsafe { QueryPerformanceCounter(&mut counter) };
        (i128::from(counter) * TICKS_PER_SECOND / i128::from(frequency)) as i64
    }

    pub fn since_epoch() -> i64 {
        let FILETIME {
            dwLowDateTime: low,
            dwHighDateTime: high,
        } = unsafe { GetSystemTimePreciseAsFileTime() };
        ((i64::from(high) << 32) | i64::from(low)) - FILETIME_TO_UNIX
    }
}

/// Both clocks of Linux, in 100 ns steps.
#[cfg(target_os = "linux")]
mod system {
    pub fn monotonic() -> i64 {
        read(libc::CLOCK_MONOTONIC)
    }

    pub fn since_epoch() -> i64 {
        read(libc::CLOCK_REALTIME)
    }

    fn read(clock: libc::clockid_t) -> i64 {
        let mut now = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: writes one timespec. Cannot fail: both clocks exist on every Linux.
        unsafe { libc::clock_gettime(clock, &mut now) };
        now.tv_sec * 10_000_000 + now.tv_nsec / 100
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epoch_matches_the_system_clock() {
        let system = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64()
            * 1000.0;
        assert!((Timestamp::now().epoch_ms() - system).abs() < 50.0);
    }

    #[test]
    fn arithmetic() {
        let start = Timestamp(1_000);
        let later = start + Duration::from_millis(5);
        assert_eq!(later.since(start), Duration::from_millis(5));
        assert_eq!(start.since(later), Duration::ZERO);
        assert_eq!(later - Duration::from_millis(5), start);
    }
}
