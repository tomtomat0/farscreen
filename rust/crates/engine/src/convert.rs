//! Translations between the contract and the crates below: signals, errors and parameters. The
//! two forms of `RtcSignal` meet here and nowhere else.

use std::time::Duration;

use farscreen_codec::CodecError;
use farscreen_core::{PipelineOutput, RtcLink, VideoParams};
use farscreen_model::{ErrorCode, FarscreenError, PortalSource, RtcSignal};
use farscreen_rtc::AudioError;
use farscreen_rtc::RtcError;
use farscreen_rtc::rtc::{RtcSignal as PeerSignal, RtcState};
use farscreen_video::{EncoderChoice, Pacing, Profile, RateControl, VideoError};

/// From the receiver page to rtc.
pub(crate) fn to_peer(signal: RtcSignal) -> PeerSignal {
    match signal {
        RtcSignal::Offer { sdp } => PeerSignal::Offer { sdp },
        RtcSignal::Answer { sdp } => PeerSignal::Answer { sdp },
        RtcSignal::Candidate {
            candidate,
            sdp_mid,
            sdp_m_line_index,
        } => PeerSignal::Candidate {
            candidate,
            sdp_mid,
            sdp_mline_index: sdp_m_line_index,
        },
        RtcSignal::EndOfCandidates => PeerSignal::EndOfCandidates,
    }
}

/// From rtc to the receiver page.
pub(crate) fn from_peer(signal: PeerSignal) -> RtcSignal {
    match signal {
        PeerSignal::Offer { sdp } => RtcSignal::Offer { sdp },
        PeerSignal::Answer { sdp } => RtcSignal::Answer { sdp },
        PeerSignal::Candidate {
            candidate,
            sdp_mid,
            sdp_mline_index,
        } => RtcSignal::Candidate {
            candidate,
            sdp_mid,
            sdp_m_line_index: sdp_mline_index,
        },
        PeerSignal::EndOfCandidates => RtcSignal::EndOfCandidates,
    }
}

pub(crate) fn link(state: RtcState) -> RtcLink {
    match state {
        RtcState::New | RtcState::Connecting => RtcLink::Connecting,
        RtcState::Connected => RtcLink::Connected,
        RtcState::Disconnected => RtcLink::Disconnected,
        RtcState::Failed => RtcLink::Failed,
        RtcState::Closed => RtcLink::Closed,
    }
}

#[cfg(windows)]
const UNSUPPORTED: &str = "Windows cannot capture this window or screen.";
#[cfg(target_os = "linux")]
const UNSUPPORTED: &str = "This desktop does not let programs capture this window or screen.";
#[cfg(windows)]
const FAILED: &str = "Windows could not capture this window or screen.";
#[cfg(target_os = "linux")]
const FAILED: &str = "This window or screen could not be captured.";
#[cfg(windows)]
const NO_ENCODER: &str = "This computer cannot encode video.";
#[cfg(target_os = "linux")]
const NO_ENCODER: &str = "This computer cannot encode video. Install an H.264 encoder for GStreamer: \
                          gstreamer1-plugin-openh264 on Fedora, gstreamer1.0-plugins-ugly on Debian \
                          and Ubuntu.";
/// The encoders are there, but did not answer in time.
#[cfg(target_os = "linux")]
const BUSY: &str = "This computer is too busy to encode video right now. Try again in a moment.";
#[cfg(target_os = "linux")]
const DECLINED: &str = "Sharing the screen was declined in your desktop's dialog. Choose a device \
                        to be asked again.";

#[cfg(target_os = "linux")]
const NEEDS_DIALOG: &str = "Your desktop would have to ask you again what to share. Choose a device \
                            to be asked.";

/// Nothing else helps where only the desktop itself can start that part.
#[cfg(target_os = "linux")]
const ASLEEP: &str = "The part of your desktop that shares the screen (xdg-desktop-portal) does not work \
                      right now. Log out and in again.";

/// The portal stands still for up to a minute at times, and nothing is missing then.
#[cfg(target_os = "linux")]
const NO_ANSWER: &str = "Your desktop does not answer right now. Try again in a minute.";

#[cfg(target_os = "linux")]
const INTERRUPTED: &str = "The connection to the picture of your desktop was interrupted.";

#[cfg(target_os = "linux")]
fn missing(what: &str) -> FarscreenError {
    let text = format!("The screen cannot be sent before {what} is installed.");
    FarscreenError::new(ErrorCode::Unsupported, text)
}

/// Nobody answered the desktop's dialog.
pub(crate) fn unanswered() -> FarscreenError {
    let text = "Nobody chose in your desktop's dialog what to share. Choose a device to be asked \
                again.";
    FarscreenError::new(ErrorCode::SourceGone, text)
}

/// The source `id` stands for nothing now.
pub(crate) fn not_there(id: &str) -> FarscreenError {
    match PortalSource::of(id) {
        Some(PortalSource::Virtual) => {
            let text = "This desktop cannot make an extra screen.";
            FarscreenError::new(ErrorCode::Unsupported, text)
        }
        Some(_) => {
            let text = "This desktop offers no dialog to share the screen. xdg-desktop-portal has \
                        to be installed, with its part for this desktop.";
            FarscreenError::new(ErrorCode::Unsupported, text)
        }
        None => source_gone(),
    }
}

/// Why something stopped that was shared through the desktop's dialog. `Internal`, which sessions try
/// again, only where neither the user nor the desktop had a say in it: anything else would share
/// again what the user has just stopped, or end with a text that hides the reason.
#[cfg(target_os = "linux")]
pub(crate) fn share_ended(failure: Option<&VideoError>) -> FarscreenError {
    let text = match failure {
        Some(
            error @ (VideoError::Refused
            | VideoError::NeedsDialog
            | VideoError::Missing(_)
            | VideoError::Asleep
            | VideoError::NoAnswer(_)
            | VideoError::CaptureUnsupported),
        ) => return video_error(error.clone()),
        Some(error @ VideoError::Interrupted(_)) => {
            return internal(INTERRUPTED).with_source(error.clone());
        }
        Some(error) if !matches!(error, VideoError::SourceGone) => {
            let text = "Your desktop did not share the screen. Try again.";
            return FarscreenError::new(ErrorCode::Unsupported, text).with_source(error.clone());
        }
        _ => "Your desktop stopped sharing, or the window that you shared was closed.",
    };
    FarscreenError::new(ErrorCode::SourceGone, text)
}

pub(crate) fn source_gone() -> FarscreenError {
    FarscreenError::new(
        ErrorCode::SourceGone,
        "The window or screen is no longer available.",
    )
}

pub(crate) fn video_error(error: VideoError) -> FarscreenError {
    let (code, text) = match &error {
        VideoError::SourceGone => return source_gone().with_source(error),
        VideoError::CaptureUnsupported => (ErrorCode::Unsupported, UNSUPPORTED),
        VideoError::NoEncoder(_) => (ErrorCode::Unsupported, NO_ENCODER),
        // `Internal`, because it may work soon.
        #[cfg(target_os = "linux")]
        VideoError::Busy(_) => (ErrorCode::Internal, BUSY),
        #[cfg(target_os = "linux")]
        VideoError::Refused => (ErrorCode::SourceGone, DECLINED),
        #[cfg(target_os = "linux")]
        VideoError::NeedsDialog => (ErrorCode::SourceGone, NEEDS_DIALOG),
        #[cfg(target_os = "linux")]
        VideoError::Asleep => (ErrorCode::Unsupported, ASLEEP),
        #[cfg(target_os = "linux")]
        VideoError::NoAnswer(_) => (ErrorCode::Unsupported, NO_ANSWER),
        #[cfg(target_os = "linux")]
        VideoError::Missing(what) => return missing(what).with_source(error),
        _ => (ErrorCode::Internal, "The capture failed."),
    };
    FarscreenError::new(code, text).with_source(error)
}

/// Why a captured screen or window stopped. `refused` is video's typed failure: the system refused a
/// capture of a source that may still be there. `listed` tells whether the source still resolves,
/// for a refusal that video can only report as a source that is gone (opening the capture item).
pub(crate) fn source_closed(refused: Option<&VideoError>, listed: bool) -> FarscreenError {
    match refused {
        Some(error @ VideoError::CaptureUnsupported) => video_error(error.clone()),
        Some(error) => FarscreenError::new(ErrorCode::Internal, FAILED).with_source(error.clone()),
        None if listed => internal(FAILED),
        None => source_gone(),
    }
}

pub(crate) fn rtc_error(error: RtcError) -> FarscreenError {
    FarscreenError::new(
        ErrorCode::Internal,
        "The direct connection could not be set up.",
    )
    .with_source(error)
}

pub(crate) fn audio_error(error: AudioError) -> FarscreenError {
    FarscreenError::new(
        ErrorCode::Internal,
        "The sound of this computer is not available.",
    )
    .with_source(error)
}

pub(crate) fn codec_error(error: CodecError) -> FarscreenError {
    error.into()
}

pub(crate) fn internal(text: &str) -> FarscreenError {
    FarscreenError::new(ErrorCode::Internal, text)
}

/// How a pipeline's encoder runs, by output. Equal settings let `Packets` outputs share one.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct EncoderSpec {
    requested: VideoParams,
    pub video: farscreen_video::VideoParams,
    pub pacing: Pacing,
    pub profile: Profile,
    pub rate_control: RateControl,
    pub key_frame_interval: Option<Duration>,
}

impl EncoderSpec {
    /// None for outputs without pictures.
    pub(crate) fn of(output: &PipelineOutput, params: &VideoParams) -> Option<Self> {
        let video = farscreen_video::VideoParams {
            max_width: params.max_width,
            max_height: params.max_height,
            fps: params.max_fps.max(1),
            bitrate_kbps: params.bitrate_kbps.max(100),
            underscan_percent: params.underscan_percent,
        };
        let (pacing, profile, rate_control, key_frame_interval) = match output {
            // What every browser decodes, and no bursts on the link. rtc asks for key frames.
            PipelineOutput::Rtc => (
                Pacing::Live,
                Profile::ConstrainedBaseline,
                RateControl::Steady,
                None,
            ),
            PipelineOutput::Packets {
                key_frame_every, ..
            } => (
                Pacing::Constant,
                Profile::High,
                RateControl::PeakLimited,
                Some(*key_frame_every),
            ),
            PipelineOutput::Mirror {
                key_frame_every, ..
            } => (
                Pacing::Constant,
                Profile::High,
                RateControl::PeakLimited,
                Some(*key_frame_every),
            ),
            PipelineOutput::Pcm(_) => return None,
        };
        Some(Self {
            requested: *params,
            video,
            pacing,
            profile,
            rate_control,
            key_frame_interval,
        })
    }

    pub(crate) fn spec(
        &self,
        source: Option<farscreen_video::PipelineSource>,
    ) -> farscreen_video::PipelineSpec {
        farscreen_video::PipelineSpec {
            source,
            video: self.video,
            pacing: self.pacing,
            profile: self.profile,
            rate_control: self.rate_control,
            key_frame_interval: self.key_frame_interval,
            encoder: EncoderChoice::Auto,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packets_with_different_video_params_are_not_shareable() {
        let output = PipelineOutput::Packets {
            to: tokio::sync::mpsc::channel(1).0,
            key_frame_every: Duration::from_secs(1),
        };
        let video = VideoParams {
            max_width: 1920,
            max_height: 1080,
            max_fps: 30,
            bitrate_kbps: 2000,
            motion: false,
            underscan_percent: 0.0,
        };
        assert_ne!(
            EncoderSpec::of(&output, &video),
            EncoderSpec::of(
                &output,
                &VideoParams {
                    motion: true,
                    ..video
                }
            )
        );
    }

    #[test]
    fn signals_keep_their_line_index() {
        let page = RtcSignal::Candidate {
            candidate: "candidate:1".into(),
            sdp_mid: Some("0".into()),
            sdp_m_line_index: Some(1),
        };
        let peer = to_peer(page.clone());
        assert!(matches!(
            peer,
            PeerSignal::Candidate {
                sdp_mline_index: Some(1),
                ..
            }
        ));
        assert_eq!(from_peer(peer), page);
        for signal in [
            RtcSignal::Offer { sdp: "v=0".into() },
            RtcSignal::Answer { sdp: "v=0".into() },
            RtcSignal::EndOfCandidates,
        ] {
            assert_eq!(from_peer(to_peer(signal.clone())), signal);
        }
    }

    /// A refused capture names the system, a source that is gone says so, and video's typed failure
    /// wins over the guess from the list of sources.
    #[test]
    fn a_refused_capture_is_told_apart_from_a_disconnected_display() {
        // E_ACCESSDENIED, what Windows Graphics Capture answered in a session that may not capture.
        #[cfg(windows)]
        let denied = VideoError::Windows {
            what: "start the capture",
            source: windows::core::Error::from_hresult(windows::core::HRESULT(
                0x8007_0005_u32 as i32,
            )),
        };
        #[cfg(target_os = "linux")]
        let denied = VideoError::System {
            what: "connect to the X server",
            detail: "Connection refused".into(),
        };
        let refused = source_closed(Some(&denied), false);
        assert_eq!(refused.code, ErrorCode::Internal);
        #[cfg(windows)]
        assert_eq!(
            refused.message,
            "Windows could not capture this window or screen."
        );
        #[cfg(target_os = "linux")]
        assert_eq!(
            refused.message,
            "This window or screen could not be captured."
        );
        assert!(refused.source.is_some(), "the cause goes to the log");
        let unsupported = source_closed(Some(&VideoError::CaptureUnsupported), true);
        assert_eq!(unsupported.code, ErrorCode::Unsupported);
        assert_eq!(source_closed(None, false).code, ErrorCode::SourceGone);
        let still_listed = source_closed(None, true);
        assert_eq!(still_listed.code, ErrorCode::Internal);
        assert_eq!(still_listed.message, refused.message);
    }

    #[test]
    fn a_gone_source_keeps_its_code() {
        assert_eq!(
            video_error(VideoError::SourceGone).code,
            ErrorCode::SourceGone
        );
        assert_eq!(
            video_error(VideoError::Thread("x".into())).code,
            ErrorCode::Internal
        );
    }

    /// Fedora has x264 only in RPM Fusion, but a package with OpenH264 of its own.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_missing_encoder_names_what_helps_on_each_distribution() {
        let error = video_error(VideoError::NoEncoder("none".into()));
        assert_eq!(error.code, ErrorCode::Unsupported);
        for part in [
            "gstreamer1-plugin-openh264 on Fedora",
            "gstreamer1.0-plugins-ugly on Debian and Ubuntu",
        ] {
            assert!(error.message.contains(part), "{}", error.message);
        }
        assert!(!crate::can_encode(Ok(Vec::new())));
    }

    /// The computer only stood still. Then there is nothing to install.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_busy_computer_is_not_one_without_an_encoder() {
        let busy = VideoError::Busy("x264 (x264enc)".into());
        assert!(crate::can_encode(Err(busy.clone())));
        let error = video_error(busy);
        assert_eq!(error.code, ErrorCode::Internal);
        assert!(error.message.contains("too busy"), "{}", error.message);
        assert!(!error.message.contains("nstall"), "{}", error.message);
    }

    /// Sessions try `Internal` again. After the desktop's dialog nothing may be tried again, but what
    /// only broke may.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_end_of_a_share_says_why_and_is_not_tried_again() {
        let failed = VideoError::System {
            what: "ask the desktop to share the screen",
            detail: "PipeWire does not answer".into(),
        };
        let ends = [
            (Some(VideoError::Refused), ErrorCode::SourceGone, "declined"),
            (
                Some(VideoError::NeedsDialog),
                ErrorCode::SourceGone,
                "ask you again",
            ),
            (None, ErrorCode::SourceGone, "stopped sharing"),
            (
                Some(VideoError::SourceGone),
                ErrorCode::SourceGone,
                "stopped sharing",
            ),
            (
                Some(VideoError::Asleep),
                ErrorCode::Unsupported,
                "Log out and in again",
            ),
            (
                Some(VideoError::NoAnswer("timed out".into())),
                ErrorCode::Unsupported,
                "does not answer right now. Try again in a minute",
            ),
            (
                Some(VideoError::Interrupted("PipeWire has closed it".into())),
                ErrorCode::Internal,
                "interrupted",
            ),
            (Some(failed), ErrorCode::Unsupported, "Try again"),
            (
                Some(VideoError::Missing("GStreamer's plugin for PipeWire")),
                ErrorCode::Unsupported,
                "before GStreamer's plugin for PipeWire is installed",
            ),
            (
                Some(VideoError::CaptureUnsupported),
                ErrorCode::Unsupported,
                "This desktop",
            ),
        ];
        for (failure, code, part) in ends {
            let error = share_ended(failure.as_ref());
            assert_eq!(error.code, code, "{error:?}");
            assert!(error.message.contains(part), "{}", error.message);
            assert!(!error.message.contains("Windows"), "{}", error.message);
        }
        assert_eq!(unanswered().code, ErrorCode::SourceGone);
        assert_eq!(not_there("screen:portal").code, ErrorCode::Unsupported);
        assert_eq!(not_there("screen:0").code, ErrorCode::SourceGone);
    }
}
