//! The clocks of capture, sound and the contract. `Instant`, video's `Timestamp` and `MediaTime`
//! all count the performance counter, on Linux `CLOCK_MONOTONIC`, so one pair of readings converts
//! between them for good.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use farscreen_core::MediaTime;
use farscreen_video::Timestamp;

/// One moment read from both clocks.
fn pair() -> (Instant, Timestamp) {
    static PAIR: OnceLock<(Instant, Timestamp)> = OnceLock::new();
    *PAIR.get_or_init(|| (Instant::now(), Timestamp::now()))
}

/// The moment `at` on the clock of the contract.
pub(crate) fn media_time(at: Instant) -> MediaTime {
    let (instant, stamp) = pair();
    MediaTime::from_instant(at, (instant, MediaTime(stamp.0)))
}

/// The moment `at` on video's clock.
pub(crate) fn timestamp(at: Instant) -> Timestamp {
    Timestamp(media_time(at).0)
}

/// The moment `time` as an `Instant`, for rtc.
pub(crate) fn instant(time: Timestamp) -> Instant {
    let (instant, stamp) = pair();
    let steps = |ticks: i64| Duration::from_nanos(ticks.unsigned_abs() * 100);
    if time.0 >= stamp.0 {
        instant + steps(time.0 - stamp.0)
    } else {
        // An Instant before the process began cannot be told; such pictures do not exist.
        instant
            .checked_sub(steps(stamp.0 - time.0))
            .unwrap_or(instant)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_clocks_agree() {
        let now = Instant::now();
        let stamp = timestamp(now);
        let back = instant(stamp);
        let off = back.max(now) - back.min(now);
        assert!(off < Duration::from_micros(1), "{off:?}");
        // Both run from the performance counter: read together, they stay within a millisecond.
        let (a, b) = (Timestamp::now(), timestamp(Instant::now()));
        assert!((a.0 - b.0).abs() < 10_000, "{} ticks apart", a.0 - b.0);
        let later = now + Duration::from_millis(40);
        assert_eq!(media_time(later).0 - media_time(now).0, 400_000);
    }
}
