// SPDX-License-Identifier: GPL-3.0-or-later
//! The control side of a mirroring session, on the core thread. Protocol knowledge from
//! doubletake (LGPL-3.0-or-later), mirror.go (setupMirrorSessionAttempt, sessionPlist,
//! controlPlist, feedbackLoop, Close), fairplay.go and event_channel.go.
//!
//! Sequence: [POST /fp-setup m1, m3] -> SETUP control (session root, combined /info) -> event
//! channel -> [RECORD] -> SETUP audio (type 96) -> SETUP video (type 110) -> TCP data connection
//! -> [RECORD] -> codec packet and pictures, heartbeat every second, POST /feedback every two
//! seconds -> TEARDOWN. Receivers that refuse the control-only SETUP get the older media-first
//! order (the audio SETUP carries the session root).
//!
//! Pictures are encrypted with ChaCha20-Poly1305 keyed from the pairing secret on receivers with
//! CoreUtils pairing (Apple TV, AirPlay 2 TVs), otherwise with AES-128-CTR keyed from the stream
//! key that FairPlay hands over (or the descriptor's shk).

use super::audio::{self, AudioSetup, Security};
use super::clock::{Clock, Timing};
use super::policy::{DisplayInfo, Policy, display_of, mirror_format, mirror_policy};
use super::stream::{self, Lost, PictureCipher};
use super::{MediaState, VIDEO_LEAD_MS};
use crate::ap2::SenderInfo;
use crate::mirroring::{MirrorError, MirrorStart};
use crate::pairing::event_keys;
use crate::plist::{self, Dict, Value};
use crate::util::{crypto_failed, error, uuid};
use crate::wire::{RequestOptions, Wire, WireReply, WireRequest, WireResponse};
use farscreen_core::{
    EventSender, Lease, MediaSink, MirrorEvent, MirrorFormat, MirrorLink, Task, events,
    spawn_logged, spawn_scoped,
};
use farscreen_crypto::Random;
use farscreen_fairplay::{ENCRYPTION_TYPE, FairPlayError, FairPlaySender};
use farscreen_model::{ErrorCode, FarscreenError};
use farscreen_raop::packets::{FRAMES_PER_PACKET, SAMPLE_RATE, ntp_time, timing_reply};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, oneshot};

const MIRROR_UA: &str = "AirPlay/935.7.1";
const MIRROR_SOURCE_VERSION: &str = "980.71.1";
const BPLIST: &str = "application/x-apple-binary-plist";
const FEEDBACK_EVERY: Duration = Duration::from_secs(2);
const MAX_FEEDBACK_FAILURES: u32 = 3;
const KEY_FRAME_REQUEST: Duration = Duration::from_millis(500);
const ASYNC_CLOCK_WAIT: Duration = Duration::from_secs(3);
const TEARDOWN_LIMIT: Duration = Duration::from_secs(2);
const SETUP_ORDER_REJECTED: [u16; 6] = [400, 405, 406, 415, 455, 501];
const SETUP_SHAPE_REJECTED: [u16; 5] = [400, 406, 415, 455, 501];
/// Windows reports a datagram larger than the buffer as this error.
const WSAEMSGSIZE: i32 = 10040;
/// SETUP values of 44.1 kHz stereo ALAC.
const AUDIO_CT_ALAC: i32 = 2;
const AUDIO_FORMAT_ALAC: u32 = 0x40000;
/// Sound plays this long after its capture: as late as the picture.
const AUDIO_LATENCY_FRAMES: u32 = (VIDEO_LEAD_MS as u32 * SAMPLE_RATE).div_ceil(1000);

/// A random 63-bit stream id (receivers print it as unsigned decimal).
fn stream_id(random: Random) -> u64 {
    let mut bytes = [0u8; 8];
    random(&mut bytes);
    u64::from_be_bytes(bytes) & 0x7fff_ffff_ffff_ffff
}

fn random_bytes<const N: usize>(random: Random) -> [u8; N] {
    let mut bytes = [0u8; N];
    random(&mut bytes);
    bytes
}

fn stream_of(dict: Option<&Dict>, kind: f64) -> Option<&Dict> {
    match dict?.get("streams") {
        Some(Value::Array(streams)) => streams
            .iter()
            .filter_map(Value::as_dict)
            .find(|s| s.num("type") == Some(kind)),
        _ => None,
    }
}

/// An integer value as the receiver means it, also one above 2^63 that came back negative.
fn clock_id(value: Option<&Value>) -> Option<u64> {
    match value? {
        Value::Integer(n) => Some(*n as u64),
        Value::Real(r) if r.is_finite() && r.fract() == 0.0 => Some(*r as i128 as u64),
        _ => None,
    }
}

fn port_of(value: Option<f64>) -> Option<u16> {
    value
        .filter(|p| *p >= 1.0 && *p <= 65535.0)
        .map(|p| p as u16)
}

fn port_error(e: std::io::Error) -> FarscreenError {
    error(
        ErrorCode::Internal,
        "A network port for AirPlay could not be opened.",
    )
    .with_source(e)
}

/// The body of an RTSP request.
enum Body {
    None,
    Plist(Dict),
    Bytes(Vec<u8>, &'static str),
}

/// One mirroring session.
struct Session {
    me: Weak<Session>,
    control: Rc<Wire>,
    secret: Option<Vec<u8>>,
    host: String,
    ip: IpAddr,
    port: u16,
    name: String,
    sender: SenderInfo,
    want: MirrorFormat,
    audio: bool,
    timeout: Duration,
    random: Random,
    on_lost: Rc<dyn Fn(bool, String)>,
    policy: Policy,
    state: Arc<MediaState>,
    session_uri: String,
    session_uuid: String,
    accepted: Cell<bool>,
    closing: Cell<bool>,
    ended: Cell<bool>,
    events: RefCell<Option<Rc<Wire>>>,
    event_port: Cell<Option<u16>>,
    timing: RefCell<Option<Rc<UdpSocket>>>,
    probed: Cell<bool>,
    audio_control: RefCell<Option<std::net::UdpSocket>>,
    /// supportedFormats.screenStream of the receiver's /info (the sound it takes), when told.
    screen_formats: Cell<Option<u64>>,
    timeline_waiters: RefCell<Vec<oneshot::Sender<()>>>,
    tasks: RefCell<Vec<Lease>>,
}

/// Starts mirroring; see [`crate::mirroring::open`].
pub(crate) async fn open(start: MirrorStart) -> Result<MirrorLink, MirrorError> {
    let session = Session::new(start)?;
    // Dropping this future half way still ends what the receiver accepted.
    let mut guard = Guard(Some(session.clone()));
    let result = session.setup().await;
    guard.0 = None;
    if result.is_err() {
        session.shutdown(session.accepted.get()).await;
    }
    result
}

struct Guard(Option<Rc<Session>>);

impl Drop for Guard {
    fn drop(&mut self) {
        if let Some(session) = self.0.take() {
            spawn_logged("airplay mirror cancel", async move {
                session.shutdown(session.accepted.get()).await;
                Ok(())
            });
        }
    }
}

impl Session {
    fn new(o: MirrorStart) -> Result<Rc<Self>, MirrorError> {
        let ip: IpAddr = o.host.parse().map_err(|_| {
            error(
                ErrorCode::Unreachable,
                format!("{} could not be reached.", o.name),
            )
        })?;
        let encrypted = o.secret.is_some() && o.control.is_encrypted();
        let mut policy = mirror_policy(o.features, o.source_version.as_deref(), encrypted);
        if o.ntp_timing {
            policy.timing = Timing::Ntp;
        }
        let state = Arc::new(MediaState::new(Clock::new(policy.timing)));
        let host = if o.host.contains(':') {
            format!("[{}]", o.host)
        } else {
            o.host.clone()
        };
        let session_uri = format!("rtsp://{host}:{}/{}", o.port, stream_id(o.random));
        let session_uuid = uuid(o.random).to_uppercase();
        Ok(Rc::new_cyclic(|me| Self {
            me: me.clone(),
            control: o.control,
            secret: o.secret,
            host,
            ip,
            port: o.port,
            name: o.name,
            sender: o.sender,
            want: o.want,
            audio: o.audio,
            timeout: o.request_timeout,
            random: o.random,
            on_lost: o.on_lost,
            policy,
            state,
            session_uri,
            session_uuid,
            accepted: Cell::new(false),
            closing: Cell::new(false),
            ended: Cell::new(false),
            events: RefCell::new(None),
            event_port: Cell::new(None),
            timing: RefCell::new(None),
            probed: Cell::new(false),
            audio_control: RefCell::new(None),
            screen_formats: Cell::new(None),
            timeline_waiters: RefCell::new(Vec::new()),
            tasks: RefCell::new(Vec::new()),
        }))
    }

    fn rc(&self) -> Option<Rc<Self>> {
        self.me.upgrade()
    }

    async fn rtsp(
        &self,
        method: &str,
        uri: &str,
        body: Body,
        headers: &[(&str, &str)],
        limit: Option<Duration>,
    ) -> Result<WireResponse, FarscreenError> {
        let mut options = RequestOptions::rtsp(headers).timeout(limit.unwrap_or(self.timeout));
        let (bytes, kind) = match body {
            Body::None => (Vec::new(), None),
            Body::Plist(dict) => (plist::encode(&Value::Dict(dict)), Some(BPLIST)),
            Body::Bytes(bytes, kind) => (bytes, Some(kind)),
        };
        if let Some(kind) = kind {
            options.headers.push(("Content-Type".into(), kind.into()));
            options.body = bytes;
        }
        self.control.request(method, uri, options).await
    }

    fn refused(&self, status: u16) -> FarscreenError {
        let name = &self.name;
        match status {
            403 | 470 => error(
                ErrorCode::AuthFailed,
                format!("{name} no longer accepts this computer. Pair again."),
            ),
            453 => error(
                ErrorCode::Busy,
                format!("{name} is in use by another device."),
            ),
            _ => error(
                ErrorCode::Rejected,
                format!("{name} refused to start screen mirroring (status {status})."),
            ),
        }
    }

    fn ptp_unavailable(&self, reason: &str) -> MirrorError {
        let text = format!("{} did not share its clock ({reason}).", self.name);
        MirrorError::PtpUnavailable(error(ErrorCode::Rejected, text))
    }

    fn handshake(&self, e: FairPlayError) -> FarscreenError {
        let text = format!(
            "{} answered the screen mirroring handshake unexpectedly: {e}",
            self.name
        );
        error(ErrorCode::Rejected, text)
    }

    // ---- set-up -------------------------------------------------------------------------------

    async fn setup(&self) -> Result<MirrorLink, MirrorError> {
        let policy = self.policy;
        let random = self.random;
        self.control
            .set_rtsp_headers(vec![("User-Agent".into(), MIRROR_UA.into())]);

        // FairPlay SAP: the receiver unwraps our stream key from the ekey with the state of m3.
        let mut stream_key: [u8; 16] = random_bytes(random);
        let eiv: [u8; 16] = random_bytes(random);
        let mut ekey: Option<[u8; 72]> = None;
        if policy.fair_play {
            let mut fp = FairPlaySender::new(random);
            let r1 = self.fp_setup(fp.message1().to_vec()).await?;
            if r1.status == 200 {
                let m3 = fp.exchange_m3(&r1.body).map_err(|e| self.handshake(e))?;
                let r2 = self.fp_setup(m3.to_vec()).await?;
                if r2.status != 200 {
                    return Err(self.refused(r2.status).into());
                }
                fp.confirm_m4(&r2.body).map_err(|e| self.handshake(e))?;
                let raw: [u8; 16] = random_bytes(random);
                ekey = Some(fp.wrap_key(&raw, random).map_err(|e| self.handshake(e))?);
                // Our pair-verify does not ask for X-Apple-PD, so the receiver uses the key
                // unmixed.
                stream_key = raw;
                tracing::debug!("FairPlay handshake done");
            } else if r1.status != 404 {
                return Err(self.refused(r1.status).into());
            } else {
                tracing::info!("no FairPlay: the stream key goes in the stream descriptor");
            }
        }

        let local = self.control.local_address();
        let timing_port = match policy.timing {
            Timing::Ntp => Some(self.start_timing(local).await?),
            Timing::Ptp => None,
        };
        let audio_control = std::net::UdpSocket::bind((local, 0)).map_err(port_error)?;
        let audio_control_port = audio_control.local_addr().map_err(port_error)?.port();
        *self.audio_control.borrow_mut() = Some(audio_control);

        let sender = &self.sender;
        let mut root = Dict::new()
            .with("deviceID", sender.device_id.as_str())
            .with("macAddress", sender.device_id.as_str())
            .with("sessionUUID", self.session_uuid.as_str())
            .with("sourceVersion", MIRROR_SOURCE_VERSION)
            .with("isScreenMirroringSession", true)
            .with("timingProtocol", policy.timing.name())
            .with("osBuildVersion", "13F69")
            .with("model", "Linux")
            .with("name", sender.name.as_str());
        if let Some(port) = timing_port {
            root.insert("timingPort", port);
        } else {
            let peer = Dict::new()
                .with("ID", uuid(random).to_uppercase())
                .with("SupportsClockPortMatchingOverride", true)
                .with("DeviceType", 0)
                .with("Addresses", vec![Value::from(local.to_string())]);
            root.insert("timingPeerInfo", peer.clone());
            root.insert("timingPeerList", vec![Value::Dict(peer)]);
        }
        let with_fair_play = |dict: Dict| match ekey {
            Some(ekey) if !policy.core_utils => dict
                .with("ekey", ekey.to_vec())
                .with("eiv", eiv.to_vec())
                .with("et", 32),
            _ => dict,
        };

        let mut record_pending = true;
        let mut media_first = false;
        let mut display: Option<DisplayInfo> = None;
        let body = with_fair_play(
            root.clone()
                .with("updateSessionRequest", false)
                .with("combinedGetInfoWithControlSetup", true),
        );
        let control = self.setup_request(&self.session_uri, body).await?;
        let control_at = self.state.clock.now();
        if control.status == 200 {
            self.accepted.set(true);
            let res = plist::parse_dict(&control.body);
            let info = res.as_ref().and_then(|r| r.dict("info"));
            display = display_of(info);
            self.note_formats(info);
            record_pending = res.as_ref().and_then(|r| r.bool("skipRecord")) != Some(true);
            self.after_session_setup(res.as_ref(), &control.headers, control_at)
                .await?;
            if display.is_none() {
                display = self.fetch_display().await?;
            }
            if policy.record_before_media_setup && record_pending {
                let status = self.record().await?;
                if status == 200 {
                    record_pending = false;
                } else if status != 455 {
                    return Err(self.refused(status).into());
                }
            }
        } else if SETUP_ORDER_REJECTED.contains(&control.status) {
            media_first = true;
            tracing::debug!(
                "control-first SETUP refused ({}): media-first order",
                control.status
            );
        } else {
            return Err(self.refused(control.status).into());
        }

        // The sound stream: the session layout wants it, silent unless sound was asked for.
        let audio_key: Option<[u8; 32]> = policy.core_utils.then(|| random_bytes(random));
        let descriptor = |connections: bool| {
            let mut s = Dict::new()
                .with("type", 96)
                .with(
                    "streamConnectionID",
                    Value::Integer(stream_id(random).into()),
                )
                .with("ct", AUDIO_CT_ALAC)
                .with("spf", FRAMES_PER_PACKET as i32)
                .with("sr", SAMPLE_RATE as i32)
                .with("audioFormat", AUDIO_FORMAT_ALAC as i32)
                .with("audioMode", "default")
                .with("usingScreen", true)
                .with("latencyMin", 0)
                .with("latencyMax", AUDIO_LATENCY_FRAMES as i32);
            if connections {
                if let Some(key) = audio_key {
                    s.insert("shk", key.to_vec());
                }
                s.insert("isMedia", false);
                s.insert("supportsDynamicStreamID", true);
                let rtp = Dict::new().with(
                    "streamConnectionKeyUseStreamEncryptionKey",
                    audio_key.is_some(),
                );
                let rtcp = Dict::new().with("streamConnectionKeyPort", audio_control_port);
                s.insert(
                    "streamConnections",
                    Dict::new()
                        .with("streamConnectionTypeRTP", rtp)
                        .with("streamConnectionTypeRTCP", rtcp),
                );
            } else {
                s.insert("controlPort", audio_control_port);
                if let Some(key) = audio_key {
                    s.insert("shk", key.to_vec());
                }
            }
            let streams = vec![Value::Dict(s)];
            if media_first {
                with_fair_play(root.clone().with("streams", streams))
            } else {
                Dict::new().with("streams", streams)
            }
        };
        let mut layout = policy.audio_stream_connections;
        let mut audio = self
            .setup_request(&self.session_uri, descriptor(layout))
            .await?;
        if SETUP_SHAPE_REJECTED.contains(&audio.status) {
            layout = !layout;
            audio = self
                .setup_request(&self.session_uri, descriptor(layout))
                .await?;
        }
        let audio_at = self.state.clock.now();
        if audio.status != 200 {
            if media_first
                && policy.timing == Timing::Ptp
                && SETUP_SHAPE_REJECTED.contains(&audio.status)
            {
                return Err(self.ptp_unavailable(&format!("status {}", audio.status)));
            }
            return Err(self.refused(audio.status).into());
        }
        self.accepted.set(true);
        let audio_res = plist::parse_dict(&audio.body);
        if media_first {
            record_pending = audio_res.as_ref().and_then(|r| r.bool("skipRecord")) != Some(true);
            self.after_session_setup(audio_res.as_ref(), &audio.headers, audio_at)
                .await?;
            display = self.fetch_display().await?;
        } else {
            self.observe_events(audio_res.as_ref());
            self.probe_timing(audio_res.as_ref());
        }
        let mut sound = None;
        let screen = self.screen_formats.get();
        if self.audio && screen.is_some_and(|m| m != 0 && m & u64::from(AUDIO_FORMAT_ALAC) == 0) {
            tracing::info!(
                "the receiver takes no ALAC sound (screen formats {:#x}): mirroring without sound",
                screen.unwrap_or(0)
            );
        } else if self.audio {
            let security = match (audio_key, ekey) {
                (Some(key), _) => Security::Chacha(key),
                (None, Some(_)) => Security::Aes {
                    key: stream_key,
                    iv: eiv,
                },
                (None, None) => Security::None,
            };
            sound = self.open_audio(stream_of(audio_res.as_ref(), 96.0), security)?;
        }
        let format = mirror_format(self.want, display);
        let shown = display.map_or("unknown".to_owned(), |d| {
            format!("{}x{}@{}", d.width, d.height, d.fps)
        });
        tracing::info!(
            "display {shown}; sending {}x{}@{} ({}, {})",
            format.width,
            format.height,
            format.fps,
            policy.timing.name(),
            if policy.core_utils {
                "ChaCha20"
            } else {
                "AES-CTR"
            }
        );

        // The picture stream.
        let video_id = stream_id(random);
        let timestamps = ["SubSu", "BePxT", "AfPxT", "BefEn", "EmEnc"]
            .iter()
            .map(|name| Value::Dict(Dict::new().with("name", *name)))
            .collect::<Vec<_>>();
        let mut video = Dict::new()
            .with("type", 110)
            .with("streamConnectionID", Value::Integer(video_id.into()))
            .with("latencyMs", VIDEO_LEAD_MS as i32)
            .with("shiv", eiv.to_vec())
            .with("timestampInfo", timestamps);
        // On a plain control connection a FairPlay receiver gets the key from the ekey only.
        if policy.encrypted || ekey.is_none() {
            video.insert("shk", stream_key.to_vec());
        }
        let uri = format!("rtsp://{}:{}/{video_id}", self.host, self.port);
        let body = Dict::new().with("streams", vec![Value::Dict(video)]);
        let video_res = self.setup_request(&uri, body).await?;
        if video_res.status != 200 {
            return Err(self.refused(video_res.status).into());
        }
        let video_dict = plist::parse_dict(&video_res.body);
        self.observe_events(video_dict.as_ref());
        self.probe_timing(video_dict.as_ref());
        if self.events.borrow().is_none()
            && let Some(port) = self.event_port.get()
        {
            self.open_events(port).await?;
        }
        let data_port =
            stream_of(video_dict.as_ref(), 110.0).and_then(|s| port_of(s.num("dataPort")));
        let Some(data_port) = data_port else {
            let text = format!("{} did not open a screen mirroring port.", self.name);
            return Err(error(ErrorCode::Rejected, text).into());
        };
        let data = self.connect_data(data_port).await?;

        if record_pending {
            let status = self.record().await?;
            if status != 200 {
                return Err(self.refused(status).into());
            }
        }

        let cipher = match &self.secret {
            Some(secret) if policy.core_utils => PictureCipher::chacha(secret, video_id),
            _ => PictureCipher::aes(&stream_key, video_id),
        }
        .map_err(crypto_failed)?;
        let (key_tx, key_rx) = mpsc::channel(4);
        let (lost_tx, lost_rx) = oneshot::channel();
        let state = self.state.clone();
        let video =
            stream::start(data, cipher, format, state, key_tx, lost_tx).map_err(port_error)?;
        let (events_tx, events_rx) = events();
        self.watch(key_rx, lost_rx, events_tx);
        self.start_feedback();
        let me = self
            .rc()
            .ok_or_else(|| error(ErrorCode::Cancelled, "Cancelled."))?;
        Ok(MirrorLink {
            format,
            video,
            sound,
            sink: Rc::new(Sink(me)),
            events: events_rx,
        })
    }

    async fn fp_setup(&self, body: Vec<u8>) -> Result<WireResponse, FarscreenError> {
        let body = Body::Bytes(body, "application/octet-stream");
        let headers = [("X-Apple-ET", ENCRYPTION_TYPE)];
        self.rtsp("POST", "/fp-setup", body, &headers, None).await
    }

    async fn setup_request(&self, uri: &str, body: Dict) -> Result<WireResponse, FarscreenError> {
        self.rtsp("SETUP", uri, Body::Plist(body), &[], None).await
    }

    fn open_audio(
        &self,
        stream: Option<&Dict>,
        security: Security,
    ) -> Result<Option<farscreen_core::PcmTarget>, MirrorError> {
        let connections = stream.and_then(|s| s.dict("streamConnections"));
        let connection_port = |kind: &str| {
            connections
                .and_then(|c| c.dict(kind))
                .and_then(|c| c.num("streamConnectionKeyPort"))
                .filter(|p| *p != 0.0)
        };
        let data_port = connection_port("streamConnectionTypeRTP")
            .or_else(|| stream.and_then(|s| s.num("dataPort")));
        let control_port = connection_port("streamConnectionTypeRTCP")
            .or_else(|| stream.and_then(|s| s.num("controlPort")));
        let (Some(data_port), Some(control_port)) = (port_of(data_port), port_of(control_port))
        else {
            tracing::info!("the receiver opened no sound ports: mirroring without sound");
            return Ok(None);
        };
        let Some(control) = self.audio_control.borrow_mut().take() else {
            return Ok(None);
        };
        let local = self.control.local_address();
        let data = std::net::UdpSocket::bind((local, 0)).map_err(port_error)?;
        let kind = security.name();
        let setup = AudioSetup {
            data,
            control,
            data_to: SocketAddr::new(self.ip, data_port),
            control_to: SocketAddr::new(self.ip, control_port),
            security,
            latency_frames: AUDIO_LATENCY_FRAMES,
        };
        let target = audio::start(setup, self.state.clone()).map_err(port_error)?;
        self.state.sound.store(true, Relaxed);
        tracing::debug!("sound: ALAC 44.1 kHz to ports {data_port}/{control_port} ({kind})");
        Ok(Some(target))
    }

    /// The answer that created the session: timing, event channel, PTP clock.
    async fn after_session_setup(
        &self,
        res: Option<&Dict>,
        headers: &BTreeMap<String, String>,
        received: f64,
    ) -> Result<(), MirrorError> {
        self.probe_timing(res);
        self.observe_events(res);
        if self.events.borrow().is_none()
            && let Some(port) = self.event_port.get()
        {
            self.open_events(port).await?;
        }
        if self.policy.timing != Timing::Ptp {
            return Ok(());
        }
        let clock = &self.state.clock;
        let id = clock_id(
            res.and_then(|r| r.dict("timingPeerInfo"))
                .and_then(|p| p.get("ClockID")),
        );
        clock.configure(id, headers, received);
        if clock.ready() {
            return Ok(());
        }
        let wait = res.and_then(|r| r.bool("asyncPTPClockConfig")) == Some(true);
        if wait && self.events.borrow().is_some() {
            let (tx, rx) = oneshot::channel();
            self.timeline_waiters.borrow_mut().push(tx);
            if tokio::time::timeout(ASYNC_CLOCK_WAIT, rx).await.is_err() {
                return Err(self.ptp_unavailable("no clock announced"));
            }
            // The event carries no time: anchor with a /feedback answer.
            let fb = self
                .rtsp("POST", "/feedback", Body::None, &[], None)
                .await?;
            clock.reanchor(&fb.headers, clock.now(), true);
            if clock.ready() {
                return Ok(());
            }
        }
        let reason = if id.is_none() {
            "no ClockID"
        } else {
            "no timing headers"
        };
        Err(self.ptp_unavailable(reason))
    }

    fn observe_events(&self, res: Option<&Dict>) {
        let port = port_of(res.and_then(|r| r.num("eventPort")));
        if port.is_some() && self.events.borrow().is_none() {
            self.event_port.set(port);
        }
    }

    /// Receivers that tell their own timing port expect us to start the exchange.
    fn probe_timing(&self, res: Option<&Dict>) {
        let Some(port) = port_of(res.and_then(|r| r.num("timingPort"))) else {
            return;
        };
        let Some(socket) = self.timing.borrow().clone() else {
            return;
        };
        if self.probed.replace(true) {
            return;
        }
        let (to, state) = (SocketAddr::new(self.ip, port), self.state.clone());
        let task = spawn_scoped("airplay mirror timing probe", async move {
            for i in 0..3u16 {
                if i > 0 {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                let mut request = [0u8; 32];
                request[0] = 0x80;
                request[1] = 0xd2;
                request[2..4].copy_from_slice(&(i + 1).to_be_bytes());
                let (seconds, fraction) = ntp_time(state.clock.now_since_1970());
                request[24..28].copy_from_slice(&seconds.to_be_bytes());
                request[28..32].copy_from_slice(&fraction.to_be_bytes());
                let _ = socket.send_to(&request, to).await;
            }
            Ok(())
        });
        self.tasks.borrow_mut().push(task);
    }

    /// NTP: answers the receiver's timing requests from the clock that stamps the pictures.
    async fn start_timing(&self, local: IpAddr) -> Result<u16, FarscreenError> {
        let socket = UdpSocket::bind((local, 0)).await.map_err(port_error)?;
        let port = socket.local_addr().map_err(port_error)?.port();
        let socket = Rc::new(socket);
        *self.timing.borrow_mut() = Some(socket.clone());
        let state = self.state.clone();
        let task = spawn_scoped("airplay mirror timing", async move {
            let mut buf = [0u8; 128];
            loop {
                let (n, from) = match socket.recv_from(&mut buf).await {
                    Ok(got) => got,
                    // Windows reports an ICMP answer to an earlier packet, or a datagram larger
                    // than the buffer, here; the socket works on.
                    Err(e)
                        if e.kind() == std::io::ErrorKind::ConnectionReset
                            || e.raw_os_error() == Some(WSAEMSGSIZE) =>
                    {
                        continue;
                    }
                    Err(_) => break,
                };
                // Requests only: answering a reply (0xd3) would start an endless ping-pong.
                if n < 32 || buf[1] != 0xd2 || state.is_ended() {
                    continue;
                }
                if let Some(reply) = timing_reply(&buf[..n], state.clock.now_since_1970()) {
                    state.timing_requests.fetch_add(1, Relaxed);
                    let _ = socket.send_to(&reply, from).await;
                }
            }
            Ok(())
        });
        self.tasks.borrow_mut().push(task);
        Ok(port)
    }

    async fn open_events(&self, port: u16) -> Result<(), MirrorError> {
        let mut attempt = 0;
        let wire = loop {
            let limit = Duration::from_secs(3);
            match Wire::connect(&self.ip.to_string(), port, &self.name, limit).await {
                Ok(wire) => break wire,
                // Some receivers open the port a moment after they answered SETUP.
                Err(e) if attempt >= 4 || self.ended.get() => return Err(e.into()),
                Err(_) => {
                    attempt += 1;
                    tokio::time::sleep(Duration::from_millis(300)).await;
                }
            }
        };
        if self.ended.get() {
            wire.close("cancelled");
            return Err(error(ErrorCode::Cancelled, "Cancelled.").into());
        }
        if self.policy.encrypted
            && let Some(secret) = &self.secret
        {
            let (out, inn) = event_keys(secret)?;
            wire.enable_encryption(out, inn);
        }
        let me = self.me.clone();
        wire.set_on_request(Rc::new(move |request| {
            if let Some(session) = me.upgrade() {
                session.on_event(request);
            }
            WireReply::default()
        }));
        let (me, closed) = (self.me.clone(), wire.closed());
        let watch = spawn_scoped("airplay mirror events", async move {
            let reason = closed.await;
            if me.upgrade().is_some_and(|s| !s.ended.get()) {
                tracing::debug!("event channel closed: {reason}");
            }
            Ok(())
        });
        self.tasks.borrow_mut().push(watch);
        *self.events.borrow_mut() = Some(wire);
        Ok(())
    }

    fn on_event(&self, request: &WireRequest) {
        if request.method != "POST" || !request.uri.starts_with("/command") {
            return;
        }
        let Some(command) = plist::parse_dict(&request.body) else {
            return;
        };
        if command.str("type") != Some("updateTimingPeerInfo") {
            return;
        }
        let Some(id) = clock_id(command.dict("value").and_then(|v| v.get("ClockID"))) else {
            return;
        };
        self.state.clock.set_timeline(id);
        for waiter in self.timeline_waiters.borrow_mut().drain(..) {
            let _ = waiter.send(());
        }
    }

    async fn fetch_display(&self) -> Result<Option<DisplayInfo>, MirrorError> {
        match self.rtsp("GET", "/info", Body::None, &[], None).await {
            Ok(res) if res.status == 200 => {
                let info = plist::parse_dict(&res.body);
                self.note_formats(info.as_ref());
                Ok(display_of(info.as_ref()))
            }
            Ok(_) => Ok(None),
            Err(e) if self.control.is_closed() => Err(e.into()),
            Err(_) => Ok(None),
        }
    }

    fn note_formats(&self, info: Option<&Dict>) {
        let mask = info
            .and_then(|i| i.dict("supportedFormats"))
            .and_then(|f| f.num("screenStream"));
        if let Some(mask) = mask.filter(|m| *m >= 0.0) {
            self.screen_formats.set(Some(mask as u64));
        }
    }

    async fn record(&self) -> Result<u16, FarscreenError> {
        let headers = [
            ("Session", self.session_uuid.as_str()),
            ("Range", "npt=0-"),
            ("RTP-Info", "seq=0;rtptime=0"),
        ];
        let res = self
            .rtsp("RECORD", &self.session_uri, Body::None, &headers, None)
            .await?;
        Ok(res.status)
    }

    async fn connect_data(&self, port: u16) -> Result<std::net::TcpStream, FarscreenError> {
        let refused = || {
            let text = format!(
                "{} did not accept the screen mirroring connection.",
                self.name
            );
            error(ErrorCode::Unreachable, text)
        };
        let connect = tokio::net::TcpStream::connect((self.ip, port));
        match tokio::time::timeout(self.timeout, connect).await {
            Ok(Ok(stream)) => stream.into_std().map_err(|e| refused().with_source(e)),
            Ok(Err(e)) => Err(refused().with_source(e)),
            Err(_) => Err(refused()),
        }
    }

    // ---- running ------------------------------------------------------------------------------

    /// Passes key frame requests of the media threads on, at most every 500 ms, and turns the
    /// loss of the data connection into `on_lost`.
    fn watch(
        &self,
        mut keys: mpsc::Receiver<()>,
        lost: oneshot::Receiver<Lost>,
        events: EventSender<MirrorEvent>,
    ) {
        let (me, name) = (self.me.clone(), self.name.clone());
        let task = spawn_scoped("airplay mirror watch", async move {
            let mut last: Option<Instant> = None;
            let mut lost = Some(lost);
            loop {
                let waiting = async {
                    match lost.as_mut() {
                        Some(lost) => lost.await.ok(),
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    key = keys.recv() => {
                        if key.is_none() && lost.is_none() {
                            break;
                        }
                        if key.is_some() && last.is_none_or(|t| t.elapsed() >= KEY_FRAME_REQUEST) {
                            last = Some(Instant::now());
                            events.send(MirrorEvent::KeyFrameWanted);
                        }
                    }
                    gone = waiting => {
                        lost = None;
                        let Some(gone) = gone else { continue };
                        let reason = if gone.by_receiver {
                            format!("{name} stopped screen mirroring.")
                        } else {
                            format!("screen mirroring connection failed: {}", gone.detail)
                        };
                        if let Some(session) = me.upgrade() {
                            session.lost(gone.by_receiver, reason);
                        }
                        break;
                    }
                }
            }
            Ok(())
        });
        self.tasks.borrow_mut().push(task);
    }

    /// POST /feedback now and every two seconds; it also refines the PTP clock.
    fn start_feedback(&self) {
        let me = self.me.clone();
        let task = spawn_scoped("airplay mirror feedback", async move {
            let mut failures = 0;
            loop {
                let Some(session) = me.upgrade() else { break };
                if session.ended.get() {
                    break;
                }
                let outcome = session
                    .rtsp("POST", "/feedback", Body::None, &[], None)
                    .await;
                match outcome {
                    Ok(res) if res.status == 200 => {
                        let clock = &session.state.clock;
                        clock.reanchor(&res.headers, clock.now(), false);
                        failures = 0;
                    }
                    outcome => {
                        if session.ended.get() {
                            break;
                        }
                        let why = match outcome {
                            Ok(res) => format!("status {}", res.status),
                            Err(e) => e.message,
                        };
                        tracing::debug!("feedback failed: {why}");
                        failures += 1;
                        if failures >= MAX_FEEDBACK_FAILURES {
                            let reason = format!("{} stopped answering.", session.name);
                            session.lost(false, reason);
                            break;
                        }
                    }
                }
                drop(session);
                tokio::time::sleep(FEEDBACK_EVERY).await;
            }
            Ok(())
        });
        self.tasks.borrow_mut().push(task);
    }

    // ---- teardown -----------------------------------------------------------------------------

    /// The session ended by itself.
    fn lost(&self, by_receiver: bool, reason: String) {
        if self.ended.get() || self.closing.replace(true) {
            return;
        }
        tracing::info!("screen mirroring ended: {reason}");
        self.state.end();
        if let Some(session) = self.rc() {
            spawn_logged("airplay mirror end", async move {
                session.shutdown(false).await;
                Ok(())
            });
        }
        (self.on_lost)(by_receiver, reason);
    }

    /// Ends mirroring on the receiver. Never fails, can be called again.
    async fn close(&self) {
        if self.closing.replace(true) || self.ended.get() {
            return;
        }
        self.shutdown(self.accepted.get()).await;
    }

    async fn shutdown(&self, teardown: bool) {
        if self.ended.replace(true) {
            return;
        }
        // Writers take nothing more and losses are no longer reported; the data connection stays
        // open until the receiver has the TEARDOWN.
        self.state.end();
        self.timeline_waiters.borrow_mut().clear();
        let tasks = std::mem::take(&mut *self.tasks.borrow_mut());
        if teardown && !self.control.is_closed() {
            let limit = Some(TEARDOWN_LIMIT);
            let _ = self
                .rtsp("TEARDOWN", &self.session_uri, Body::None, &[], limit)
                .await;
        }
        self.state.stop();
        drop(tasks);
        let events = self.events.borrow_mut().take();
        if let Some(events) = events {
            events.close("closed");
        }
        self.timing.borrow_mut().take();
        self.audio_control.borrow_mut().take();
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // Without a close: the threads let go of their sockets, which cuts the stream.
        self.state.stop();
    }
}

/// Ends the session with a TEARDOWN; the control connection stays.
struct Sink(Rc<Session>);

impl MediaSink for Sink {
    fn close(&self) -> Task<()> {
        let session = self.0.clone();
        Box::pin(async move { session.close().await })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sound_latency_matches_the_picture_lead() {
        assert_eq!(AUDIO_LATENCY_FRAMES, 6615);
        assert_eq!(clock_id(Some(&Value::Integer(-1))), Some(u64::MAX));
        assert_eq!(clock_id(Some(&Value::Real(5.0))), Some(5));
        assert_eq!(clock_id(Some(&Value::Real(5.5))), None);
        assert_eq!(port_of(Some(70000.0)), None);
        assert_eq!(port_of(Some(7000.0)), Some(7000));
    }
}
