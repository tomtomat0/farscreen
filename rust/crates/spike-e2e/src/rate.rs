//! Turns the bandwidth estimate of the connection into a bitrate for the video encoder.

use std::time::{Duration, Instant};

/// Below this the picture is useless anyway, and the estimate needs some traffic to recover.
const MIN_KBPS: u32 = 300;
/// Share of the estimate to use. The rest is for packet headers and for key frames.
const USABLE: f64 = 0.85;
/// Share of the ceiling to begin with, the same rule as the connection's first estimate.
const START: f64 = 0.6;
/// The encoder needs a second or two to settle, so it is not asked for more often than this.
const RAISE_EVERY: Duration = Duration::from_secs(1);
/// Too much traffic builds up delay at once, so going down must not wait as long.
const LOWER_EVERY: Duration = Duration::from_millis(250);
/// Larger steps up make the encoder insert a key frame.
const MAX_RAISE: f64 = 1.5;

/// Lowers the bitrate quickly and raises it slowly, and ignores small changes.
#[derive(Debug)]
pub struct RateAdapter {
    ceiling: u32,
    audio: u32,
    current: u32,
    estimate: Option<u32>,
    changed: Option<Instant>,
}

impl RateAdapter {
    /// `ceiling` is the bitrate the user chose, without sound.
    pub fn new(ceiling: u32, audio: u32) -> Self {
        let start = (f64::from(ceiling) * START * USABLE) as u32;
        Self {
            ceiling,
            audio,
            current: start.max(MIN_KBPS).min(ceiling),
            estimate: None,
            changed: None,
        }
    }

    pub fn current(&self) -> u32 {
        self.current
    }

    pub fn estimate(&mut self, kbps: u32) {
        self.estimate = Some(kbps);
    }

    /// The new bitrate, if it should change now. Must also be called now and then without a new
    /// estimate, because a change may have been put off.
    pub fn poll(&mut self, now: Instant) -> Option<u32> {
        let usable = (f64::from(self.estimate?) * USABLE) as u32;
        let target = usable
            .saturating_sub(self.audio)
            .max(MIN_KBPS)
            .min(self.ceiling);
        let waited = |pause| self.changed.is_none_or(|at| now >= at + pause);
        let next = if f64::from(target) < f64::from(self.current) * 0.95 {
            waited(LOWER_EVERY).then_some(target)?
        } else if f64::from(target) > f64::from(self.current) * 1.1
            || (target == self.ceiling && self.current < target)
        {
            let step = (f64::from(self.current) * MAX_RAISE) as u32;
            waited(RAISE_EVERY).then_some(target.min(step))?
        } else {
            return None;
        };
        self.current = next;
        self.changed = Some(now);
        Some(next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(start: Instant, ms: u64) -> Instant {
        start + Duration::from_millis(ms)
    }

    #[test]
    fn climbs_to_the_ceiling_in_steps() {
        let start = Instant::now();
        let mut rate = RateAdapter::new(8000, 128);
        assert_eq!(rate.current(), 4080);
        assert_eq!(rate.poll(start), None, "nothing is known yet");
        rate.estimate(16_000);
        assert_eq!(rate.poll(start), Some(6120));
        assert_eq!(rate.poll(at(start, 500)), None);
        assert_eq!(rate.poll(at(start, 1000)), Some(8000));
        assert_eq!(rate.poll(at(start, 5000)), None);
    }

    #[test]
    fn falls_at_once_and_stays_above_the_minimum() {
        let start = Instant::now();
        let mut rate = RateAdapter::new(8000, 128);
        rate.estimate(2000);
        assert_eq!(rate.poll(start), Some(1572));
        rate.estimate(100);
        assert_eq!(rate.poll(at(start, 100)), None);
        assert_eq!(rate.poll(at(start, 250)), Some(MIN_KBPS));
    }

    #[test]
    fn ignores_noise() {
        let start = Instant::now();
        let mut rate = RateAdapter::new(8000, 0);
        rate.estimate(4900);
        assert_eq!(rate.poll(start), None);
        rate.estimate(4700);
        assert_eq!(rate.poll(at(start, 5000)), None);
    }

    #[test]
    fn a_low_ceiling_wins_over_the_minimum() {
        assert_eq!(RateAdapter::new(200, 64).current(), 200);
    }
}
