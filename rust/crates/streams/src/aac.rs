//! What MP4 and MPEG-TS need to know about raw AAC-LC frames.

/// Sample pairs in one frame.
pub const FRAME: i64 = 1024;

const RATES: [u32; 13] = [
    96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
];

/// AAC-LC with a rate from the table of the standard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AacConfig {
    /// Samples per second.
    pub sample_rate: u32,
    /// Channel configuration of the standard: 2 is stereo.
    pub channels: u8,
}

impl AacConfig {
    /// AAC-LC.
    pub const OBJECT_TYPE: u8 = 2;

    /// Stereo; a rate outside the table becomes 48 kHz.
    pub fn stereo(sample_rate: u32) -> Self {
        let sample_rate = if RATES.contains(&sample_rate) {
            sample_rate
        } else {
            48000
        };
        Self {
            sample_rate,
            channels: 2,
        }
    }

    /// Index of the rate in the table of the standard.
    pub fn rate_index(self) -> u8 {
        RATES
            .iter()
            .position(|&r| r == self.sample_rate)
            .unwrap_or(3) as u8
    }

    /// The two bytes of `AudioSpecificConfig`.
    pub fn specific_config(self) -> [u8; 2] {
        let index = self.rate_index();
        [
            (Self::OBJECT_TYPE << 3) | (index >> 1),
            ((index & 1) << 7) | ((self.channels & 0x0f) << 3),
        ]
    }

    /// The seven bytes in front of a frame of `payload` bytes in a transport stream.
    pub fn adts_header(self, payload: usize) -> [u8; 7] {
        let len = payload + 7;
        let profile = Self::OBJECT_TYPE.saturating_sub(1).min(3);
        let channels = self.channels;
        [
            0xff,
            0xf1,
            (profile << 6) | (self.rate_index() << 2) | ((channels >> 2) & 1),
            ((channels & 3) << 6) | ((len >> 11) & 3) as u8,
            ((len >> 3) & 0xff) as u8,
            (((len & 7) << 5) as u8) | 0x1f,
            0xfc,
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reference_adts_header_and_specific_config() {
        let aac = AacConfig::stereo(48000);
        let hex: String = aac
            .adts_header(100)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(hex, "fff14c800d7ffc");
        assert_eq!(aac.specific_config(), [0x11, 0x90]);
        assert_eq!(AacConfig::stereo(44100).specific_config(), [0x12, 0x10]);
        assert_eq!(AacConfig::stereo(12345).sample_rate, 48000);
    }
}
