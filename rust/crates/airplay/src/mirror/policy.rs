// SPDX-License-Identifier: GPL-3.0-or-later
//! What a receiver's features and display allow: timing, ciphers, SETUP order, picture size and
//! rate. Protocol knowledge from doubletake (LGPL-3.0-or-later), compatibility.go.

use super::clock::Timing;
use crate::plist::{Dict, Value};
use crate::profile::has_bit;
use farscreen_core::MirrorFormat;

const FAIRPLAY_SAP: u32 = 14;
const PTP: u32 = 41;
const AUDIO_STREAM_CONNECTIONS: u32 = 59;
const CORE_UTILS_BITS: [u32; 4] = [38, 43, 46, 48];

/// Never fewer pictures a second: a near-still stream leaves Apple TVs on the first picture.
pub(crate) const MIN_MIRROR_FPS: u32 = 10;
/// Lowest display rate believed; anything below is a misread value, not a display.
const MIN_DISPLAY_FPS: f64 = 10.0;
const MAX_KBPS: u32 = 8000;
/// When the receiver does not tell its display: the configuration known to work on Apple TV.
const FALLBACK_DISPLAY: DisplayInfo = DisplayInfo {
    width: 1280,
    height: 720,
    fps: 30,
};

/// How one receiver is spoken to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Policy {
    pub encrypted: bool,
    pub core_utils: bool,
    pub fair_play: bool,
    pub timing: Timing,
    pub record_before_media_setup: bool,
    pub audio_stream_connections: bool,
}

/// Whether `version` (like `770.8.1`) is at least `min`.
fn version_at_least(version: Option<&str>, min: [u32; 3]) -> bool {
    let text = version.unwrap_or("");
    let mut parts = [0u32; 3];
    let mut rest = text;
    for (i, part) in parts.iter_mut().enumerate() {
        if i > 0 {
            match rest.strip_prefix('.') {
                Some(after) if after.starts_with(|c: char| c.is_ascii_digit()) => rest = after,
                _ => break,
            }
        }
        let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        if digits == 0 {
            return false;
        }
        *part = rest[..digits].parse().unwrap_or(u32::MAX);
        rest = &rest[digits..];
    }
    parts >= min
}

/// The policy for a receiver with these features. `encrypted`: the control connection is paired.
pub(crate) fn mirror_policy(
    features: u64,
    source_version: Option<&str>,
    encrypted: bool,
) -> Policy {
    let core_utils = encrypted && CORE_UTILS_BITS.iter().any(|b| has_bit(features, *b));
    let ptp = encrypted && has_bit(features, PTP) && version_at_least(source_version, [354, 54, 6]);
    Policy {
        encrypted,
        core_utils,
        fair_play: has_bit(features, FAIRPLAY_SAP),
        timing: if ptp { Timing::Ptp } else { Timing::Ntp },
        record_before_media_setup: !encrypted || core_utils,
        audio_stream_connections: has_bit(features, AUDIO_STREAM_CONNECTIONS),
    }
}

/// Pixel size and highest picture rate of a receiver's display.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DisplayInfo {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
}

/// The picture size, rate and bitrate within what the receiver's display takes.
pub(crate) fn mirror_format(want: MirrorFormat, display: Option<DisplayInfo>) -> MirrorFormat {
    let limit = display.unwrap_or(FALLBACK_DISPLAY);
    let scale = 1f64
        .min(f64::from(limit.width) / f64::from(want.width.max(1)))
        .min(f64::from(limit.height) / f64::from(want.height.max(1)));
    let even = |n: f64| ((n / 2.0).floor() * 2.0).max(2.0) as u32;
    let limit_fps = if limit.fps == 0 { 30 } else { limit.fps };
    MirrorFormat {
        width: even(f64::from(want.width) * scale),
        height: even(f64::from(want.height) * scale),
        fps: want.fps.min(limit_fps).clamp(MIN_MIRROR_FPS, 60),
        max_video_kbps: want.max_video_kbps.clamp(500, MAX_KBPS),
    }
}

/// The first display of an `/info` dictionary, or `None` without a usable size.
pub(crate) fn display_of(info: Option<&Dict>) -> Option<DisplayInfo> {
    let display = match info?.get("displays") {
        Some(Value::Array(displays)) => displays.first()?.as_dict()?,
        _ => return None,
    };
    let pick = |keys: &[&str]| {
        keys.iter()
            .filter_map(|k| display.num(k))
            .find(|v| *v > 0.0)
            .unwrap_or(0.0)
    };
    let width = pick(&["widthPixels", "width"]);
    let height = pick(&["heightPixels", "height"]);
    if width <= 0.0 || height <= 0.0 {
        return None;
    }
    Some(DisplayInfo {
        width: width as u32,
        height: height as u32,
        fps: display_rate(pick(&["maxFPS"]), pick(&["refreshRate"])),
    })
}

/// Frames per second of a receiver display. `maxFPS` is a rate. `refreshRate` is the time of one
/// frame in seconds on Apple TVs (0.0166 for 60 Hz), but is read as Hz too when it clearly is a
/// rate. Unknown or implausible values give 30: sending 1 frame per second freezes the picture.
pub(crate) fn display_rate(max_fps: f64, refresh_rate: f64) -> u32 {
    let refresh = if refresh_rate > 0.0 && refresh_rate < 1.0 {
        1.0 / refresh_rate
    } else {
        refresh_rate
    };
    [max_fps, refresh]
        .into_iter()
        .find(|r| *r >= MIN_DISPLAY_FPS)
        .map_or(30, |r| r.round() as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    const WANT: MirrorFormat = MirrorFormat {
        width: 1920,
        height: 1080,
        fps: 30,
        max_video_kbps: 6000,
    };

    fn info(display: Dict) -> Dict {
        Dict::new().with("displays", vec![Value::Dict(display)])
    }

    fn format(width: u32, height: u32, fps: u32, kbps: u32) -> MirrorFormat {
        MirrorFormat {
            width,
            height,
            fps,
            max_video_kbps: kbps,
        }
    }

    // Ported from "policy and format negotiation" of test/airplay/mirror.test.ts.
    #[test]
    fn policy_and_format_negotiation() {
        let atv = (1u64 << 7) | (1 << 14) | (1 << 38) | (1 << 41) | (1 << 48);
        assert_eq!(
            mirror_policy(atv, Some("770.8.1"), true),
            Policy {
                encrypted: true,
                core_utils: true,
                fair_play: true,
                timing: Timing::Ptp,
                record_before_media_setup: true,
                audio_stream_connections: false,
            }
        );
        assert_eq!(mirror_policy(atv, Some("353.1"), true).timing, Timing::Ntp);
        assert!(!mirror_policy(atv, Some("770.8.1"), false).core_utils);
        assert!(mirror_policy((1 << 7) | (1 << 14), None, false).record_before_media_setup);

        let display = display_of(Some(&info(
            Dict::new()
                .with("widthPixels", 1280)
                .with("heightPixels", 720)
                .with("maxFPS", 30),
        )));
        let p720 = DisplayInfo {
            width: 1280,
            height: 720,
            fps: 30,
        };
        assert_eq!(display, Some(p720));
        assert_eq!(mirror_format(WANT, display), format(1280, 720, 30, 6000));
        let big = DisplayInfo {
            width: 1920,
            height: 1080,
            fps: 60,
        };
        assert_eq!(
            mirror_format(format(1280, 1024, 30, 6000), Some(big)),
            format(1280, 1024, 30, 6000)
        );
        // Apple TV 3 (AppleTV3,2, 220.68) gives only refreshRate, the time of one frame: 60 Hz,
        // not 1 frame per second.
        let atv3 = display_of(Some(&info(
            Dict::new()
                .with("widthPixels", 1280)
                .with("heightPixels", 720)
                .with("refreshRate", Value::Real(0.016666666666666666)),
        )));
        assert_eq!(
            atv3,
            Some(DisplayInfo {
                width: 1280,
                height: 720,
                fps: 60
            })
        );
        assert_eq!(mirror_format(WANT, atv3).fps, 30);
        assert_eq!(display_rate(0.0, 1.0 / 50.0), 50);
        assert_eq!(display_rate(0.0, 60.0), 60, "a refreshRate in Hz");
        assert_eq!(display_rate(60.0, 0.0333), 60, "maxFPS wins");
        assert_eq!(display_rate(0.0, 0.0), 30, "unknown");
        assert_eq!(
            display_rate(1.0, 2.0),
            30,
            "implausible rates are not believed"
        );
        let still = DisplayInfo {
            width: 1280,
            height: 720,
            fps: 1,
        };
        assert_eq!(
            mirror_format(WANT, Some(still)).fps,
            MIN_MIRROR_FPS,
            "never a near-still stream"
        );
        assert_eq!(MIN_MIRROR_FPS, 10);
        // Unknown display: the 720p configuration known to work.
        assert_eq!(mirror_format(WANT, None), format(1280, 720, 30, 6000));
    }

    #[test]
    fn edges_of_format_and_versions() {
        // A display rate of 0 counts as unknown; the tighter side sets the scale; bitrates stay
        // within 500 and 8000.
        let zero = DisplayInfo {
            width: 640,
            height: 360,
            fps: 0,
        };
        assert_eq!(
            mirror_format(format(1921, 1081, 50, 100), Some(zero)),
            format(638, 360, 30, 500)
        );
        assert_eq!(mirror_format(format(0, 0, 0, 9000), None).width, 2);
        assert_eq!(mirror_format(WANT, None).max_video_kbps, 6000);
        assert_eq!(
            mirror_format(format(1280, 720, 30, 20000), None).max_video_kbps,
            8000
        );
        assert!(version_at_least(Some("354.54.6"), [354, 54, 6]));
        assert!(version_at_least(Some("355"), [354, 54, 6]));
        assert!(!version_at_least(Some("354.54"), [354, 54, 6]));
        assert!(!version_at_least(Some("x354"), [354, 54, 6]));
        assert!(!version_at_least(None, [354, 54, 6]));
        assert!(display_of(None).is_none());
        assert!(display_of(Some(&info(Dict::new().with("width", 0)))).is_none());
    }
}
