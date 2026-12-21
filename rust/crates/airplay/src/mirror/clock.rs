// SPDX-License-Identifier: GPL-3.0-or-later
//! Screen mirroring clocks: picture and sound times on the receiver's time line. Protocol
//! knowledge from doubletake (LGPL-3.0-or-later), mirror.go (mediaClock, compactTimestamp).
//!
//! Times are "compact NTP" values, seconds << 32 | fraction.
//!  - NTP sessions: the receiver asks our timing port; we answer with Unix time plus the NTP epoch
//!    and it subtracts the epoch again, so picture times are plain Unix time.
//!  - PTP sessions: the receiver's clock is anchored from the X-Apple-RequestReceivedTimestamp and
//!    X-Apple-ProcessingTime headers of its SETUP and /feedback answers (milliseconds on its PTP
//!    time line), no PTP stack needed. Pictures also carry the time line id (its ClockID).
//!
//! The control thread writes the PTP mapping, the picture and sound threads read it: one small
//! value under a lock held only to copy it.

use farscreen_core::MediaTime;
use farscreen_raop::packets::NTP_UNIX_OFFSET;
use parking_lot::Mutex;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicI64, Ordering::Relaxed};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const FRAC: f64 = 4_294_967_296.0;
/// A capture time further than this from now is not believed (TypeScript: 5 s).
const MAX_CAPTURE_SKEW_MS: f64 = 5000.0;

/// The timing protocol of a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Timing {
    Ntp,
    Ptp,
}

impl Timing {
    /// As SETUP spells it.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Ntp => "NTP",
            Self::Ptp => "PTP",
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Ptp {
    timeline: u64,
    /// Local ms and receiver ms of one moment.
    anchor: Option<(f64, f64)>,
}

/// The clock of one session.
pub(crate) struct Clock {
    pub(crate) timing: Timing,
    /// Unix ms at one Instant, read once: a change of the computer's time cannot make it jump.
    wall: (Instant, f64),
    /// Microseconds from `MediaTime` to local time: the smallest seen of arrival minus encoded.
    media_offset: AtomicI64,
    ptp: Mutex<Ptp>,
}

impl Clock {
    pub(crate) fn new(timing: Timing) -> Self {
        let unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        Self {
            timing,
            wall: (Instant::now(), millis(unix)),
            media_offset: AtomicI64::new(i64::MAX),
            ptp: Mutex::new(Ptp::default()),
        }
    }

    /// Unix ms of `at`.
    pub(crate) fn local(&self, at: Instant) -> f64 {
        match at.checked_duration_since(self.wall.0) {
            Some(later) => self.wall.1 + millis(later),
            None => self.wall.1 - millis(self.wall.0 - at),
        }
    }

    /// Unix ms now.
    pub(crate) fn now(&self) -> f64 {
        self.local(Instant::now())
    }

    /// Unix time now, for timing replies.
    pub(crate) fn now_since_1970(&self) -> Duration {
        Duration::from_secs_f64(self.now().max(0.0) / 1000.0)
    }

    /// A picture stamped `encoded` arrived at `arrived`. core has no common reading of
    /// `MediaTime` and `Instant` and this crate cannot read the performance counter, so the
    /// offset is learnt: the smallest delay seen is closest to the true one.
    pub(crate) fn observe(&self, encoded: MediaTime, arrived: Instant) {
        let offset = (self.local(arrived) * 1000.0) as i64 - encoded.0 / 10;
        self.media_offset.fetch_min(offset, Relaxed);
    }

    /// Unix ms of a capture time; `now` when unknown or implausible.
    pub(crate) fn media_ms(&self, stamp: MediaTime, now: f64) -> f64 {
        let offset = self.media_offset.load(Relaxed);
        if offset == i64::MAX {
            return now;
        }
        let mapped = (stamp.0 / 10).saturating_add(offset) as f64 / 1000.0;
        if (mapped - now).abs() < MAX_CAPTURE_SKEW_MS {
            mapped
        } else {
            now
        }
    }

    /// Whether picture times can be made: always with NTP, with PTP once the receiver's clock
    /// and time line are known.
    pub(crate) fn ready(&self) -> bool {
        if self.timing == Timing::Ntp {
            return true;
        }
        let ptp = *self.ptp.lock();
        ptp.timeline != 0 && ptp.anchor.is_some()
    }

    /// PTP: the answer that set up the session (timingPeerInfo.ClockID and timing headers).
    pub(crate) fn configure(
        &self,
        clock_id: Option<u64>,
        headers: &BTreeMap<String, String>,
        received: f64,
    ) {
        if self.timing != Timing::Ptp {
            return;
        }
        if let Some(id) = clock_id {
            self.set_timeline(id);
        }
        self.reanchor(headers, received, true);
    }

    /// PTP: a newer time line announced on the event channel (updateTimingPeerInfo).
    pub(crate) fn set_timeline(&self, id: u64) {
        if self.timing == Timing::Ptp && id != 0 {
            self.ptp.lock().timeline = id;
        }
    }

    /// PTP: a later answer (POST /feedback) refines the mapping. Never moves the clock back:
    /// network delay makes a fresh reading look older than the mapping in use.
    pub(crate) fn reanchor(
        &self,
        headers: &BTreeMap<String, String>,
        received: f64,
        initial: bool,
    ) -> bool {
        if self.timing != Timing::Ptp {
            return false;
        }
        let Some(remote) = receiver_time(headers) else {
            return false;
        };
        let mut ptp = self.ptp.lock();
        let remote = match ptp.anchor {
            Some((local, before)) if !initial && received >= local => {
                remote.max(before + (received - local))
            }
            _ => remote,
        };
        ptp.anchor = Some((received, remote));
        true
    }

    /// PTP: receiver ms of local ms `local`, and the time line.
    fn remote(&self, local: f64) -> Option<(f64, u64)> {
        let ptp = *self.ptp.lock();
        let (at, remote) = ptp.anchor?;
        (ptp.timeline != 0).then_some((remote + (local - at), ptp.timeline))
    }

    /// Presentation time of a picture due at local ms `due`, and its time line (0 with NTP).
    pub(crate) fn picture(&self, due: f64) -> Option<(u64, u64)> {
        match self.timing {
            Timing::Ntp => Some((compact(due), 0)),
            Timing::Ptp => self.remote(due).map(|(ms, id)| (compact(ms), id)),
        }
    }

    /// Network time of local ms `at` as a sync packet carries it: NTP time since 1900, or
    /// nanoseconds on the receiver's time line, with the time line.
    pub(crate) fn sound(&self, at: f64) -> Option<(u64, u64)> {
        match self.timing {
            Timing::Ntp => Some((compact(at).wrapping_add(NTP_UNIX_OFFSET << 32), 0)),
            Timing::Ptp => self
                .remote(at)
                .map(|(ms, id)| ((ms * 1e6).round().max(0.0) as u64, id)),
        }
    }
}

/// Receiver ms on its PTP time line from the timing headers of one of its answers.
pub(crate) fn receiver_time(headers: &BTreeMap<String, String>) -> Option<f64> {
    let read = |key: &str, most: usize| {
        let text = headers.get(key)?;
        if text.is_empty() || text.len() > most || !text.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        text.parse::<f64>().ok()
    };
    Some(read("x-apple-requestreceivedtimestamp", 15)? + read("x-apple-processingtime", 9)?)
}

/// Milliseconds as a compact NTP value (seconds << 32 | fraction). Values at or below 0 give 0.
pub(crate) fn compact(ms: f64) -> u64 {
    if ms.is_nan() || ms <= 0.0 {
        return 0;
    }
    let seconds = (ms / 1000.0).floor();
    let fraction = (((ms - seconds * 1000.0) / 1000.0) * FRAC)
        .floor()
        .min(FRAC - 1.0);
    ((seconds as u64) << 32) | fraction as u64
}

/// Inverse of [`compact`].
#[cfg(test)]
pub(crate) fn compact_ms(ts: u64) -> f64 {
    (ts >> 32) as f64 * 1000.0 + f64::from(ts as u32) / FRAC * 1000.0
}

fn millis(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(received: &str, processing: &str) -> BTreeMap<String, String> {
        BTreeMap::from([
            ("x-apple-requestreceivedtimestamp".into(), received.into()),
            ("x-apple-processingtime".into(), processing.into()),
        ])
    }

    #[test]
    fn compact_timestamps_round_trip() {
        // From "codec packet, avcC parsing and NAL length rewriting" of mirror.test.ts.
        let ms = 1_700_000_000_123.5;
        assert!((compact_ms(compact(ms)) - ms).abs() < 0.001);
        assert_eq!(compact(-5.0), 0);
        assert_eq!(compact(f64::NAN), 0);
    }

    #[test]
    fn ptp_mapping_follows_the_receiver_and_never_goes_back() {
        let clock = Clock::new(Timing::Ptp);
        assert!(!clock.ready());
        assert_eq!(clock.picture(10.0), None);
        clock.configure(Some(7), &headers("9999", "1"), 2000.0);
        assert!(clock.ready());
        assert_eq!(clock.picture(2500.0), Some((compact(10_500.0), 7)));
        // A reading that looks older than the projection keeps the projection.
        assert!(clock.reanchor(&headers("10000", "0"), 2400.0, false));
        assert_eq!(clock.picture(2500.0), Some((compact(10_500.0), 7)));
        clock.set_timeline(9);
        clock.set_timeline(0);
        assert_eq!(clock.sound(2500.0), Some((10_500_000_000, 9)));
        assert!(!clock.reanchor(&headers("12a", "1"), 2600.0, false));
        assert!(receiver_time(&headers("1234567890123456", "1")).is_none());
    }

    #[test]
    fn ntp_times_are_unix_time_and_sound_counts_from_1900() {
        let clock = Clock::new(Timing::Ntp);
        assert!(clock.ready());
        assert_eq!(clock.picture(1000.0), Some((1 << 32, 0)));
        assert_eq!(clock.sound(1000.0), Some(((1 + NTP_UNIX_OFFSET) << 32, 0)));
        assert!(!clock.reanchor(&headers("1", "1"), 1.0, true));
    }

    #[test]
    fn capture_times_follow_the_smallest_delay_seen() {
        let clock = Clock::new(Timing::Ntp);
        let start = Instant::now();
        let now = clock.local(start);
        assert_eq!(clock.media_ms(MediaTime(0), now), now, "unknown at first");
        // Encoded at media time 1 s, seen 3 ms and then 1 ms later.
        clock.observe(MediaTime(10_000_000), start + Duration::from_millis(3));
        clock.observe(MediaTime(10_000_000), start + Duration::from_millis(1));
        clock.observe(MediaTime(10_000_000), start + Duration::from_millis(9));
        let mapped = clock.media_ms(MediaTime(10_000_000), now);
        assert!((mapped - (now + 1.0)).abs() < 0.01, "{}", mapped - now);
        // Far from now: not believed.
        assert_eq!(clock.media_ms(MediaTime(900_000_000), now), now);
    }
}
