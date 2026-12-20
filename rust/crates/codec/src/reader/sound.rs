//! Arithmetic for pieces of sound.

use std::time::Duration;

use super::Sound;

/// Time stamps of a container are often rounded to milliseconds. Below this, a difference is
/// rounding and not a gap.
const ROUNDING: Duration = Duration::from_millis(40);

pub(super) fn duration(pairs: usize, sample_rate: u32) -> Duration {
    Duration::from_nanos((pairs as u128 * 1_000_000_000 / u128::from(sample_rate.max(1))) as u64)
}

/// Rounded up.
pub(super) fn pairs(time: Duration, sample_rate: u32) -> u64 {
    (time.as_nanos() * u128::from(sample_rate)).div_ceil(1_000_000_000) as u64
}

/// Cuts off what lies before `from`. `None` when nothing is left.
pub(super) fn cut(mut sound: Sound, from: Duration) -> Option<Sound> {
    let early = from.saturating_sub(sound.time);
    if early.is_zero() {
        return Some(sound);
    }
    let pairs = usize::try_from(pairs(early, sound.sample_rate)).ok()?;
    if pairs >= sound.samples.len() / 2 {
        return None;
    }
    sound.samples.drain(..pairs * 2);
    sound.time += duration(pairs, sound.sample_rate);
    Some(sound)
}

/// Gives pieces of sound times that join without a gap.
#[derive(Debug, Default)]
pub(super) struct Timeline {
    /// Where the current stretch without a gap began, and its length in sample pairs.
    begin: Option<(Duration, usize)>,
}

impl Timeline {
    pub fn restart(&mut self) {
        self.begin = None;
    }

    pub fn place(&mut self, sound: &mut Sound) {
        let pairs = sound.samples.len() / 2;
        if let Some((begin, length)) = &mut self.begin {
            let expected = *begin + duration(*length, sound.sample_rate);
            if expected.abs_diff(sound.time) < ROUNDING {
                sound.time = expected;
                *length += pairs;
                return;
            }
        }
        self.begin = Some((sound.time, pairs));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sound(ms: u64, pairs: usize) -> Sound {
        Sound {
            time: Duration::from_millis(ms),
            sample_rate: 1000,
            samples: (0..pairs * 2).map(|n| n as f32).collect(),
        }
    }

    #[test]
    fn cuts_exactly_at_the_wanted_time() {
        let at = Duration::from_millis;
        assert_eq!(cut(sound(100, 50), at(90)), Some(sound(100, 50)));
        let half = cut(sound(100, 50), at(120)).unwrap();
        assert_eq!((half.time, half.samples.len()), (at(120), 60));
        assert_eq!(half.samples[0], 40.0);
        assert_eq!(cut(sound(100, 50), at(150)), None);
        assert_eq!(cut(sound(100, 50), Duration::MAX), None);
    }

    #[test]
    fn rounded_times_make_no_gaps_but_gaps_stay() {
        let mut timeline = Timeline::default();
        let times = [0, 51, 99, 500, 549].map(|ms| {
            let mut piece = sound(ms, 50);
            timeline.place(&mut piece);
            piece.time.as_millis()
        });
        assert_eq!(times, [0, 50, 100, 500, 550]);
        timeline.restart();
        let mut piece = sound(580, 50);
        timeline.place(&mut piece);
        assert_eq!(piece.time.as_millis(), 580);
    }
}
