//! AAC-LC from an encoder of the system.

#[cfg_attr(windows, path = "aac/windows.rs")]
#[cfg_attr(target_os = "linux", path = "aac/linux.rs")]
mod system;

use std::collections::VecDeque;
use std::time::Duration;

use bytes::Bytes;
use farscreen_core::{AacFrame, MediaTime, PcmBlock};

use crate::error::{CodecError, Result};
use system::Transform;

/// Sample pairs in one AAC frame.
pub const AAC_FRAME: u32 = 1024;

/// Everything the encoder can do for stereo.
const BITRATES: [u32; 4] = [96, 128, 160, 192];

const WHAT: &str = "encode AAC";

/// Turns stereo sound into raw AAC-LC frames without ADTS headers. Each frame is stamped with the
/// time when its first sample was captured, so the delay of the encoder does not show.
pub struct AacEncoder {
    /// Its frame `k` since the last reset begins with sample pair `1024 k`.
    transform: Transform,
    sample_rate: u32,
    /// The next sample pair that the source should deliver.
    expected: Option<u64>,
    /// Sample pairs given to the encoder since it was last reset.
    fed: i64,
    /// Frames that came out since then.
    made: i64,
    /// When the sound at a position of `fed` was captured, oldest first.
    times: VecDeque<(i64, MediaTime)>,
}

impl AacEncoder {
    /// `sample_rate` is 44100 or 48000. The nearest possible bitrate is used: 96, 128, 160 or 192
    /// kbit/s.
    pub fn new(sample_rate: u32, kbps: u32) -> Result<Self> {
        if !matches!(sample_rate, 44_100 | 48_000) {
            return Err(CodecError::Parameters("AAC needs 44.1 or 48 kHz"));
        }
        Ok(Self {
            transform: Transform::new(sample_rate, nearest_bitrate(kbps))?,
            sample_rate,
            expected: None,
            fed: 0,
            made: 0,
            times: VecDeque::new(),
        })
    }

    /// The `AudioSpecificConfig` that MP4 needs.
    pub fn config(&self) -> [u8; 2] {
        config(self.sample_rate)
    }

    /// Lost sound of up to a second becomes silence, so that frames follow each other without a
    /// hole. After a longer gap the times jump.
    pub fn encode(&mut self, block: &PcmBlock) -> Result<Vec<AacFrame>> {
        let mut frames = Vec::new();
        let pairs = (block.samples.len() / 2) as u64;
        let lost = self
            .expected
            .map_or(0, |expected| block.first_frame.saturating_sub(expected));
        if lost > u64::from(self.sample_rate) {
            frames = self.finish()?;
        } else if lost > 0 {
            let silence = vec![0; lost as usize * 2];
            let began = block.captured - self.duration(lost as i64);
            self.feed(&silence, began, &mut frames)?;
        }
        self.expected = Some(block.first_frame + pairs);
        self.feed(&block.samples, block.captured, &mut frames)?;
        Ok(frames)
    }

    /// Returns what is still inside. After that, a new stream can begin.
    pub fn finish(&mut self) -> Result<Vec<AacFrame>> {
        let mut frames = Vec::new();
        let made = self.transform.drain()?;
        self.stamp(made, &mut frames);
        self.reset()?;
        Ok(frames)
    }

    /// Forgets what is still inside, for a pause or a seek.
    pub fn reset(&mut self) -> Result<()> {
        self.transform.reset()?;
        (self.expected, self.fed, self.made) = (None, 0, 0);
        self.times.clear();
        Ok(())
    }

    fn feed(&mut self, sound: &[i16], at: MediaTime, out: &mut Vec<AacFrame>) -> Result<()> {
        let sound = &sound[..sound.len() / 2 * 2];
        if sound.is_empty() {
            return Ok(());
        }
        self.times.push_back((self.fed, at));
        let begins = self.ticks(self.fed);
        self.fed += (sound.len() / 2) as i64;
        let ends = self.ticks(self.fed);
        let made = self.transform.feed(sound, begins..ends)?;
        self.stamp(made, out);
        Ok(())
    }

    fn stamp(&mut self, made: Vec<Bytes>, out: &mut Vec<AacFrame>) {
        for data in made {
            let position = self.made * i64::from(AAC_FRAME);
            self.made += 1;
            if let Some(captured) = self.captured(position) {
                out.push(AacFrame { data, captured });
            }
        }
    }

    /// When the sound at this position was captured.
    fn captured(&mut self, position: i64) -> Option<MediaTime> {
        while self.times.get(1).is_some_and(|next| next.0 <= position) {
            self.times.pop_front();
        }
        let (from, at) = *self.times.front()?;
        Some(match position - from {
            after @ 0.. => at + self.duration(after),
            before => at - self.duration(-before),
        })
    }

    /// In steps of 100 ns.
    fn ticks(&self, pairs: i64) -> i64 {
        pairs * 10_000_000 / i64::from(self.sample_rate)
    }

    fn duration(&self, pairs: i64) -> Duration {
        Duration::from_nanos(self.ticks(pairs).unsigned_abs() * 100)
    }
}

/// Object type 2 (low complexity), the rate's index, two channels.
fn config(sample_rate: u32) -> [u8; 2] {
    let rate = if sample_rate == 48_000 { 3 } else { 4 };
    (2u16 << 11 | rate << 7 | 2 << 3).to_be_bytes()
}

fn nearest_bitrate(kbps: u32) -> u32 {
    let nearest = BITRATES.into_iter().min_by_key(|rate| rate.abs_diff(kbps));
    nearest.unwrap_or(128)
}

#[cfg(test)]
mod tests;
