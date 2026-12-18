use ::opus::{Application, Bitrate, Channels, Encoder, Signal};

use crate::AudioError;

pub const OPUS_SAMPLE_RATE: u32 = 48_000;
/// 20 ms, the packet length every receiver expects.
pub const OPUS_BLOCK_FRAMES: usize = 960;
/// The largest packet of 20 ms that Opus can produce.
const MAX_PACKET: usize = 1275;

/// Stereo music encoder for WebRTC.
pub struct OpusEncoder {
    encoder: Encoder,
    buffer: [u8; MAX_PACKET],
}

impl OpusEncoder {
    pub fn new(kbps: u32) -> Result<Self, AudioError> {
        let mut encoder = Encoder::new(OPUS_SAMPLE_RATE, Channels::Stereo, Application::Audio)?;
        encoder.set_signal(Signal::Music)?;
        // Otherwise quiet or nearly mono passages may be sent as mono.
        encoder.set_force_channels(Some(Channels::Stereo))?;
        encoder.set_inband_fec(true)?;
        encoder.set_dtx(false)?;
        let mut this = Self {
            encoder,
            buffer: [0; MAX_PACKET],
        };
        this.set_bitrate(kbps)?;
        Ok(this)
    }

    /// Between 64 and 256 kbit/s; other values are moved to the nearest one.
    pub fn set_bitrate(&mut self, kbps: u32) -> Result<(), AudioError> {
        Ok(self
            .encoder
            .set_bitrate(Bitrate::Bits(kbps.clamp(64, 256) as i32 * 1000))?)
    }

    /// Encodes `OPUS_BLOCK_FRAMES` interleaved stereo frames.
    pub fn encode(&mut self, samples: &[f32]) -> Result<Vec<u8>, AudioError> {
        if samples.len() != OPUS_BLOCK_FRAMES * 2 {
            return Err(AudioError::Parameters(
                "Opus needs blocks of 960 stereo frames",
            ));
        }
        let length = self.encoder.encode_float(samples, &mut self.buffer)?;
        Ok(self.buffer[..length].to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packets_are_stereo_and_keep_the_sides_apart() {
        for kbps in [64, 128, 256] {
            let mut encoder = OpusEncoder::new(kbps).unwrap();
            let mut decoder = ::opus::Decoder::new(OPUS_SAMPLE_RATE, Channels::Stereo).unwrap();
            let (mut bytes, mut left, mut right) = (0, 0.0, 0.0);
            for n in 0..50 {
                let block: Vec<f32> = (0..OPUS_BLOCK_FRAMES)
                    .flat_map(|i| [((n * OPUS_BLOCK_FRAMES + i) as f32 * 0.05).sin() * 0.3, 0.0])
                    .collect();
                let packet = encoder.encode(&block).unwrap();
                assert_ne!(packet[0] & 4, 0, "the stereo bit is missing");
                bytes += packet.len();
                let mut out = [0f32; OPUS_BLOCK_FRAMES * 2];
                assert_eq!(
                    decoder.decode_float(&packet, &mut out, false).unwrap(),
                    OPUS_BLOCK_FRAMES
                );
                for frame in out.as_chunks::<2>().0 {
                    left += frame[0] * frame[0];
                    right += frame[1] * frame[1];
                }
            }
            assert!(left > 1000.0 && right < left / 1000.0, "{left} {right}");
            assert!(
                bytes * 8 / 1000 <= kbps as usize * 12 / 10,
                "{bytes} bytes in a second at {kbps} kbit/s"
            );
        }
    }

    #[test]
    fn silence_still_makes_packets() {
        let mut encoder = OpusEncoder::new(128).unwrap();
        for _ in 0..100 {
            assert!(
                !encoder
                    .encode(&[0.0; OPUS_BLOCK_FRAMES * 2])
                    .unwrap()
                    .is_empty()
            );
        }
        assert!(encoder.encode(&[0.0; 100]).is_err());
    }
}
