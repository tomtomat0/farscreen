//! Receivers, the drivers that speak their protocols, and connections to them.

use super::newer_playback;
use crate::{
    Event, EventStream, Events, Opened, PcmTarget, Result, RtcLink, StoredCredential, Task,
    VideoWriter, unsupported,
};
use farscreen_model::{
    DiscoverySource, LatencyClass, MediaItem, MediaKind, PlaybackStatus, Receiver, ReceiverAuth,
    ReceiverCapabilities, ReceiverFamily, ReceiverKind, RtcSignal,
};
use std::collections::BTreeMap;
use std::future::ready;
use std::net::IpAddr;
use std::rc::Rc;

// ---- discovery ----------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MdnsService {
    /// In lower case, with `.local` and without a dot at the end: `_googlecast._tcp.local`. The
    /// same form as [`ReceiverDriver::mdns_types`].
    pub kind: String,
    pub name: String,
    pub host: String,
    pub addresses: Vec<IpAddr>,
    pub port: u16,
    pub txt: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SsdpDevice {
    pub address: IpAddr,
    pub location: String,
    pub target: String,
    pub usn: String,
    pub server: String,
    /// Names in lower case.
    pub headers: BTreeMap<String, String>,
}

/// A receiver as its driver sees it. The registry adds the rest.
#[derive(Debug, Clone, PartialEq)]
pub struct ReceiverDraft {
    pub id: String,
    pub family: ReceiverFamily,
    pub name: String,
    pub kind: ReceiverKind,
    pub model: Option<String>,
    pub manufacturer: Option<String>,
    pub host: String,
    pub port: u16,
    pub capabilities: ReceiverCapabilities,
    pub auth: ReceiverAuth,
    pub note: Option<String>,
    pub meta: BTreeMap<String, String>,
}

/// A receiver that can do nothing, to fill in from.
pub const NO_CAPABILITIES: ReceiverCapabilities = ReceiverCapabilities {
    live_video: false,
    live_audio: false,
    media_video: false,
    media_audio: false,
    images: false,
    volume: false,
    live_latency: LatencyClass::Seconds,
    subtitles: None,
};

#[derive(Debug, Clone, PartialEq)]
pub enum RegistryEvent {
    /// The list or something in it changed. Also comes with the other two.
    Changed,
    Online(Rc<Receiver>),
    Offline(Rc<Receiver>),
}

impl Event for RegistryEvent {
    fn replaces(&self, older: &Self) -> bool {
        match (self, older) {
            (Self::Changed, Self::Changed) => true,
            (Self::Online(a), Self::Online(b)) | (Self::Offline(a), Self::Offline(b)) => {
                a.id == b.id
            }
            _ => false,
        }
    }
}

pub trait ReceiverRegistry {
    fn list(&self) -> Vec<Receiver>;
    fn get(&self, id: &str) -> Option<Receiver>;
    fn upsert(&self, draft: ReceiverDraft, source: DiscoverySource) -> Receiver;
    fn mark_offline(&self, id: &str);
    fn remove(&self, id: &str);
    /// Reads again whether credentials are stored.
    fn refresh_paired(&self, id: &str);
    /// A receiver in use stays in the list while it is offline, or after its family was switched
    /// off in the settings. Once it is released, the first goes after the usual time and the second
    /// at once.
    fn set_in_use(&self, id: &str, in_use: bool);
    fn events(&self) -> &Events<RegistryEvent>;
}

// ---- what a receiver takes ------------------------------------------------------------------------------

/// Always H.264 and AAC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveContainer {
    /// Fragmented.
    Mp4,
    MpegTs,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveFormat {
    WebRtc,
    Http {
        container: LiveContainer,
        video: bool,
        audio: bool,
    },
    Hls {
        segments: LiveContainer,
        video: bool,
        audio: bool,
    },
    Pcm {
        sample_rate: u32,
        block_frames: u32,
    },
    AirplayMirror {
        audio: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiveLimits {
    pub max_width: u32,
    pub max_height: u32,
    pub max_fps: u32,
    pub max_video_kbps: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Want {
    pub video: bool,
    pub audio: bool,
}

/// How a file gets to a receiver. The reasons are sentences for the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaSupport {
    Direct {
        mime: String,
    },
    Convert {
        reason: String,
        target: ConvertTarget,
    },
    /// Play it here and send it live.
    Live {
        reason: String,
    },
    Unsupported {
        reason: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConvertTarget {
    pub container: ConvertContainer,
    pub h264: bool,
    pub audio: ConvertAudio,
    pub max_audio_channels: u32,
    pub max_height: u32,
    /// The receiver asks for byte ranges, which a file that is still being written cannot answer.
    /// So it gets HLS from finished segments, and plays while the rest is converted.
    pub needs_ranges: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConvertContainer {
    Mp4,
    MpegTs,
    Mp3,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConvertAudio {
    Aac,
    Ac3,
    Eac3,
    Mp3,
}

// ---- drivers -------------------------------------------------------------------------------------------

/// Knows one family of receivers.
pub trait ReceiverDriver {
    fn family(&self) -> ReceiverFamily;

    /// Service types to look for, written like [`MdnsService::kind`] and compared with it as they
    /// are: `_googlecast._tcp.local`.
    fn mdns_types(&self) -> &'static [&'static str] {
        &[]
    }
    /// `existing` is the receiver known under this id, whose facts may come from another service.
    fn draft_from_mdns(
        &self,
        _service: &MdnsService,
        _existing: Option<&Receiver>,
    ) -> Option<ReceiverDraft> {
        None
    }
    /// For a service that said goodbye. `kind` as in [`MdnsService::kind`].
    fn id_from_mdns(&self, _kind: &str, _name: &str) -> Option<String> {
        None
    }
    fn ssdp_targets(&self) -> &'static [&'static str] {
        &[]
    }
    /// `None`: not a receiver.
    fn draft_from_ssdp(&self, _device: SsdpDevice) -> Task<Result<Option<ReceiverDraft>>> {
        Box::pin(ready(Ok(None)))
    }
    /// Looks for receivers at an address that the user typed.
    fn probe(&self, _host: String) -> Task<Result<Vec<ReceiverDraft>>> {
        Box::pin(ready(Ok(Vec::new())))
    }

    /// Best first. Empty when the receiver cannot show or play what is wanted.
    fn live_formats(&self, receiver: &Receiver, want: Want) -> Vec<LiveFormat>;
    fn live_limits(&self, _receiver: &Receiver) -> Option<LiveLimits> {
        None
    }
    fn media_support(&self, receiver: &Receiver, item: &MediaItem) -> MediaSupport;

    /// Nothing is left behind when the task is dropped.
    fn connect(
        &self,
        receiver: Receiver,
        credential: Option<StoredCredential>,
    ) -> Task<Result<Opened<dyn ReceiverConnection, ConnectionEvent>>>;
    /// Makes the receiver show a code.
    fn begin_pairing(&self, _receiver: Receiver) -> Task<Result<Box<dyn PairingFlow>>> {
        unsupported()
    }
    fn dispose(&self) {}
}

/// The receiver shows a code. Dropping this cancels the pairing.
pub trait PairingFlow {
    fn submit(self: Box<Self>, code: String) -> Task<Result<StoredCredential>>;
}

#[derive(Clone)]
pub struct Drivers {
    pub browser: Rc<dyn ReceiverDriver>,
    pub cast: Rc<dyn ReceiverDriver>,
    pub dlna: Rc<dyn ReceiverDriver>,
    pub airplay: Rc<dyn ReceiverDriver>,
}

impl Drivers {
    pub fn get(&self, family: ReceiverFamily) -> &Rc<dyn ReceiverDriver> {
        match family {
            ReceiverFamily::Browser => &self.browser,
            ReceiverFamily::Cast => &self.cast,
            ReceiverFamily::Dlna => &self.dlna,
            ReceiverFamily::Airplay => &self.airplay,
        }
    }

    pub fn all(&self) -> [&Rc<dyn ReceiverDriver>; 4] {
        [&self.browser, &self.cast, &self.dlna, &self.airplay]
    }
}

// ---- connections ---------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadSubtitle {
    /// WebVTT.
    pub url: String,
    pub label: String,
    pub language: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LoadRequest {
    pub url: String,
    pub mime: String,
    pub kind: MediaKind,
    /// Without an end.
    pub live: bool,
    pub title: String,
    pub duration_sec: Option<f64>,
    pub start_sec: Option<f64>,
    pub size_bytes: Option<u64>,
    pub seekable: bool,
    pub subtitles: Vec<LoadSubtitle>,
    pub active_subtitle: Option<usize>,
    pub art_url: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

/// Numbers must be finite: `parse::<f64>()` also reads "NaN" and "inf" from what a device sends.
#[derive(Debug, Clone, PartialEq)]
pub enum ConnectionEvent {
    Playback(PlaybackStatus),
    /// `None` when the receiver has no volume of its own. From 0 to 1.
    Volume {
        level: Option<f64>,
        muted: bool,
    },
    /// The last event. `by_receiver`: somebody ended it there, so do not connect again.
    Closed {
        by_receiver: bool,
        reason: String,
    },
}

impl Event for ConnectionEvent {
    fn replaces(&self, older: &Self) -> bool {
        match (self, older) {
            (Self::Playback(new), Self::Playback(old)) => newer_playback(new, old),
            (Self::Volume { .. }, Self::Volume { .. }) => true,
            _ => false,
        }
    }

    fn comes_after(&self, older: &Self) -> bool {
        matches!((self, older), (Self::Playback(_), Self::Playback(_)))
    }

    fn is_last(&self) -> bool {
        matches!(self, Self::Closed { .. })
    }
}

/// Which of the optional methods work.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ConnectionFeatures {
    pub subtitle: bool,
    pub pcm: bool,
    pub rtc: bool,
    pub mirror: bool,
}

/// An open control connection to one receiver. Dropping it cuts the line. Requests that were
/// written are not taken back when their task is dropped; only the answer is.
pub trait ReceiverConnection {
    fn features(&self) -> ConnectionFeatures {
        ConnectionFeatures::default()
    }
    /// Returns when the receiver has accepted the request.
    fn load(&self, request: LoadRequest) -> Task<Result<()>>;
    fn play(&self) -> Task<Result<()>>;
    fn pause(&self) -> Task<Result<()>>;
    fn seek(&self, position_sec: f64) -> Task<Result<()>>;
    /// The connection stays open for the next `load`.
    fn stop(&self) -> Task<Result<()>>;
    /// From 0 to 1.
    fn set_volume(&self, level: f64) -> Task<Result<()>>;
    fn set_muted(&self, muted: bool) -> Task<Result<()>>;
    fn set_subtitle(&self, _index: Option<usize>) -> Task<Result<()>> {
        unsupported()
    }
    fn open_pcm(&self, _sample_rate: u32, _block_frames: u32) -> Task<Result<PcmLink>> {
        unsupported()
    }
    fn open_rtc(
        &self,
        _session_id: String,
        _want: Want,
    ) -> Task<Result<Opened<dyn RtcChannel, RtcChannelEvent>>> {
        unsupported()
    }
    /// `audio`: sound is wanted along with the picture.
    fn open_mirror(&self, _want: MirrorFormat, _audio: bool) -> Task<Result<MirrorLink>> {
        unsupported()
    }
    /// Says goodbye. Has a time limit of its own.
    fn close(&self) -> Task<()>;
}

/// Live sound to a receiver. The writer moves into the pipeline; for another pipeline, open
/// another link.
pub struct PcmLink {
    pub sound: PcmTarget,
    pub sink: Rc<dyn MediaSink>,
}

/// The far end of writers. The connection it belongs to reports when it breaks.
pub trait MediaSink {
    /// Ends the stream and keeps the connection. Can be called again.
    fn close(&self) -> Task<()>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MirrorFormat {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub max_video_kbps: u32,
}

/// A screen mirroring stream, with what the receiver agreed to. The writers move into the
/// pipeline; for another pipeline, open another link.
pub struct MirrorLink {
    pub format: MirrorFormat,
    pub video: Box<dyn VideoWriter>,
    /// `None` when the receiver refused the sound: the picture goes on without it.
    pub sound: Option<PcmTarget>,
    pub sink: Rc<dyn MediaSink>,
    pub events: EventStream<MirrorEvent>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MirrorEvent {
    /// Data was lost or dropped. Goes to [`Pipeline::request_key_frame`](crate::Pipeline).
    KeyFrameWanted,
}

impl Event for MirrorEvent {
    fn replaces(&self, _older: &Self) -> bool {
        true
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RtcChannelEvent {
    Signal(RtcSignal),
    /// `Closed` is the last event.
    Link(RtcLink),
}

impl Event for RtcChannelEvent {
    fn is_last(&self) -> bool {
        *self == Self::Link(RtcLink::Closed)
    }
}

/// Signaling to the WebRTC end in a receiver page.
pub trait RtcChannel {
    fn send(&self, signal: RtcSignal);
    fn set_paused(&self, paused: bool);
    fn close(&self);
}

// ---- AirPlay 1 sound --------------------------------------------------------------------------------------

#[derive(Clone, PartialEq, Eq)]
pub struct RaopTarget {
    pub host: String,
    pub port: u16,
    pub name: String,
    pub txt: BTreeMap<String, String>,
    pub password: Option<String>,
}

impl std::fmt::Debug for RaopTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "RaopTarget({} at {}:{})",
            self.name, self.host, self.port
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RaopNeeds {
    Password,
    Pairing,
    Unsupported,
}

pub trait RaopClient {
    /// Judges by the mDNS record alone. The text is for the user.
    fn can_stream(&self, txt: &BTreeMap<String, String>) -> Result<(), (RaopNeeds, String)>;
    fn open(&self, target: RaopTarget, volume: f64, client_name: String) -> Task<Result<RaopLink>>;
}

/// The writer moves into the pipeline, like that of [`PcmLink`].
pub struct RaopLink {
    pub sound: PcmTarget,
    pub session: Rc<dyn RaopSession>,
    pub closed: EventStream<RaopClosed>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RaopClosed {
    pub by_receiver: bool,
    pub reason: String,
}

impl Event for RaopClosed {
    fn is_last(&self) -> bool {
        true
    }
}

pub trait RaopSession {
    fn set_volume(&self, level: f64) -> Task<Result<()>>;
    fn close(&self) -> Task<()>;
}
