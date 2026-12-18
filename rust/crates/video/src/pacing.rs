//! Decides when the next picture leaves. Screen capture only delivers pictures when something
//! changes; encoders and receivers need them flowing all the time.

use std::time::Duration;

use crate::clock::Timestamp;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pacing {
    /// A picture every 1/fps, also when nothing changes. For recordings and AirPlay.
    Constant,
    /// New pictures leave at once, unchanged ones are repeated slowly. For WebRTC.
    Live,
}

const LIVE_REPEAT: Duration = Duration::from_millis(125);
/// The first repeat comes sooner: encoders use it to sharpen the picture right after a change.
const LIVE_FIRST_REPEAT: Duration = Duration::from_millis(50);

#[derive(Debug)]
pub(crate) struct Pacer {
    pacing: Pacing,
    interval: Duration,
    due: Timestamp,
    /// The picture that left last was a repeat.
    repeating: bool,
}

impl Pacer {
    pub fn new(pacing: Pacing, fps: u32, now: Timestamp) -> Self {
        Self {
            pacing,
            interval: interval(fps),
            due: now,
            repeating: false,
        }
    }

    pub fn set_fps(&mut self, fps: u32) {
        self.interval = interval(fps);
    }

    /// When to send next. `fresh` is true when there is a picture that has not been sent yet.
    pub fn next(&self, fresh: bool) -> Timestamp {
        match self.pacing {
            Pacing::Constant => self.due,
            // The source often runs at exactly our rate; tolerate its jitter instead of slipping
            // a frame.
            Pacing::Live if fresh => self.due - self.interval / 4,
            Pacing::Live => {
                let repeat = if self.repeating {
                    LIVE_REPEAT
                } else {
                    LIVE_FIRST_REPEAT
                };
                self.due + repeat.saturating_sub(self.interval)
            }
        }
    }

    pub fn sent(&mut self, now: Timestamp, fresh: bool) {
        self.repeating = !fresh;
        // Advance from the planned time, so lateness does not add up to a lower frame rate.
        let earliest = match self.pacing {
            Pacing::Live => now + self.interval * 3 / 4,
            Pacing::Constant => now - self.interval / 2,
        };
        self.due = (self.due + self.interval).max(earliest);
    }
}

fn interval(fps: u32) -> Duration {
    Duration::from_secs(1) / fps.max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: i64 = 10_000;

    /// Runs the pacer against a source that changes at the given times and returns what it sends.
    fn run(pacing: Pacing, fps: u32, changes: &[i64], until: i64) -> Vec<(i64, bool)> {
        let mut pacer = Pacer::new(pacing, fps, Timestamp(0));
        let mut sent = Vec::new();
        let mut taken = 0;
        for ms in 0..until {
            let now = Timestamp(ms * MS);
            let arrived = changes.iter().filter(|at| **at <= ms).count();
            let fresh = arrived > taken;
            if now >= pacer.next(fresh) {
                pacer.sent(now, fresh);
                taken = arrived;
                sent.push((ms, fresh));
            }
        }
        sent
    }

    #[test]
    fn constant_holds_the_rate_of_a_still_picture() {
        assert_eq!(run(Pacing::Constant, 30, &[0], 10_000).len(), 300);
        let sent = run(Pacing::Constant, 60, &[0], 10_000).len();
        assert!((599..=601).contains(&sent), "{sent}");
    }

    #[test]
    fn constant_limits_a_fast_source() {
        let changes: Vec<i64> = (0..1000).step_by(8).collect();
        let sent = run(Pacing::Constant, 30, &changes, 1000).len();
        assert!((30..=31).contains(&sent), "{sent}");
    }

    #[test]
    fn constant_does_not_catch_up_after_a_long_stall() {
        let mut pacer = Pacer::new(Pacing::Constant, 50, Timestamp(0));
        pacer.sent(Timestamp(0), true);
        pacer.sent(Timestamp(5000 * MS), true);
        assert_eq!(pacer.next(false), Timestamp(4990 * MS));
        pacer.sent(Timestamp(5000 * MS), false);
        assert_eq!(pacer.next(false), Timestamp(5010 * MS));
    }

    #[test]
    fn live_repeats_slowly() {
        let sent = run(Pacing::Live, 50, &[0], 400);
        assert_eq!(sent[0], (0, true));
        let gaps: Vec<i64> = sent.windows(2).map(|pair| pair[1].0 - pair[0].0).collect();
        assert_eq!(gaps[0], 50);
        assert!(
            gaps[1..].iter().all(|gap| (120..=125).contains(gap)),
            "{gaps:?}"
        );
    }

    #[test]
    fn live_sends_changes_at_once() {
        let sent = run(Pacing::Live, 60, &[0, 200, 333], 400);
        assert!(sent.contains(&(200, true)));
        assert!(sent.contains(&(333, true)));
    }

    #[test]
    fn live_limits_a_fast_source() {
        let changes: Vec<i64> = (0..2000).step_by(4).collect();
        let sent = run(Pacing::Live, 30, &changes, 2000).len();
        assert!((58..=72).contains(&sent), "{sent}");
    }
}
