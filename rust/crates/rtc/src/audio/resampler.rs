//! Streaming stereo resampler for any ratio, also one that changes slightly all the time.
//!
//! Sound devices run on their own clock, so even 48 kHz to 48 kHz is never exactly 1:1 over time.
//! A windowed sinc filter is tabulated at `PHASES` positions between two samples and interpolated
//! linearly, which keeps the error below what 16-bit samples can express.

const TAPS: usize = 48;
const PHASES: usize = 512;
const CHANNELS: usize = 2;

pub(crate) struct Resampler {
    taps: usize,
    /// `PHASES + 1` filters of `taps` coefficients.
    bank: Vec<f32>,
    /// Input frames per output frame.
    step: f64,
    /// Interleaved input that is still needed.
    input: Vec<f32>,
    /// Position of the next output frame, in frames of `input`.
    position: f64,
}

/// Zeroth-order modified Bessel function, for the Kaiser window.
fn bessel0(x: f64) -> f64 {
    let (mut sum, mut term) = (1.0, 1.0);
    for k in 1..32 {
        term *= (x / f64::from(2 * k)).powi(2);
        sum += term;
    }
    sum
}

impl Resampler {
    pub fn new(input_rate: u32, output_rate: u32) -> Self {
        let step = f64::from(input_rate) / f64::from(output_rate);
        // Going down, the filter has to be longer by the same factor to be as steep.
        let taps = (TAPS as f64 * step.max(1.0)).ceil() as usize;
        let taps = taps + taps % 2;
        let cutoff = 0.5 * (1.0 / step).min(1.0) * 0.955;
        let beta = 8.0;
        let peak = bessel0(beta);
        let half = taps as f64 / 2.0;
        let mut bank = Vec::with_capacity((PHASES + 1) * taps);
        for phase in 0..=PHASES {
            let row = bank.len();
            let mut sum = 0.0;
            for tap in 0..taps {
                let x = tap as f64 - half + 1.0 - phase as f64 / PHASES as f64;
                let r = x / half;
                let window = if r.abs() >= 1.0 {
                    0.0
                } else {
                    bessel0(beta * (1.0 - r * r).sqrt()) / peak
                };
                let angle = std::f64::consts::PI * x;
                let sinc = if x == 0.0 {
                    2.0 * cutoff
                } else {
                    (2.0 * cutoff * angle).sin() / angle
                };
                sum += sinc * window;
                bank.push((sinc * window) as f32);
            }
            // Unity gain at DC for every phase, or the phases would modulate the signal.
            bank[row..].iter_mut().for_each(|c| *c /= sum as f32);
        }
        let mut resampler = Self {
            taps,
            bank,
            step,
            input: Vec::new(),
            position: 0.0,
        };
        resampler.reset();
        resampler
    }

    /// Forgets what came before, for use after a gap.
    pub fn reset(&mut self) {
        self.input.clear();
        self.input.resize(self.taps * CHANNELS, 0.0);
        self.position = (self.taps / 2) as f64;
    }

    /// Appends the output for `input` to `out`. `correction` speeds the input up (above 0) or
    /// slows it down, as a fraction.
    pub fn process(&mut self, input: &[f32], correction: f64, out: &mut Vec<f32>) {
        self.input.extend_from_slice(input);
        let frames = self.input.len() / CHANNELS;
        let half = self.taps / 2;
        let step = self.step * (1.0 + correction);
        loop {
            let base = self.position as usize;
            if base + half >= frames {
                break;
            }
            let phase = (self.position - base as f64) * PHASES as f64;
            let row = (phase as usize).min(PHASES - 1);
            let between = (phase - row as f64) as f32;
            let (near, far) = self.bank[row * self.taps..(row + 2) * self.taps].split_at(self.taps);
            let from = (base + 1 - half) * CHANNELS;
            let window = &self.input[from..from + self.taps * CHANNELS];
            let (mut left, mut right) = (0.0, 0.0);
            for ((near, far), frame) in near.iter().zip(far).zip(window.as_chunks::<CHANNELS>().0) {
                let c = near + (far - near) * between;
                left += c * frame[0];
                right += c * frame[1];
            }
            out.extend_from_slice(&[left, right]);
            self.position += step;
        }
        let used = (self.position as usize + 1)
            .saturating_sub(half)
            .min(frames);
        self.input.drain(..used * CHANNELS);
        self.position -= used as f64;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::TAU;

    fn sine(rate: f64, hz: f64, frames: usize) -> Vec<f32> {
        (0..frames)
            .flat_map(|i| {
                let t = TAU * hz * i as f64 / rate;
                [(t.sin() * 0.5) as f32, (t.cos() * 0.5) as f32]
            })
            .collect()
    }

    /// Level of everything but the best fitting sine of this frequency, in dB below that sine.
    fn noise_db(samples: &[f32], rate: f64, hz: f64) -> f64 {
        let n = samples.len() / 2;
        let (mut s, mut c, mut cross, mut ss, mut cc) = (0.0, 0.0, 0.0, 0.0, 0.0);
        let wave = |i: usize| (TAU * hz * i as f64 / rate).sin_cos();
        for i in 0..n {
            let x = f64::from(samples[i * 2]);
            let (ws, wc) = wave(i);
            s += x * ws;
            c += x * wc;
            cross += ws * wc;
            ss += ws * ws;
            cc += wc * wc;
        }
        let det = ss * cc - cross * cross;
        let (a, b) = ((s * cc - c * cross) / det, (c * ss - s * cross) / det);
        let rest: f64 = (0..n)
            .map(|i| (f64::from(samples[i * 2]) - a * wave(i).0 - b * wave(i).1).powi(2))
            .sum::<f64>()
            / n as f64;
        10.0 * (rest / ((a * a + b * b) / 2.0)).log10()
    }

    fn convert(from: u32, to: u32, hz: f64, correction: f64) -> Vec<f32> {
        let mut r = Resampler::new(from, to);
        let mut out = Vec::new();
        for chunk in sine(from.into(), hz, from as usize).chunks(882) {
            r.process(chunk, correction, &mut out);
        }
        out
    }

    #[test]
    fn keeps_tones_clean_at_all_usual_rates() {
        for (from, to) in [
            (48000, 48000),
            (48000, 44100),
            (44100, 48000),
            (96000, 48000),
            (192000, 44100),
        ] {
            for hz in [441.0, 1000.0, 9000.0, 15000.0] {
                let out = convert(from, to, hz, 0.0);
                let expected = to as usize * 2;
                assert!(
                    out.len().abs_diff(expected) < 200,
                    "{from}->{to}: {} of {expected}",
                    out.len()
                );
                // The filter needs a moment to fill.
                let steady = &out[2000..2000 + 2 * (to as usize * 4 / 5)];
                let noise = noise_db(steady, to.into(), hz);
                assert!(noise < -75.0, "{from}->{to} at {hz} Hz: {noise:.1} dB");
            }
        }
    }

    #[test]
    fn removes_what_the_output_cannot_hold() {
        let out = convert(96000, 44100, 30000.0, 0.0);
        let peak = out[4000..].iter().fold(0f32, |m, x| m.max(x.abs()));
        assert!(peak < 0.0005, "{peak}");
    }

    #[test]
    fn a_correction_changes_the_speed_by_exactly_that() {
        let frames = |correction| convert(48000, 48000, 1000.0, correction).len() as i64 / 2;
        assert!((frames(0.0) - frames(0.001) - 48).abs() <= 1);
        assert!((frames(-0.001) - frames(0.0) - 48).abs() <= 1);
        let out = convert(48000, 48000, 1000.0, 0.0003);
        let noise = noise_db(&out[2000..80000], 48000.0, 1000.3);
        assert!(noise < -75.0, "{noise:.1} dB");
    }
}
