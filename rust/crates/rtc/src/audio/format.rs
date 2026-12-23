//! Sample formats of sound devices, and how to make stereo of them.

#[cfg_attr(
    all(target_os = "linux", not(test)),
    expect(dead_code, reason = "the sound server converts to floating point")
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Sample {
    F32,
    I16,
    I24,
    I32,
}

impl Sample {
    pub fn bytes(self) -> usize {
        match self {
            Self::I16 => 2,
            Self::I24 => 3,
            Self::F32 | Self::I32 => 4,
        }
    }

    fn read(self, b: &[u8]) -> f32 {
        match (self, b) {
            (Self::F32, &[a, b, c, d]) => f32::from_le_bytes([a, b, c, d]),
            (Self::I16, &[a, b]) => f32::from(i16::from_le_bytes([a, b])) / 32_768.0,
            (Self::I24, &[a, b, c]) => i32::from_le_bytes([0, a, b, c]) as f32 / 2_147_483_648.0,
            (Self::I32, &[a, b, c, d]) => i32::from_le_bytes([a, b, c, d]) as f32 / 2_147_483_648.0,
            _ => 0.0,
        }
    }
}

/// The format in which the captured sound comes.
#[derive(Debug, Clone, PartialEq)]
pub struct MixFormat {
    pub sample_rate: u32,
    pub channels: u16,
    sample: Sample,
    /// Share of each channel in the left and right output.
    gains: Vec<[f32; 2]>,
}

impl MixFormat {
    pub(super) fn new(sample_rate: u32, channels: u16, sample: Sample, mask: u32) -> Self {
        Self {
            sample_rate,
            channels,
            sample,
            gains: downmix(channels, mask),
        }
    }

    pub(super) fn frame_bytes(&self) -> usize {
        usize::from(self.channels) * self.sample.bytes()
    }

    pub(super) fn to_stereo(&self, data: &[u8], out: &mut Vec<f32>) {
        for frame in data.chunks_exact(self.frame_bytes()) {
            let mut sum = [0.0; 2];
            for (sample, gain) in frame.chunks_exact(self.sample.bytes()).zip(&self.gains) {
                let value = self.sample.read(sample);
                // A single NaN from a driver would stay in every filter after this.
                let value = if value.is_finite() { value } else { 0.0 };
                sum[0] += value * gain[0];
                sum[1] += value * gain[1];
            }
            out.extend(sum.map(|s| s.clamp(-1.0, 1.0)));
        }
    }
}

/// Channels come in the order of the bits in `mask`. Without one, the usual order is assumed.
fn downmix(channels: u16, mask: u32) -> Vec<[f32; 2]> {
    const HALF: f32 = std::f32::consts::FRAC_1_SQRT_2;
    const LEFT: u32 = 0x1 | 0x10 | 0x40 | 0x200 | 0x1000 | 0x8000;
    const RIGHT: u32 = 0x2 | 0x20 | 0x80 | 0x400 | 0x4000 | 0x2_0000;
    const FRONT: u32 = 0x1 | 0x2;
    const LOW_FREQUENCY: u32 = 0x8;
    if channels == 1 {
        return vec![[1.0, 1.0]];
    }
    let usual = match channels {
        4 => 0x33,
        6 => 0x3f,
        8 => 0x63f,
        _ => FRONT,
    };
    let mask = if mask.count_ones() == u32::from(channels) {
        mask
    } else {
        usual
    };
    let mut positions = (0..32).map(|i| 1u32 << i).filter(|bit| mask & bit != 0);
    let gain = |bit: u32| {
        let level = if bit & FRONT != 0 { 1.0 } else { HALF };
        match bit {
            LOW_FREQUENCY => [0.0, 0.0],
            b if b & LEFT != 0 => [level, 0.0],
            b if b & RIGHT != 0 => [0.0, level],
            _ => [HALF, HALF], // centre
        }
    };
    (0..channels)
        .map(|_| positions.next().map_or([0.0, 0.0], gain))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_every_sample_type() {
        assert_eq!(Sample::I16.read(&(-16384i16).to_le_bytes()), -0.5);
        assert_eq!(Sample::I24.read(&[0, 0, 0x40]), 0.5);
        assert_eq!(Sample::I32.read(&(1i32 << 30).to_le_bytes()), 0.5);
        assert_eq!(Sample::F32.read(&0.25f32.to_le_bytes()), 0.25);
    }

    fn stereo(channels: u16, mask: u32, frame: &[f32]) -> [f32; 2] {
        let data: Vec<u8> = frame.iter().flat_map(|s| s.to_le_bytes()).collect();
        let mut out = Vec::new();
        MixFormat::new(48000, channels, Sample::F32, mask).to_stereo(&data, &mut out);
        [out[0], out[1]]
    }

    #[test]
    fn mixes_down_by_position() {
        assert_eq!(stereo(1, 0, &[0.5]), [0.5, 0.5]);
        assert_eq!(stereo(2, 3, &[0.1, 0.2]), [0.1, 0.2]);
        // 5.1: left, right, centre, low frequency, side left, side right.
        let [l, r] = stereo(6, 0x60f, &[0.1, 0.2, 0.1, 0.9, 0.1, 0.0]);
        assert!(
            (l - 0.2414).abs() < 1e-3 && (r - 0.2707).abs() < 1e-3,
            "{l} {r}"
        );
        assert_eq!(stereo(2, 3, &[f32::NAN, 7.0]), [0.0, 1.0]);
    }
}
