//! Sound as the audio track of a connection.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use crate::AudioError;
use crate::audio::{
    CaptureHealth, OPUS_BLOCK_FRAMES, OPUS_SAMPLE_RATE, OpusEncoder, PcmBlock, PcmSource, PcmSpec,
    Subscription,
};
use crate::rtc::{AudioPacket, MediaSender};

/// Encodes the sound of the computer or of a file for one connection until it is dropped.
pub struct SoundTrack {
    subscription: Subscription,
    kbps: Arc<AtomicU32>,
}

impl SoundTrack {
    pub fn start(
        source: &dyn PcmSource,
        media: MediaSender,
        kbps: u32,
        mute_local: bool,
    ) -> Result<Self, AudioError> {
        let mut encoder = OpusEncoder::new(kbps)?;
        let wanted = Arc::new(AtomicU32::new(kbps));
        let mut current = kbps;
        let spec = PcmSpec {
            sample_rate: OPUS_SAMPLE_RATE,
            block_frames: OPUS_BLOCK_FRAMES,
            mute_local,
        };
        let shared = wanted.clone();
        let sink = move |block: PcmBlock<'_>| {
            let kbps = shared.load(Ordering::Relaxed);
            if kbps != current && encoder.set_bitrate(kbps).is_ok() {
                current = kbps;
            }
            match encoder.encode(block.samples) {
                Ok(data) => {
                    media.audio(AudioPacket {
                        data,
                        frame_index: block.frame_index,
                        captured: block.captured,
                    });
                }
                Err(err) => tracing::warn!(%err, "sound was not encoded"),
            }
        };
        Ok(Self {
            subscription: source.subscribe(spec, Box::new(sink))?,
            kbps: wanted,
        })
    }

    pub fn set_bitrate(&self, kbps: u32) {
        self.kbps.store(kbps, Ordering::Relaxed);
    }

    /// While paused, the track goes on with silence.
    pub fn set_paused(&self, paused: bool) {
        self.subscription.set_paused(paused);
    }

    pub fn health(&self) -> CaptureHealth {
        self.subscription.health()
    }
}

#[cfg(test)]
mod tests {
    use std::f64::consts::TAU;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::audio::PcmFeed;
    use crate::rtc::testing::{Page, Sender, options};

    const FILE_RATE: u32 = 44_100;
    const AMPLITUDE: f64 = 0.001;
    const HZ: f64 = 1000.0;

    /// A WAV file with a tone on the left, as a decoder would return it.
    fn tone_from_a_file() -> Vec<f32> {
        let path = std::env::temp_dir().join(format!("farscreen-tone-{}.wav", std::process::id()));
        let frames = FILE_RATE * 2;
        let mut file = Vec::from(*b"RIFF");
        file.extend((36 + frames * 4).to_le_bytes());
        file.extend(b"WAVEfmt \x10\0\0\0\x01\0\x02\0");
        file.extend(FILE_RATE.to_le_bytes());
        file.extend((FILE_RATE * 4).to_le_bytes());
        file.extend(b"\x04\0\x10\0data");
        file.extend((frames * 4).to_le_bytes());
        for n in 0..frames {
            let value = (TAU * HZ * f64::from(n) / f64::from(FILE_RATE)).sin() * AMPLITUDE;
            file.extend(((value * 32768.0).round() as i16).to_le_bytes());
            file.extend([0, 0]);
        }
        std::fs::write(&path, file).unwrap();
        let file = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        let samples = file[44..].as_chunks::<2>().0.iter();
        samples
            .map(|b| f32::from(i16::from_le_bytes(*b)) / 32768.0)
            .collect()
    }

    fn amplitude(samples: &[f32]) -> f64 {
        let (mut s, mut c) = (0.0, 0.0);
        for (n, x) in samples.iter().enumerate() {
            let (sin, cos) = (TAU * HZ * n as f64 / f64::from(OPUS_SAMPLE_RATE)).sin_cos();
            s += f64::from(*x) * sin;
            c += f64::from(*x) * cos;
        }
        s.hypot(c) * 2.0 / samples.len() as f64
    }

    #[test]
    fn a_file_takes_the_place_of_the_computer_sound() {
        let tone = tone_from_a_file();
        let mut only_sound = options();
        only_sound.media.video = false;
        let (mut sender, mut page) = (Sender::new(only_sound), Page::new());
        assert!(sender.connects(&mut page), "{:?}", sender.states);

        let feed = PcmFeed::new(FILE_RATE).unwrap();
        let track = SoundTrack::start(&feed, sender.peer.media(), 128, false).unwrap();
        let start = Instant::now() + Duration::from_millis(100);
        for (n, chunk) in tone.chunks(2048).enumerate() {
            let at = Duration::from_secs_f64(n as f64 * 1024.0 / f64::from(FILE_RATE));
            assert!(feed.push(chunk, start + at));
        }
        assert!(sender.until(&mut page, |_, page| page.audio.len() >= 90));
        let health = track.health();
        drop(track);

        let times: Vec<u64> = page.audio.iter().map(|(time, _)| *time / 960).collect();
        assert!(
            times.windows(2).all(|w| w[1] == w[0] + 1),
            "{times:?}, {health:?}"
        );
        assert_eq!(
            (health.dropped_blocks, health.gaps, health.skips),
            (0, 0, 0)
        );
        let channels = ::opus::Channels::Stereo;
        let mut decoder = ::opus::Decoder::new(OPUS_SAMPLE_RATE, channels).unwrap();
        let mut sides = [Vec::new(), Vec::new()];
        for (_, packet) in &page.audio {
            let mut out = [0f32; OPUS_BLOCK_FRAMES * 2];
            decoder.decode_float(packet, &mut out, false).unwrap();
            for frame in out.as_chunks::<2>().0 {
                sides[0].push(frame[0]);
                sides[1].push(frame[1]);
            }
        }
        // From 0.5 to 1.5 s, where the tone is steady.
        let [left, right] = sides.map(|side| amplitude(&side[24_000..72_000]));
        println!("left {left:.6}, right {right:.6}, {health:?}");
        assert!((left - AMPLITUDE).abs() < AMPLITUDE * 0.1, "{left}");
        assert!(right < AMPLITUDE * 0.05, "{right}");
    }
}
