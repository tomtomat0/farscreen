//! Translations between the contract and the crates below: signals, errors and parameters. The
//! two forms of `RtcSignal` meet here and nowhere else.

use std::time::Duration;

use farscreen_codec::CodecError;
use farscreen_core::{PipelineOutput, RtcLink, VideoParams};
use farscreen_model::{ErrorCode, FarscreenError, RtcSignal};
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

pub(crate) fn source_gone() -> FarscreenError {
    FarscreenError::new(
        ErrorCode::SourceGone,
        "The window or screen is no longer available.",
    )
}

pub(crate) fn video_error(error: VideoError) -> FarscreenError {
    let (code, text) = match &error {
        VideoError::SourceGone => return source_gone().with_source(error),
        VideoError::CaptureUnsupported => (
            ErrorCode::Unsupported,
            "Windows cannot capture this window or screen.",
        ),
        VideoError::NoEncoder(_) => (ErrorCode::Unsupported, "This computer cannot encode video."),
        _ => (ErrorCode::Internal, "The capture failed."),
    };
    FarscreenError::new(code, text).with_source(error)
}

/// Why a captured screen or window stopped. `refused` is video's typed failure: Windows refused a
/// capture of a source that may still be there. `listed` tells whether the source still resolves,
/// for a refusal that video can only report as a source that is gone (opening the capture item).
pub(crate) fn source_closed(refused: Option<&VideoError>, listed: bool) -> FarscreenError {
    let text = "Windows could not capture this window or screen.";
    match refused {
        Some(error @ VideoError::CaptureUnsupported) => video_error(error.clone()),
        Some(error) => FarscreenError::new(ErrorCode::Internal, text).with_source(error.clone()),
        None if listed => internal(text),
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

    /// A refused capture names Windows, a source that is gone says so, and video's typed failure
    /// wins over the guess from the list of sources.
    #[test]
    fn a_refused_capture_is_told_apart_from_a_disconnected_display() {
        // E_ACCESSDENIED, what Windows Graphics Capture answered in a session that may not capture.
        let access_denied = windows::core::HRESULT(0x8007_0005_u32 as i32);
        let denied = VideoError::Windows {
            what: "start the capture",
            source: windows::core::Error::from_hresult(access_denied),
        };
        let refused = source_closed(Some(&denied), false);
        assert_eq!(refused.code, ErrorCode::Internal);
        assert_eq!(
            refused.message,
            "Windows could not capture this window or screen."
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
}
