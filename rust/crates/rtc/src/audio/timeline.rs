//! Turns captured sound, which comes in bursts or not at all, into blocks at exactly the speed of
//! the system clock. Pure: the current time is always passed in.
//!
//! The clock decides how many frames are due. The queue holds what was captured and not yet
//! delivered; a cushion in it hides the irregular arrival. A queue that runs dry is filled up with
//! silence, which is the normal case while nothing is playing. A slow control loop changes the
//! resampling ratio by parts per million so that the cushion stays the same size although the
//! sound device has a clock of its own.

use std::time::{Duration, Instant};

use super::resampler::Resampler;

/// Extra frames in the queue, on top of one burst, for late wake-ups.
const CUSHION: Duration = Duration::from_millis(12);
/// Far more than the cushion, for example after the device was blocked: skip instead of waiting
/// minutes for the control loop.
const SURPLUS: Duration = Duration::from_millis(60);
/// After a longer break (standby) the lost time is skipped, not delivered as a burst of silence.
const MAX_CATCH_UP: Duration = Duration::from_secs(2);
/// About 1.7 cents, which nobody hears. Real devices are off by less than a tenth of it.
const MAX_CORRECTION: f64 = 0.001;
/// Strength of the control loop per second: an error is gone after about 10 seconds.
const GAIN: f64 = 0.1;
/// Seconds at the start of a stretch in which bursts come irregularly, and then seconds in which
/// their usual arrival time is measured.
const WARM_UP: f64 = 1.0;
const MEASURE: f64 = 1.0;
const FADE: Duration = Duration::from_millis(15);

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct Counters {
    pub captured_frames: u64,
    pub silence_frames: u64,
    pub gaps: u64,
    pub skips: u64,
    pub correction_ppm: f64,
}

pub(crate) struct Block<'a> {
    pub frame_index: u64,
    pub captured: Instant,
    pub samples: &'a [f32],
}

pub(crate) struct Timeline {
    rate: u32,
    block: usize,
    /// When frame 0 was due.
    epoch: Instant,
    delivered: u64,
    queue: Vec<f32>,
    /// The queue ran dry, so the next burst starts a new stretch of sound.
    dry: bool,
    /// Frames the queue should hold right after a burst.
    target: i64,
    /// Seconds from the moment at which the last sound of a burst is heard to that of the burst.
    /// Taken over now and then only, so that the times of the blocks do not jitter.
    pub age: f64,
    /// The same in frames, as it was taken over.
    aged: i64,
    resampler: Option<(u32, Resampler)>,
    /// Smoothed error of the queue length, in seconds.
    excess: f64,
    /// Seconds of sound since the queue was dry.
    stretch: f64,
    integral: f64,
    gain: f32,
    pub paused: bool,
    pub counters: Counters,
}

impl Timeline {
    pub fn new(rate: u32, block: usize, now: Instant) -> Self {
        Self {
            rate,
            block,
            epoch: now,
            delivered: 0,
            queue: Vec::new(),
            dry: true,
            target: 0,
            age: 0.0,
            aged: 0,
            resampler: None,
            excess: 0.0,
            stretch: 0.0,
            integral: 0.0,
            gain: 1.0,
            paused: false,
            counters: Counters::default(),
        }
    }

    /// Starts now, ready for sound at `input_rate`. Building the filter takes a few milliseconds,
    /// which the thread that delivers should not have to spend.
    pub fn start(input_rate: u32, rate: u32, block: usize) -> Self {
        let resampler = Resampler::new(input_rate, rate);
        Self {
            resampler: Some((input_rate, resampler)),
            ..Self::new(rate, block, Instant::now())
        }
    }

    fn frames(&self, time: Duration) -> i64 {
        (time.as_nanos() * u128::from(self.rate) / 1_000_000_000) as i64
    }

    fn time(&self, frames: u64) -> Duration {
        Duration::from_nanos((u128::from(frames) * 1_000_000_000 / u128::from(self.rate)) as u64)
    }

    /// Frames that should have been delivered by now.
    fn due(&self, now: Instant) -> i64 {
        self.frames(now.saturating_duration_since(self.epoch))
    }

    /// Takes one burst of interleaved stereo samples, just captured at `rate`.
    pub fn push(&mut self, samples: &[f32], rate: u32, now: Instant) {
        if samples.is_empty() {
            return;
        }
        if self.resampler.as_ref().is_none_or(|(r, _)| *r != rate) {
            self.resampler = Some((rate, Resampler::new(rate, self.rate)));
            self.integral = 0.0; // another device has another clock error
        }
        let before = self.queue.len();
        let settled = self.stretch >= WARM_UP + MEASURE;
        let proportional = if settled { self.excess * GAIN } else { 0.0 };
        let correction = (proportional + self.integral).clamp(-MAX_CORRECTION, MAX_CORRECTION);
        if let Some((_, resampler)) = &mut self.resampler {
            if self.dry {
                resampler.reset();
            }
            resampler.process(samples, correction, &mut self.queue);
        }
        let added = (self.queue.len() - before) / 2;
        self.counters.captured_frames += added as u64;
        self.counters.correction_ppm = correction * 1e6;

        // Captured frames ahead of the clock.
        let level = self.delivered as i64 + (self.queue.len() / 2) as i64 - self.due(now);
        if self.dry {
            self.dry = false;
            self.excess = 0.0;
            self.stretch = 0.0;
            self.target = added as i64 + self.frames(CUSHION);
            self.take_age();
            let missing = (self.target - level).max(0) as usize;
            self.queue
                .splice(before..before, std::iter::repeat_n(0.0, missing * 2));
            self.counters.silence_frames += missing as u64;
            return;
        }
        let surplus = level - self.target;
        if surplus > self.frames(SURPLUS) {
            let surplus = (surplus as usize).min(self.queue.len() / 2);
            self.queue.drain(..surplus * 2);
            self.counters.skips += 1;
            self.excess = 0.0;
            return;
        }
        let seconds = samples.len() as f64 / 2.0 / f64::from(rate);
        let error = surplus as f64 / f64::from(self.rate);
        self.stretch += seconds;
        let measured = self.stretch - WARM_UP;
        if measured <= 0.0 {
            return;
        }
        // The mean while measuring, then smoothed over about a second.
        self.excess += (error - self.excess) * (seconds / measured.min(1.0)).min(1.0);
        if settled {
            self.integral += self.excess * seconds * GAIN * GAIN / 4.0;
            self.integral = self.integral.clamp(-MAX_CORRECTION, MAX_CORRECTION);
        } else if measured >= MEASURE {
            // The first burst may have been an early or a late one. Its offset is not an error of
            // the clock, and correcting it would shift the pitch for no reason. But the cushion
            // must not get much smaller.
            let shift = (self.excess * f64::from(self.rate)) as i64;
            self.target += shift.max(-self.frames(CUSHION) / 2);
            self.take_age();
            self.excess = 0.0;
        }
    }

    fn take_age(&mut self) {
        self.aged = (self.age * f64::from(self.rate)) as i64;
    }

    /// The device was closed, so what comes next does not continue what came before.
    pub fn interrupt(&mut self) {
        self.dry = true;
    }

    /// Like `interrupt`, and what is waiting is not wanted any more.
    pub fn flush(&mut self) {
        self.queue.clear();
        self.dry = true;
    }

    /// Delivers every block that is due.
    pub fn deliver(&mut self, now: Instant, mut sink: impl FnMut(Block<'_>)) {
        let late = self.due(now) - self.delivered as i64;
        if late > self.frames(MAX_CATCH_UP) + self.block as i64 {
            self.epoch += self.time(late as u64 - self.block as u64);
            self.queue.clear();
            self.dry = true;
            self.counters.skips += 1;
        }
        let due = self.due(now) as u64;
        while self.delivered + self.block as u64 <= due {
            let wanted = self.block * 2;
            let missing = wanted.saturating_sub(self.queue.len());
            if missing > 0 {
                self.queue.resize(wanted, 0.0);
                self.counters.silence_frames += missing as u64 / 2;
                if !std::mem::replace(&mut self.dry, true) {
                    self.counters.gaps += 1;
                }
            }
            self.fade();
            // Sound that is captured right now waits in the queue for the length of the target.
            let due_at = self.epoch + self.time(self.delivered);
            let waited = self.target + self.aged;
            let captured = if waited >= 0 {
                due_at
                    .checked_sub(self.time(waited as u64))
                    .unwrap_or(due_at)
            } else {
                due_at + self.time(waited.unsigned_abs())
            };
            sink(Block {
                frame_index: self.delivered,
                captured,
                samples: &self.queue[..wanted],
            });
            self.queue.drain(..wanted);
            self.delivered += self.block as u64;
        }
    }

    /// Pausing is silence. A short ramp avoids a click.
    fn fade(&mut self) {
        let goal = if self.paused { 0.0 } else { 1.0 };
        if self.gain == 1.0 && !self.paused {
            return;
        }
        let step = 1.0 / (FADE.as_secs_f32() * self.rate as f32);
        for frame in self.queue[..self.block * 2].as_chunks_mut::<2>().0 {
            self.gain = if goal > self.gain {
                (self.gain + step).min(goal)
            } else {
                (self.gain - step).max(goal)
            };
            frame[0] *= self.gain;
            frame[1] *= self.gain;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    struct Sim {
        timeline: Timeline,
        start: Instant,
        out: Vec<f32>,
        blocks: u64,
    }

    impl Sim {
        fn new(rate: u32, block: usize) -> Self {
            let start = Instant::now();
            Self {
                timeline: Timeline::new(rate, block, start),
                start,
                out: Vec::new(),
                blocks: 0,
            }
        }

        fn deliver(&mut self, at: Duration) {
            let size = self.timeline.block;
            let (out, blocks) = (&mut self.out, &mut self.blocks);
            self.timeline.deliver(self.start + at, |b| {
                assert_eq!(b.frame_index, *blocks * size as u64);
                assert_eq!(b.samples.len(), size * 2);
                *blocks += 1;
                out.extend_from_slice(b.samples);
            });
        }

        /// A device with 10 ms bursts of a constant, one call per millisecond.
        fn play(&mut self, from: u32, to: u32) {
            for ms in from..to {
                if ms % 10 == 0 {
                    self.timeline.push(&[0.5; 960], 48000, self.start + MS * ms);
                }
                self.deliver(MS * ms);
            }
        }

        fn left(&self) -> Vec<f32> {
            self.out.as_chunks::<2>().0.iter().map(|f| f[0]).collect()
        }
    }

    #[test]
    fn silence_runs_at_the_speed_of_the_clock() {
        let mut sim = Sim::new(44100, 352);
        for ms in (5..=60_000).step_by(5) {
            sim.deliver(MS * ms);
        }
        assert_eq!(sim.blocks, 60 * 44100 / 352);
        assert_eq!(sim.timeline.counters.gaps, 0);
        assert!(sim.out.iter().all(|s| *s == 0.0));
    }

    /// A device whose clock is off, read every 5 ms with jitter, must never cause a gap.
    #[test]
    fn follows_a_device_with_its_own_clock() {
        for ppm in [-300.0, 0.0, 300.0] {
            let mut sim = Sim::new(48000, 960);
            let device_rate = 48000.0 * (1.0 + ppm / 1e6);
            let mut sent = 0u64;
            let mut phase = 0f32;
            for i in 1..24_000u32 {
                let at = MS * 5 * i + Duration::from_micros(u64::from(i * 7919 % 4000));
                while ((sent + 480) as f64) < at.as_secs_f64() * device_rate {
                    let mut burst = Vec::with_capacity(960);
                    for _ in 0..480 {
                        phase = (phase + 0.0573) % std::f32::consts::TAU;
                        burst.extend([phase.sin() * 0.1, 0.0]);
                    }
                    sim.timeline.push(&burst, 48000, sim.start + at);
                    sent += 480;
                }
                sim.deliver(at);
            }
            let c = sim.timeline.counters;
            assert_eq!((c.gaps, c.skips), (0, 0), "{ppm} ppm: {c:?}");
            assert!((c.correction_ppm - ppm).abs() < 60.0, "{ppm} ppm: {c:?}");
            // No step between two samples that is larger than those of the tone, so no clicks.
            let left = sim.left();
            assert!(
                left[4800..]
                    .windows(2)
                    .all(|w| (w[1] - w[0]).abs() < 0.0062)
            );
        }
    }

    #[test]
    fn sound_after_a_pause_gets_a_cushion_again() {
        let mut sim = Sim::new(48000, 480);
        sim.play(1, 500);
        for ms in 500..1500 {
            sim.deliver(MS * ms);
        }
        assert_eq!(sim.timeline.counters.gaps, 1);
        sim.play(1500, 2000);
        assert_eq!(sim.timeline.counters.gaps, 1);
        let left = sim.left();
        let at = |ms: usize| left[ms * 48];
        assert!(at(300) > 0.49 && at(1000) == 0.0 && at(1800) > 0.49);
        assert_eq!(sim.blocks, 199);
    }

    /// Too short to run dry, but the lost sound must not be made up for by playing slower.
    #[test]
    fn a_quick_change_of_the_device_restores_the_cushion() {
        let mut sim = Sim::new(48000, 480);
        sim.play(1, 4000);
        sim.timeline.interrupt();
        sim.deliver(MS * 4010);
        sim.play(4011, 8000);
        let c = sim.timeline.counters;
        assert!(c.gaps <= 1 && c.correction_ppm.abs() < 20.0, "{c:?}");
        assert_eq!(sim.blocks, 799);
    }

    /// The sound server knows how long the sound took to get here, or will take to the loudspeaker.
    #[test]
    fn blocks_tell_when_their_sound_is_heard() {
        for age in [0.0, 0.050, -0.200] {
            let mut sim = Sim::new(48000, 480);
            sim.timeline.age = age;
            sim.play(1, 1000);
            let start = sim.start;
            let mut heard = None;
            sim.timeline.deliver(start + MS * 1100, |b| {
                heard.get_or_insert(b.captured);
            });
            // Block 99 begins 990 ms after the start and waited for a burst and the cushion.
            let expected = 0.990 - 0.022 - age;
            let measured = (heard.unwrap() - start).as_secs_f64();
            assert!((measured - expected).abs() < 0.001, "{age}: {measured}");
        }
    }

    #[test]
    fn standby_does_not_cause_a_flood() {
        let mut sim = Sim::new(48000, 960);
        sim.deliver(MS * 1000);
        assert_eq!(sim.blocks, 50);
        sim.deliver(MS * 3_600_000);
        assert_eq!(sim.blocks, 51);
        sim.deliver(MS * 3_600_020);
        assert_eq!(sim.blocks, 52);
    }

    #[test]
    fn pausing_fades_to_digital_silence() {
        let mut sim = Sim::new(48000, 480);
        sim.play(1, 200);
        sim.timeline.paused = true;
        sim.play(200, 300);
        sim.timeline.paused = false;
        sim.play(300, 400);
        let left = sim.left();
        let at = |ms: usize| left[ms * 48];
        assert!(at(150) > 0.49 && at(250) == 0.0 && at(350) > 0.49);
        assert!(
            left[100 * 48..]
                .windows(2)
                .all(|w| (w[1] - w[0]).abs() < 0.001)
        );
    }
}
