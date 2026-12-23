//! H.264 encoding: what every encoder is told, and the encoders of the system.

use std::time::Duration;

use crate::clock::Timestamp;
use crate::geometry::Size;
use crate::h264::ParsedUnit;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
pub(crate) use self::linux::{Encoder, try_out};
#[cfg(windows)]
pub(crate) use self::windows::Encoder;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    /// What every WebRTC browser must decode.
    ConstrainedBaseline,
    Main,
    /// Best picture for the bitrate; every TV and streaming stick decodes it.
    High,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateControl {
    /// Evened out within half a second, for links that must not see bursts (WebRTC). The bitrate
    /// may rise to twice its first value before that costs a key frame.
    Steady,
    /// Peaks of half above the bitrate, evened out within a second.
    PeakLimited,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct EncoderSettings {
    pub size: Size,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub profile: Profile,
    pub rate_control: RateControl,
}

impl EncoderSettings {
    /// Only the bitrate differs, if anything, and that can change while the encoder runs.
    pub fn same_format(&self, other: &Self) -> bool {
        let bitrate_kbps = self.bitrate_kbps;
        *self
            == Self {
                bitrate_kbps,
                ..*other
            }
    }
}

/// Travels with a picture through the encoder.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Tag {
    pub time: Timestamp,
    pub picture_time: Timestamp,
    pub repeated: bool,
}

/// Called on the encoder's thread (on Windows only for hardware) or inside `encode`.
pub(crate) type OnUnit = Box<dyn FnMut(ParsedUnit, Tag) + Send>;

/// Pictures inside the encoder before new ones wait. More would only add delay.
const MAX_IN_FLIGHT: usize = 3;
/// Key frames are placed by the caller, by time. Encoders want some number; this is 18 minutes at
/// 30 fps.
const ENDLESS_GOP: u32 = 0x7fff;
/// How long the encoder may take to finish the pictures it has before its format changes.
const DRAIN: Duration = Duration::from_millis(500);
/// How long to wait for the thread of a closed encoder.
const JOIN: Duration = Duration::from_secs(2);
