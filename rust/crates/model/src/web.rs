//! Messages between the built-in server and the two web pages it serves to other devices. See
//! `src/shared/web.ts` for the rules of the connection and the HTTP routes.
//!
//! What arrives from a page is read with [`crate::validate`].

use crate::{
    CaptureSource, Command, CommandResult, MediaKind, MediaQueueState, Notice, Platform,
    PlaybackState, QualityPreset, Receiver, Session, Settings, SourceSpec, json,
};
use serde::{Deserialize, Serialize};
use std::fmt;

pub const WEB_PROTOCOL_VERSION: u32 = 1;

/// The pages compare the reason of a `bye` with these three, so the text must stay the same as in
/// `src/web/receiver/bye.ts`. Any other reason is only shown.
pub const BYE_RELOAD: &str = "This page is out of date. Reload it.";
/// The same screen is already connected, for example in a second tab.
pub const BYE_DUPLICATE: &str = "This screen is already open in another tab or window.";
pub const BYE_SHUTDOWN: &str = "Farscreen is closing.";

/// WebRTC signaling, relayed between the sending end and the receiver page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase"
)]
pub enum RtcSignal {
    Offer {
        sdp: String,
    },
    Answer {
        sdp: String,
    },
    Candidate {
        candidate: String,
        sdp_mid: Option<String>,
        #[serde(rename = "sdpMLineIndex")]
        sdp_m_line_index: Option<u16>,
    },
    EndOfCandidates,
}

// ---- receiver page --------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReceiverPageCaps {
    pub webrtc: bool,
    /// Media Source Extensions are present.
    pub mse: bool,
    /// MIME types the page's WebRTC can receive, lower-case, for example `video/h264`.
    pub rtc_video_codecs: Vec<String>,
    /// MIME types for which `canPlayType()` answered "probably" or "maybe".
    pub playable: Vec<String>,
    pub screen_width: u32,
    pub screen_height: u32,
}

string_enum! {
    /// Always "receiver"; tells the two greetings apart.
    #[derive(Default)]
    pub enum ReceiverRole {
        #[default]
        Receiver = "receiver",
    }
}

string_enum! {
    /// Always "remote"; tells the two greetings apart.
    #[derive(Default)]
    pub enum RemoteRole {
        #[default]
        Remote = "remote",
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReceiverHello {
    pub role: ReceiverRole,
    pub v: u32,
    /// Random id the page keeps, so that the device stays the same across reloads.
    pub device_id: String,
    /// Name given to this screen on the page, or a guess from the user agent.
    pub name: String,
    pub user_agent: String,
    pub caps: ReceiverPageCaps,
}

string_enum! {
    /// Progress of the page's RTCPeerConnection.
    pub enum PageRtcState {
        Connecting = "connecting",
        Connected = "connected",
        Disconnected = "disconnected",
        Failed = "failed",
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all_fields = "camelCase")]
pub enum ReceiverToServer {
    #[serde(rename = "hello")]
    Hello(ReceiverHello),
    /// The person renamed this screen on the page.
    #[serde(rename = "rename")]
    Rename { name: String },
    #[serde(rename = "rtc.signal")]
    RtcSignal {
        session_id: String,
        signal: RtcSignal,
    },
    #[serde(rename = "rtc.state")]
    RtcState {
        session_id: String,
        state: PageRtcState,
    },
    /// State of the page's media element while it plays a file.
    #[serde(rename = "media.state")]
    MediaState {
        session_id: String,
        state: PlaybackState,
        #[serde(serialize_with = "json::number")]
        position_sec: f64,
        #[serde(serialize_with = "json::optional_number")]
        duration_sec: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    #[serde(rename = "volume")]
    Volume {
        #[serde(serialize_with = "json::number")]
        level: f64,
        muted: bool,
    },
    /// The person closed the session on the page.
    #[serde(rename = "leave")]
    Leave { session_id: String },
    #[serde(rename = "pong")]
    Pong,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebSubtitle {
    pub url: String,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all_fields = "camelCase")]
pub enum ServerToReceiver {
    #[serde(rename = "welcome")]
    Welcome {
        v: u32,
        host_name: String,
        receiver_id: String,
    },
    /// Nothing is being sent: show the waiting screen.
    #[serde(rename = "idle")]
    Idle,
    /// A live session starts: create an RTCPeerConnection and wait for the offer.
    #[serde(rename = "rtc.start")]
    RtcStart {
        session_id: String,
        audio: bool,
        video: bool,
    },
    #[serde(rename = "rtc.signal")]
    RtcSignal {
        session_id: String,
        signal: RtcSignal,
    },
    #[serde(rename = "rtc.stop")]
    RtcStop { session_id: String },
    /// Play a file or image in the page's own player.
    #[serde(rename = "media.load")]
    MediaLoad {
        session_id: String,
        url: String,
        mime: String,
        kind: MediaKind,
        title: String,
        #[serde(serialize_with = "json::number")]
        start_sec: f64,
        autoplay: bool,
        subtitles: Vec<WebSubtitle>,
        /// Index into `subtitles`.
        active_subtitle: Option<u32>,
    },
    #[serde(rename = "media.play")]
    MediaPlay { session_id: String },
    #[serde(rename = "media.pause")]
    MediaPause { session_id: String },
    #[serde(rename = "media.seek")]
    MediaSeek {
        session_id: String,
        #[serde(serialize_with = "json::number")]
        position_sec: f64,
    },
    #[serde(rename = "media.subtitle")]
    MediaSubtitle {
        session_id: String,
        index: Option<u32>,
    },
    #[serde(rename = "media.stop")]
    MediaStop { session_id: String },
    /// Live sessions: the sender paused or resumed.
    #[serde(rename = "paused")]
    Paused { session_id: String, paused: bool },
    #[serde(rename = "volume")]
    Volume {
        #[serde(serialize_with = "json::number")]
        level: f64,
        muted: bool,
    },
    #[serde(rename = "ping")]
    Ping,
    /// The server is going away or the session was refused.
    #[serde(rename = "bye")]
    Bye { reason: String },
}

// ---- remote page ----------------------------------------------------------------------------------

/// The settings a phone may see.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteSettings {
    pub remote_input_enabled: bool,
    pub send_audio: bool,
    pub quality: QualityPreset,
}

impl From<&Settings> for RemoteSettings {
    fn from(settings: &Settings) -> Self {
        Self {
            remote_input_enabled: settings.remote_input_enabled,
            send_audio: settings.send_audio,
            quality: settings.quality,
        }
    }
}

/// The part of the state a paired phone may see. File paths must be reduced to names before.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteState {
    pub host_name: String,
    /// The system of this computer, for the names of its keys. Missing means Windows, which sends
    /// what it always sent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub platform: Option<Platform>,
    pub selected_source: Option<SourceSpec>,
    pub sources: Vec<CaptureSource>,
    pub receivers: Vec<Receiver>,
    pub sessions: Vec<Session>,
    pub queue: MediaQueueState,
    pub notices: Vec<Notice>,
    pub settings: RemoteSettings,
}

/// Pairs with the `key` from the QR code or an earlier visit, or with the six-digit `code`. Its
/// `Debug` shows neither.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteHello {
    pub role: RemoteRole,
    pub v: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    pub name: String,
}

impl fmt::Debug for RemoteHello {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteHello")
            .field("v", &self.v)
            .field("key", &self.key.as_ref().map(|_| "***"))
            .field("code", &self.code.as_ref().map(|_| "***"))
            .field("name", &self.name)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all_fields = "camelCase")]
pub enum RemoteToServer {
    #[serde(rename = "hello")]
    Hello(RemoteHello),
    #[serde(rename = "command")]
    Command { id: u64, command: Command },
    /// Ask for live previews of these sources. An empty list stops them.
    #[serde(rename = "previews")]
    Previews { source_ids: Vec<String> },
    #[serde(rename = "pong")]
    Pong,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all_fields = "camelCase")]
pub enum ServerToRemote {
    #[serde(rename = "welcome")]
    Welcome {
        v: u32,
        /// To store for the next visit.
        key: String,
        state: Box<RemoteState>,
    },
    /// Wrong key or code, or remotes are disabled.
    #[serde(rename = "denied")]
    Denied { reason: String },
    #[serde(rename = "state")]
    State { state: Box<RemoteState> },
    #[serde(rename = "result")]
    Result { id: u64, result: CommandResult },
    /// A new picture is at `/api/preview/<source_id>?k=<key>&v=<version>`.
    #[serde(rename = "preview")]
    Preview { source_id: String, version: u64 },
    #[serde(rename = "ping")]
    Ping,
    #[serde(rename = "bye")]
    Bye { reason: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_greeting_of_a_phone_shows_no_secrets() {
        let hello = RemoteHello {
            role: RemoteRole::Remote,
            v: 1,
            key: Some("hunter2".into()),
            code: Some("123456".into()),
            name: "Phone".into(),
        };
        let text = format!("{:?}", RemoteToServer::Hello(hello));
        assert!(text.contains("Phone"), "{text}");
        assert!(
            !text.contains("hunter2") && !text.contains("123456"),
            "{text}"
        );
    }
}
