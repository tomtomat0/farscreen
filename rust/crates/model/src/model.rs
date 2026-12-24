use crate::{ErrorCode, Settings, SettingsKey, json};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const APP_NAME: &str = "Farscreen";

// ---- receivers ----------------------------------------------------------------------------------

string_enum! {
    /// How we talk to a receiver.
    pub enum ReceiverFamily {
        /// Any device that opened our receiver page (WebRTC, real time).
        Browser = "browser",
        /// Google Cast: Chromecast, Google TV, Nest speakers and displays, groups.
        Cast = "cast",
        /// UPnP/DLNA media renderer: most smart TVs, AV receivers, software players.
        Dlna = "dlna",
        /// Video-capable devices play URLs, audio endpoints (RAOP) take live audio. One physical
        /// device is one receiver.
        Airplay = "airplay",
    }
}

string_enum! {
    /// Used only to pick an icon and wording.
    pub enum ReceiverKind {
        Tv = "tv",
        Speaker = "speaker",
        Group = "group",
        Computer = "computer",
        Phone = "phone",
        Browser = "browser",
        Unknown = "unknown",
    }
}

string_enum! {
    /// Expected delay between the computer and the receiver for live mirroring.
    pub enum LatencyClass {
        Realtime = "realtime",
        Seconds = "seconds",
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReceiverCapabilities {
    /// Can show a live screen or window.
    pub live_video: bool,
    /// Can play live computer audio.
    pub live_audio: bool,
    /// Can play video files.
    pub media_video: bool,
    /// Can play audio files.
    pub media_audio: bool,
    /// Can show still images.
    pub images: bool,
    /// Volume can be set remotely.
    pub volume: bool,
    pub live_latency: LatencyClass,
    /// Shows subtitles of media files it plays. `None`: unknown, treated as no.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subtitles: Option<bool>,
}

string_enum! {
    /// What a receiver needs before we may use it.
    pub enum ReceiverAuth {
        /// Ready.
        None = "none",
        /// The user must type the receiver's password.
        Password = "password",
        /// The receiver shows a code that the user must type once (pairing).
        Pin = "pin",
        /// The receiver only accepts authentication that Farscreen does not implement.
        Unsupported = "unsupported",
    }
}

string_enum! {
    pub enum DiscoverySource {
        Mdns = "mdns",
        Ssdp = "ssdp",
        Manual = "manual",
        Web = "web",
        /// Heard only over Bluetooth LE: an Apple TV that announces its address there.
        Bluetooth = "bluetooth",
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Receiver {
    /// Stable: family, a colon and the unique id of the device.
    pub id: String,
    pub family: ReceiverFamily,
    pub name: String,
    pub kind: ReceiverKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manufacturer: Option<String>,
    /// IPv4 (preferred) or IPv6 literal, never a host name. Empty for browser receivers.
    pub host: String,
    /// Main control port of the protocol.
    pub port: u16,
    pub capabilities: ReceiverCapabilities,
    pub auth: ReceiverAuth,
    /// Why the receiver is unsupported or limited, as a plain sentence.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Pairing credentials or a password are stored for this receiver.
    pub paired: bool,
    pub source: DiscoverySource,
    /// False once the receiver stopped answering. Kept while a session uses it.
    pub online: bool,
    /// Unix time in milliseconds, like every time in the state.
    pub last_seen: u64,
    /// Added by address by the user; kept across restarts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pinned: Option<bool>,
    /// Facts the drivers need, see each driver. Never shown to users.
    pub meta: BTreeMap<String, String>,
}

// ---- sources ------------------------------------------------------------------------------------

/// What is sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum SourceSpec {
    /// A whole display. `source_id` (`screen:<n>:<m>`) is a position in the list of displays;
    /// `display_id`, when known, tells which monitor it meant when it was chosen. Where Wayland
    /// shows the windows it is one of those that [`PortalSource`] tells apart.
    Display {
        source_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        display_id: Option<String>,
    },
    /// A single application window, `window:<hwnd>:<n>`, with the X server's id on Linux.
    Window { source_id: String },
    /// Computer audio only.
    Audio,
    /// The media queue.
    Media,
}

string_enum! {
    /// What Linux lists on Wayland instead of screens and windows: the desktop's own dialog picks,
    /// so these have no picture, no size and no name of what they show.
    pub enum PortalSource {
        /// What was chosen in the dialog last time, else the dialog.
        Chosen = "chosen",
        /// Always the dialog. Listed once something was chosen before.
        New = "new",
        /// A screen that exists only on the receiver.
        Virtual = "virtual",
    }
}

impl PortalSource {
    /// The id of the source that stands for this.
    pub fn id(self) -> &'static str {
        match self {
            Self::Chosen => "screen:portal",
            Self::New => "screen:portal-new",
            Self::Virtual => "screen:portal-virtual",
        }
    }

    /// From the id of a source; None for a real screen or window.
    pub fn of(source_id: &str) -> Option<Self> {
        let mut all = Self::ALL.iter().copied();
        all.find(|portal| portal.id() == source_id)
    }
}

impl SourceSpec {
    /// Which of the desktop's own dialogs picks what this shows, if any.
    pub fn portal(&self) -> Option<PortalSource> {
        match self {
            Self::Display { source_id, .. } => PortalSource::of(source_id),
            _ => None,
        }
    }

    /// Whether both mean the same thing to send. The display id does not count.
    pub fn is_same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Display { source_id: a, .. }, Self::Display { source_id: b, .. })
            | (Self::Window { source_id: a }, Self::Window { source_id: b }) => a == b,
            (Self::Audio, Self::Audio) | (Self::Media, Self::Media) => true,
            _ => false,
        }
    }
}

/// [`SourceSpec::is_same`] where either may be missing. Two missing sources are the same.
pub fn same_source(a: Option<&SourceSpec>, b: Option<&SourceSpec>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.is_same(b),
        (None, None) => true,
        _ => false,
    }
}

string_enum! {
    pub enum CaptureSourceKind {
        Display = "display",
        Window = "window",
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CaptureSource {
    pub kind: CaptureSourceKind,
    pub source_id: String,
    pub name: String,
    /// For displays: an id that stays with the monitor.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub primary: Option<bool>,
    /// A display of a virtual display driver, usable as an extended desktop.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub r#virtual: Option<bool>,
    /// Raised every time a new thumbnail is available at `/api/thumb/<source_id>`.
    pub thumb_version: u64,
}

// ---- media files and the queue ------------------------------------------------------------------

string_enum! {
    pub enum MediaKind {
        Video = "video",
        Audio = "audio",
        Image = "image",
    }
}

string_enum! {
    pub enum SubtitleOrigin {
        /// A separate .srt or .vtt file next to the media.
        Sidecar = "sidecar",
        /// Inside the container (needs ffmpeg).
        Embedded = "embedded",
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubtitleTrack {
    pub id: String,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    pub origin: SubtitleOrigin,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioTrackInfo {
    pub index: u32,
    pub codec: String,
    pub channels: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaItem {
    pub id: String,
    /// Absolute path on this computer.
    pub path: String,
    /// File name without directory.
    pub name: String,
    pub title: String,
    pub kind: MediaKind,
    pub size_bytes: u64,
    /// MIME type of the file as stored.
    pub mime: String,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "json::optional_number"
    )]
    pub duration_sec: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_codec: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_codec: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_channels: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_tracks: Option<Vec<AudioTrackInfo>>,
    pub subtitles: Vec<SubtitleTrack>,
    /// Set when the file could not be read or probed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

string_enum! {
    pub enum RepeatMode {
        Off = "off",
        All = "all",
        One = "one",
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaQueueState {
    pub items: Vec<MediaItem>,
    /// Item that is loaded (playing or paused), if any.
    pub current_id: Option<String>,
    pub repeat: RepeatMode,
    pub shuffle: bool,
    /// Selected subtitle track of the current item.
    pub subtitle_id: Option<String>,
    /// Put together from all receivers that play the queue.
    pub playback: PlaybackStatus,
}

string_enum! {
    pub enum PlaybackState {
        Idle = "idle",
        Loading = "loading",
        Playing = "playing",
        Paused = "paused",
        Buffering = "buffering",
        Ended = "ended",
        Error = "error",
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaybackStatus {
    pub state: PlaybackState,
    #[serde(serialize_with = "json::number")]
    pub position_sec: f64,
    #[serde(serialize_with = "json::optional_number")]
    pub duration_sec: Option<f64>,
    /// When `position_sec` was sampled; lets windows extrapolate while playing.
    pub at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl PlaybackStatus {
    pub const IDLE: Self = Self {
        state: PlaybackState::Idle,
        position_sec: 0.0,
        duration_sec: None,
        at: 0,
        error: None,
    };
}

// ---- sessions -----------------------------------------------------------------------------------

string_enum! {
    pub enum SessionState {
        Connecting = "connecting",
        Active = "active",
        Paused = "paused",
        Reconnecting = "reconnecting",
        Error = "error",
    }
}

string_enum! {
    /// How content reaches the receiver.
    pub enum TransportKind {
        /// Peer-to-peer real-time stream to a browser receiver.
        Webrtc = "webrtc",
        /// Endless HTTP response (fragmented MP4, WebM or MPEG-TS) pulled by the receiver.
        LiveHttp = "live-http",
        /// Live HLS playlist pulled by the receiver.
        Hls = "hls",
        /// Real-time audio packets pushed to an AirPlay audio endpoint.
        Pcm = "pcm",
        /// The receiver plays a file URL served by us.
        MediaUrl = "media-url",
        AirplayMirror = "airplay-mirror",
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionStats {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "json::optional_number"
    )]
    pub fps: Option<f64>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "json::optional_number"
    )]
    pub bitrate_kbps: Option<f64>,
    /// Round-trip time of WebRTC sessions.
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "json::optional_number"
    )]
    pub rtt_ms: Option<f64>,
}

/// One per connected receiver.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Session {
    pub id: String,
    pub receiver_id: String,
    pub source: SourceSpec,
    pub state: SessionState,
    pub transport: Option<TransportKind>,
    pub latency: Option<LatencyClass>,
    pub started_at: u64,
    /// Readable problem in the states `Error` and `Reconnecting`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<ErrorCode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stats: Option<SessionStats>,
    /// 0 to 1, `None` when the receiver has no remote volume.
    #[serde(serialize_with = "json::optional_number")]
    pub volume: Option<f64>,
    pub muted: bool,
    /// Live sessions: whether the computer's sound goes along with the picture.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub with_sound: Option<bool>,
}

// ---- application state ----------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerInfo {
    /// HTTP port of the built-in server, 0 while it is not running.
    pub port: u16,
    /// `http://<lan-ip>:<port>` for every usable LAN address, best first.
    pub base_urls: Vec<String>,
    /// Page other devices open to become a receiver.
    pub receiver_url: String,
    /// Page phones open to control the app, includes the pairing key.
    pub remote_url: String,
    /// Six-digit code a phone can type instead of scanning the QR code.
    pub remote_code: String,
    /// Secret for the app's own windows to call `http://127.0.0.1:<port>/api/*`.
    pub local_key: String,
    /// The firewall appears to block other devices from reaching us.
    pub firewall_blocked: bool,
    /// Linux: the name of a firewall that is switched on and does not tell us what it lets in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub firewall_unread: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VirtualDisplayInfo {
    /// A supported virtual display driver is installed.
    pub driver_installed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub driver_name: Option<String>,
    /// We can switch the virtual monitor on and off ourselves.
    pub controllable: bool,
    /// A virtual monitor is currently attached.
    pub active: bool,
    /// How to get one, or why it failed, in plain language.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolsInfo {
    pub ffmpeg_path: Option<String>,
    pub ffmpeg_version: Option<String>,
    pub ffprobe_path: Option<String>,
}

string_enum! {
    pub enum NoticeLevel {
        Info = "info",
        Warning = "warning",
        Error = "error",
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Notice {
    pub id: String,
    pub level: NoticeLevel,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub receiver_id: Option<String>,
    pub at: u64,
}

string_enum! {
    pub enum AuthPromptKind {
        Pin = "pin",
        Password = "password",
    }
}

/// A receiver is asking the user for something.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthPrompt {
    pub receiver_id: String,
    pub kind: AuthPromptKind,
    /// Set after a failed attempt.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

string_enum! {
    /// Names as Node reports them.
    pub enum Platform {
        Windows = "win32",
        Mac = "darwin",
        Linux = "linux",
    }
}

impl Platform {
    /// The one this program was built for.
    pub const OWN: Self = if cfg!(target_os = "linux") {
        Self::Linux
    } else {
        Self::Windows
    };
}

/// Pushed to the app's windows. Phones see a part of it, `RemoteState`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppState {
    pub app_version: String,
    pub platform: Platform,
    pub settings: Settings,
    /// Source applied to newly connected receivers.
    pub selected_source: Option<SourceSpec>,
    pub sources: Vec<CaptureSource>,
    pub receivers: Vec<Receiver>,
    pub sessions: Vec<Session>,
    pub queue: MediaQueueState,
    pub server: ServerInfo,
    pub virtual_display: VirtualDisplayInfo,
    pub tools: ToolsInfo,
    pub notices: Vec<Notice>,
    pub auth_prompt: Option<AuthPrompt>,
    /// Number of phone remotes currently connected.
    pub remotes: u32,
    /// A discovery sweep is running.
    pub scanning: bool,
    /// The Bluetooth radio, which finds Apple TVs on other networks nearby. `None`: not watched.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bluetooth: Option<BluetoothState>,
    /// The tray panel stays open when it loses focus.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub panel_pinned: Option<bool>,
    /// Linux: the shortcuts that do not work with the keys in the settings, as the desktop did not give
    /// them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_shortcuts: Option<Vec<SettingsKey>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub update: Option<UpdateInfo>,
}

string_enum! {
    /// The Bluetooth radio of this computer, as the system reports it.
    pub enum BluetoothState {
        On = "on",
        /// Switched off, also by flight mode.
        Off = "off",
        /// This computer has no Bluetooth radio, or on Linux none that can be used.
        None = "none",
    }
}

string_enum! {
    pub enum UpdateStatus {
        /// This copy cannot update itself (not installed with the installer), or on Linux cannot
        /// look for updates.
        Unavailable = "unavailable",
        Idle = "idle",
        Checking = "checking",
        /// `version` is on its way.
        Downloading = "downloading",
        /// `version` installs when Farscreen quits. On Linux it is available: the package manager
        /// installs it, and Farscreen only opens the page of the release.
        Ready = "ready",
        Error = "error",
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateInfo {
    pub status: UpdateStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// 0 to 100 while downloading.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub percent: Option<u32>,
    /// Last time a check finished.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checked_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Linux: another version was installed over this one and takes over after a restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restart: Option<bool>,
}
