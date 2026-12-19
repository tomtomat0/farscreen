//! Values to start from; change the fields that matter with `..`.

use crate::{EncodedPicture, H264Config, MediaTime, NO_CAPABILITIES, PcmBlock, ReceiverDraft};
use bytes::Bytes;
use farscreen_model::{
    CaptureSource, CaptureSourceKind, DiscoverySource, MediaItem, MediaKind, PlaybackState,
    PlaybackStatus, Receiver, ReceiverAuth, ReceiverCapabilities, ReceiverFamily, ReceiverHello,
    ReceiverKind, ReceiverPageCaps, ReceiverRole, RemoteHello, RemoteRole, SourceSpec,
};
use std::sync::Arc;

pub const SCREEN: &str = "screen:1a2b";
pub const WINDOW: &str = "window:7";

pub fn screen() -> SourceSpec {
    SourceSpec::Display {
        source_id: SCREEN.into(),
        display_id: None,
    }
}

pub fn window() -> SourceSpec {
    SourceSpec::Window {
        source_id: WINDOW.into(),
    }
}

/// The screen and the window above, as they are listed.
pub fn capture_sources() -> Vec<CaptureSource> {
    let source = |kind, id: &str, name: &str, primary| CaptureSource {
        kind,
        source_id: id.into(),
        name: name.into(),
        display_id: None,
        width: Some(1920),
        height: Some(1080),
        primary,
        r#virtual: None,
        thumb_version: 0,
    };
    vec![
        source(CaptureSourceKind::Display, SCREEN, "Screen", Some(true)),
        source(CaptureSourceKind::Window, WINDOW, "Notes", None),
    ]
}

/// A receiver that needs no password. AirPlay ones take sound only, the others everything.
pub fn receiver_draft(id: &str, family: ReceiverFamily) -> ReceiverDraft {
    let picture = family != ReceiverFamily::Airplay;
    ReceiverDraft {
        id: id.into(),
        family,
        name: id.into(),
        kind: if picture {
            ReceiverKind::Tv
        } else {
            ReceiverKind::Speaker
        },
        model: None,
        manufacturer: None,
        host: "10.0.0.9".into(),
        port: 1,
        capabilities: ReceiverCapabilities {
            live_video: picture,
            live_audio: true,
            media_video: picture,
            media_audio: true,
            images: picture,
            volume: true,
            ..NO_CAPABILITIES
        },
        auth: ReceiverAuth::None,
        note: None,
        meta: Default::default(),
    }
}

/// [`receiver_draft`] as the registry lists it.
pub fn receiver(id: &str, family: ReceiverFamily) -> Receiver {
    listed(receiver_draft(id, family), DiscoverySource::Mdns)
}

pub(super) fn listed(draft: ReceiverDraft, source: DiscoverySource) -> Receiver {
    Receiver {
        id: draft.id,
        family: draft.family,
        name: draft.name,
        kind: draft.kind,
        model: draft.model,
        manufacturer: draft.manufacturer,
        host: draft.host,
        port: draft.port,
        capabilities: draft.capabilities,
        auth: draft.auth,
        note: draft.note,
        paired: false,
        source,
        online: true,
        last_seen: 0,
        pinned: None,
        meta: draft.meta,
    }
}

/// A film of 100 s.
pub fn media_item(id: &str) -> MediaItem {
    MediaItem {
        id: id.into(),
        path: format!("C:/{id}.mp4"),
        name: format!("{id}.mp4"),
        title: id.into(),
        kind: MediaKind::Video,
        size_bytes: 1,
        mime: "video/mp4".into(),
        duration_sec: Some(100.0),
        width: None,
        height: None,
        video_codec: None,
        audio_codec: None,
        audio_channels: None,
        audio_tracks: None,
        subtitles: Vec::new(),
        error: None,
    }
}

pub fn playback(state: PlaybackState, position_sec: f64) -> PlaybackStatus {
    PlaybackStatus {
        state,
        position_sec,
        ..PlaybackStatus::IDLE
    }
}

pub fn receiver_hello(device_id: &str) -> ReceiverHello {
    ReceiverHello {
        role: ReceiverRole::Receiver,
        v: 1,
        device_id: device_id.into(),
        name: "Kitchen".into(),
        user_agent: "Mozilla/5.0 (X11; Linux x86_64)".into(),
        caps: ReceiverPageCaps {
            webrtc: true,
            mse: true,
            rtc_video_codecs: vec!["video/h264".into()],
            playable: vec!["video/mp4".into(), "audio/mpeg".into()],
            screen_width: 1920,
            screen_height: 1080,
        },
    }
}

pub fn remote_hello(key: Option<&str>, code: Option<&str>) -> RemoteHello {
    RemoteHello {
        role: RemoteRole::Remote,
        v: 1,
        key: key.map(Into::into),
        code: code.map(Into::into),
        name: "Phone".into(),
    }
}

/// An access unit that no decoder would show.
pub fn picture(key: bool, at: MediaTime) -> EncodedPicture {
    let nal = if key { 0x65 } else { 0x41 };
    EncodedPicture {
        annex_b: Bytes::copy_from_slice(&[0, 0, 0, 1, nal, 0x80]),
        config: Arc::new(H264Config {
            sps: Bytes::from_static(&[0x67, 0x64, 0, 0x28]),
            pps: Bytes::from_static(&[0x68, 0xEE]),
            width: 1920,
            height: 1080,
        }),
        key,
        captured: at,
        encoded: at,
    }
}

pub fn silence(first_frame: u64, frames: usize) -> PcmBlock {
    PcmBlock {
        samples: vec![0; frames * 2].into(),
        first_frame,
        silent: true,
        captured: MediaTime(0),
    }
}
