//! The seam where screen mirroring plugs in (package 12, `crate::mirror`).
//!
//! `connection.rs` decides between mirroring and HLS as `connection.ts` did: the driver offers
//! [`LiveFormat::AirplayMirror`](farscreen_core::LiveFormat) first when the receiver advertises
//! feature bit 7 and no attempt failed there in the last 30 minutes, then the HLS formats.
//! `AirplayConnection::open_mirror` keeps the control connection authenticated, retries once with
//! NTP timing after [`MirrorError::PtpUnavailable`], counts any other failure (and a session lost
//! within 10 s) against the receiver, and wraps the sink so that closing it also ends the control
//! connection. What is left for package 12 is [`open`] and [`AVAILABLE`].
//!
//! When porting `mirror/session.ts` (main c24dde9): an Apple TV 3 reports `refreshRate` as the time
//! of one frame (1/60 s), not in Hz. Port `displayRate` and `MIN_MIRROR_FPS` (10) with the same
//! test vectors and never clamp to 1 frame per second: reading it as Hz froze projectors on the
//! first picture.

use crate::ap2::SenderInfo;
use crate::wire::Wire;
use farscreen_core::{MirrorFormat, MirrorLink};
use farscreen_crypto::Random;
use farscreen_model::{ErrorCode, FarscreenError};
use std::rc::Rc;
use std::time::Duration;

/// Whether [`open`] can mirror. While it is false the driver does not offer mirroring unless
/// `AirplayOptions::mirroring` says so.
pub const AVAILABLE: bool = false;

/// Everything a mirroring session needs from the connection.
pub struct MirrorStart {
    /// Authenticated and, for AirPlay 2, encrypted. Nothing else uses it while mirroring runs.
    pub control: Rc<Wire>,
    /// The pairing secret of the control connection; `None` for AirPlay 1 receivers.
    pub secret: Option<Vec<u8>>,
    pub host: String,
    pub port: u16,
    pub name: String,
    pub features: u64,
    /// `srcvers` of the advertisement.
    pub source_version: Option<String>,
    pub sender: SenderInfo,
    pub want: MirrorFormat,
    /// Sound is wanted along with the picture.
    pub audio: bool,
    /// Use NTP timing: the first attempt with PTP failed.
    pub ntp_timing: bool,
    pub request_timeout: Duration,
    pub random: Random,
    /// The session ended by itself. `true`: the receiver ended it.
    pub on_lost: Rc<dyn Fn(bool, String)>,
}

/// Why mirroring did not start.
pub enum MirrorError {
    /// The receiver cannot do PTP timing: try again with NTP.
    PtpUnavailable(FarscreenError),
    /// Anything else.
    Failed(FarscreenError),
}

/// Starts mirroring. The sink of the link ends the session with a TEARDOWN.
pub async fn open(start: MirrorStart) -> Result<MirrorLink, MirrorError> {
    let text = format!("{} cannot receive a mirrored screen yet.", start.name);
    Err(MirrorError::Failed(FarscreenError::new(
        ErrorCode::Unsupported,
        text,
    )))
}
