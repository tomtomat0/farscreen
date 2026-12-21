//! The AirPlay driver: one receiver per device, merged from `_airplay._tcp` and `_raop._tcp`; a
//! probe by address; what each receiver takes; connecting and pairing.

use crate::ap2::SenderInfo;
use crate::connection::{AirplayConnection, Conn, ConnContext, Timings};
use crate::mirroring;
use crate::pairing::{
    Pairing, SetupStart, hap_setup_finish, hap_setup_start, legacy_pair_setup, pin_start,
};
use crate::plist::{self, Dict, Value};
use crate::profile::{
    AuthMode, Txt, can_mirror, normalize_device_id, profile_of, receiver_auth, txt_json,
};
use crate::util::{error, hex};
use crate::wire::{RequestOptions, Wire};
use farscreen_core::{
    BaseDeps, ConnectionEvent, ConvertAudio, ConvertContainer, ConvertTarget, Lease, LiveContainer,
    LiveFormat, LiveLimits, MdnsService, MediaSupport, Opened, PairingFlow, RaopClient, RaopNeeds,
    ReceiverConnection, ReceiverDraft, ReceiverDriver, Result, StoredCredential, Task, WallClock,
    Want, events, spawn_scoped,
};
use farscreen_crypto::{Random, hash::sha1, system_random};
use farscreen_model::{
    ErrorCode, LatencyClass, MediaItem, MediaKind, Receiver, ReceiverAuth, ReceiverCapabilities,
    ReceiverFamily, ReceiverKind,
};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::{Rc, Weak};
use std::time::Duration;

/// The mDNS type of AirPlay video receivers.
pub const AIRPLAY_TYPE: &str = "_airplay._tcp.local";
/// The mDNS type of AirPlay sound receivers.
pub const RAOP_TYPE: &str = "_raop._tcp.local";
const TYPES: &[&str] = &[AIRPLAY_TYPE, RAOP_TYPE];
const PAIRING_IDLE: Duration = Duration::from_secs(3 * 60);
/// After a failed mirroring attempt, offer HLS for this long.
const MIRROR_RETRY_MS: u64 = 30 * 60_000;
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
const PROBE_UA: &str = "AirPlay/550.10";
const SENDER_ID_KEY: &str = "airplay.senderId";

const MP4_MIMES: &[&str] = &["video/mp4", "video/quicktime", "video/x-m4v", "video/m4v"];
const VIDEO_CODECS: &[&str] = &["h264", "hevc"];
const VIDEO_AUDIO: &[&str] = &["aac", "mp3", "ac3", "eac3", "alac"];
const AUDIO_MIMES: &[&str] = &[
    "audio/mpeg",
    "audio/mp3",
    "audio/mp4",
    "audio/x-m4a",
    "audio/m4a",
    "audio/aac",
    "audio/wav",
    "audio/x-wav",
    "audio/aiff",
    "audio/x-aiff",
];
const AUDIO_CODECS: &[&str] = &["aac", "mp3", "alac", "pcm_s16le", "pcm_s16be", "pcm_s24le"];

/// What the driver is made with.
#[derive(Clone)]
pub struct AirplayDeps {
    pub base: BaseDeps,
    pub raop: Rc<dyn RaopClient>,
}

/// Settings that tests change.
#[derive(Clone, Copy)]
pub struct AirplayOptions {
    pub timings: Timings,
    /// Port tried by `probe` (7000 on real devices).
    pub probe_port: u16,
    /// Offer screen mirroring. Off until package 12 brings it (see [`mirroring::AVAILABLE`]).
    pub mirroring: bool,
    pub random: Random,
}

impl Default for AirplayOptions {
    fn default() -> Self {
        Self {
            timings: Timings::default(),
            probe_port: 7000,
            mirroring: mirroring::AVAILABLE,
            random: system_random,
        }
    }
}

/// core's `ReceiverDriver` for AirPlay.
pub struct AirplayDriver {
    deps: AirplayDeps,
    options: AirplayOptions,
    /// Receiver id to when mirroring last failed there.
    mirror_failed: Rc<RefCell<BTreeMap<String, u64>>>,
    /// Connections of pairings that wait for a code, closed by `dispose`.
    flows: Rc<RefCell<Vec<Weak<Wire>>>>,
}

fn fallback_id(host: &str, name: &str) -> String {
    let digest = sha1(&[host.as_bytes(), b"\n", name.as_bytes()]);
    hex(&digest[..6]).to_uppercase()
}

/// `AABBCCDDEEFF@Name` of a RAOP instance: the device id, if any, and the name.
fn raop_parts(instance: &str) -> (Option<String>, String) {
    match instance.find('@') {
        Some(at) if at > 0 => {
            let name = &instance[at + 1..];
            let name = if name.is_empty() { instance } else { name };
            (normalize_device_id(Some(&instance[..at])), name.to_owned())
        }
        _ => (None, instance.to_owned()),
    }
}

fn starts_with_any(model: &str, prefixes: &[&str]) -> bool {
    let lower = model.to_ascii_lowercase();
    prefixes
        .iter()
        .any(|p| lower.starts_with(&p.to_ascii_lowercase()))
}

fn is_kodi(model: &str) -> bool {
    starts_with_any(model, &["Xbmc", "Kodi"])
}

fn kind_of(model: &str, video: bool) -> ReceiverKind {
    if starts_with_any(model, &["AppleTV"]) {
        ReceiverKind::Tv
    } else if starts_with_any(model, &["AudioAccessory"]) {
        ReceiverKind::Speaker
    } else if is_kodi(model) {
        ReceiverKind::Computer
    } else if video {
        ReceiverKind::Tv
    } else {
        ReceiverKind::Speaker
    }
}

/// Builds a receiver from merged advertisement data. `mirroring`: screen mirroring is offered.
pub fn build_draft(
    raop: &dyn RaopClient,
    mirroring: bool,
    id: String,
    name: String,
    host: String,
    meta: Txt,
) -> ReceiverDraft {
    let p = profile_of(&meta);
    let mirror = mirroring && can_mirror(&p);
    let audio = p.raop.as_ref().map(|r| raop.can_stream(&r.txt));
    let audio_ok = matches!(&audio, Some(Ok(())) | Some(Err((RaopNeeds::Password, _))));
    let video = p.video_v1 || p.video_v2;
    let airplay_port = meta
        .get("airplayPort")
        .and_then(|v| v.parse::<u16>().ok())
        .unwrap_or(0);
    let mut auth = receiver_auth(p.auth);
    let mut note = p.excluded.clone();
    if !p.has_airplay && p.excluded.is_none() {
        if let Some(Err((needs, reason))) = audio {
            if needs == RaopNeeds::Password {
                auth = ReceiverAuth::Password;
            } else {
                auth = ReceiverAuth::Unsupported;
                note = Some(reason);
            }
        }
    } else if video && note.is_none() && !mirror {
        note = Some(
            "Screen mirroring reaches this device as a video stream a few seconds behind.".into(),
        );
    }
    let capabilities = ReceiverCapabilities {
        live_video: (video && p.hls) || mirror,
        live_audio: (video && p.hls) || audio_ok,
        media_video: video,
        media_audio: video || audio_ok,
        images: p.photo,
        volume: (!p.has_airplay && audio_ok) || is_kodi(&p.model),
        live_latency: if mirror {
            LatencyClass::Realtime
        } else {
            LatencyClass::Seconds
        },
        subtitles: Some(false),
    };
    let port = match airplay_port {
        0 => p.raop.as_ref().map_or(7000, |r| r.port),
        port => port,
    };
    ReceiverDraft {
        id,
        family: ReceiverFamily::Airplay,
        name,
        kind: kind_of(&p.model, video || mirror),
        model: Some(p.model.clone()).filter(|m| !m.is_empty()),
        manufacturer: starts_with_any(&p.model, &["AppleTV", "AudioAccessory", "AirPort"])
            .then(|| "Apple".to_owned()),
        host,
        port,
        capabilities,
        auth,
        note,
        meta,
    }
}

/// The TXT record that an `/info` or `/server-info` answer stands for.
pub fn info_to_txt(info: &Dict) -> Txt {
    let mut txt = Txt::new();
    if let Some(id) = info.str("deviceID").or_else(|| info.str("deviceid")) {
        txt.insert("deviceid".into(), id.to_owned());
    }
    let features = match info.get("features") {
        Some(Value::Integer(n)) => Some(*n as u64),
        Some(Value::Real(r)) if r.is_finite() => Some(r.trunc() as i128 as u64),
        _ => None,
    };
    if let Some(f) = features {
        let text = format!("0x{:X},0x{:X}", f & 0xffff_ffff, f >> 32);
        txt.insert("features".into(), text);
    }
    if let Some(flags) = info.num("statusFlags") {
        txt.insert("flags".into(), format!("0x{:x}", flags as i64 as u32));
    }
    if let Some(model) = info.str("model").filter(|m| !m.is_empty()) {
        txt.insert("model".into(), model.to_owned());
    }
    let version = info.str("sourceVersion").or_else(|| info.str("srcvers"));
    if let Some(version) = version.filter(|v| !v.is_empty()) {
        txt.insert("srcvers".into(), version.to_owned());
    }
    if let Some(pk) = info.data("pk") {
        txt.insert("pk".into(), hex(pk));
    }
    txt
}

impl AirplayDriver {
    /// With the defaults of real devices.
    pub fn new(deps: AirplayDeps) -> Rc<Self> {
        Self::with_options(deps, AirplayOptions::default())
    }

    /// With other timings, probe port or randomness.
    pub fn with_options(deps: AirplayDeps, options: AirplayOptions) -> Rc<Self> {
        Rc::new(Self {
            deps,
            options,
            mirror_failed: Rc::default(),
            flows: Rc::default(),
        })
    }

    fn mirror_ok(&self, receiver: &Receiver) -> bool {
        let now = self.deps.base.clock.now_ms();
        let mut failed = self.mirror_failed.borrow_mut();
        match failed.get(&receiver.id) {
            Some(at) if now.saturating_sub(*at) < MIRROR_RETRY_MS => false,
            Some(_) => {
                failed.remove(&receiver.id);
                true
            }
            None => true,
        }
    }

    /// Our pseudo MAC address, made once per installation, and the device name.
    pub fn sender_info(&self) -> SenderInfo {
        let store = &self.deps.base.store;
        let valid = |id: &str| {
            let parts: Vec<&str> = id.split(':').collect();
            parts.len() == 6
                && parts.iter().all(|p| {
                    p.len() == 2
                        && p.bytes()
                            .all(|b| b.is_ascii_digit() || (b'A'..=b'F').contains(&b))
                })
        };
        let stored = store
            .value(SENDER_ID_KEY)
            .and_then(|v| v.as_str().map(str::to_owned));
        let device_id = match stored.filter(|id| valid(id)) {
            Some(id) => id,
            None => {
                let mut b = [0u8; 6];
                (self.options.random)(&mut b);
                // Locally administered, unicast.
                b[0] = (b[0] & 0xfe) | 0x02;
                let id: Vec<String> = b.iter().map(|x| format!("{x:02X}")).collect();
                let id = id.join(":");
                store.set_value(SENDER_ID_KEY, Some(id.clone().into()));
                id
            }
        };
        SenderInfo {
            device_id,
            name: self.deps.base.device_name(),
        }
    }

    fn draft_of(
        &self,
        service: &MdnsService,
        existing: Option<&Receiver>,
    ) -> Option<ReceiverDraft> {
        let host = service
            .addresses
            .iter()
            .find(|a| a.is_ipv4())
            .or_else(|| service.addresses.first())?
            .to_string();
        if service.port == 0 {
            return None;
        }
        let prior = existing.filter(|r| r.family == ReceiverFamily::Airplay);
        let mut meta = prior.map(|r| r.meta.clone()).unwrap_or_default();
        let (mac, name) = if service.kind == RAOP_TYPE {
            let (mac, name) = raop_parts(&service.name);
            meta.insert("raopPort".into(), service.port.to_string());
            meta.insert("raopTxt".into(), txt_json(&service.txt));
            let prior_airplay = prior.filter(|r| {
                r.meta
                    .get("airplayPort")
                    .and_then(|v| v.parse::<u16>().ok())
                    .unwrap_or(0)
                    > 0
            });
            (mac, prior_airplay.map_or(name, |r| r.name.clone()))
        } else {
            meta.insert("airplayPort".into(), service.port.to_string());
            meta.insert("airplayTxt".into(), txt_json(&service.txt));
            let mac = normalize_device_id(service.txt.get("deviceid").map(String::as_str));
            (mac, service.name.clone())
        };
        let device_id = mac
            .or_else(|| prior.and_then(|r| r.meta.get("deviceId").cloned()))
            .unwrap_or_else(|| fallback_id(&host, &name));
        meta.insert("deviceId".into(), device_id.clone());
        Some(build_draft(
            &*self.deps.raop,
            self.options.mirroring,
            format!("airplay:{device_id}"),
            name,
            host,
            meta,
        ))
    }
}

async fn probe_at(
    raop: Rc<dyn RaopClient>,
    mirroring: bool,
    host: String,
    port: u16,
) -> Result<Vec<ReceiverDraft>> {
    let wire = Wire::connect(&host, port, &host, PROBE_TIMEOUT).await?;
    let ask = |method: &'static str, path: &'static str, rtsp: bool| {
        let wire = wire.clone();
        async move {
            let headers = [("User-Agent", PROBE_UA)];
            let options = if rtsp {
                RequestOptions::rtsp(&headers)
            } else {
                RequestOptions::http(&headers)
            };
            let res = wire
                .request(method, path, options.timeout(PROBE_TIMEOUT).no_digest())
                .await
                .ok()?;
            if res.status != 200 {
                return None;
            }
            plist::parse_dict(&res.body)
        }
    };
    let mut info = ask("GET", "/info", true).await;
    let mut legacy = false;
    if info.as_ref().is_none_or(|i| i.get("features").is_none()) && !wire.is_closed() {
        info = ask("GET", "/server-info", false).await;
        legacy = true;
    }
    wire.close("probe done");
    let Some(info) = info else {
        return Ok(Vec::new());
    };
    let mut txt = info_to_txt(&info);
    if legacy && let Some(features) = txt.get_mut("features") {
        // /server-info carries only the low 32 bits.
        let low = features.split(',').next().unwrap_or_default().to_owned();
        *features = low;
    }
    if !txt.contains_key("features") {
        return Ok(Vec::new());
    }
    let name = match info.str("name") {
        Some(name) if !name.is_empty() => name.to_owned(),
        _ => format!("AirPlay device at {host}"),
    };
    let device_id = normalize_device_id(txt.get("deviceid").map(String::as_str))
        .unwrap_or_else(|| fallback_id(&host, &name));
    let meta = Txt::from([
        ("deviceId".to_owned(), device_id.clone()),
        ("airplayPort".to_owned(), port.to_string()),
        ("airplayTxt".to_owned(), txt_json(&txt)),
    ]);
    let id = format!("airplay:{device_id}");
    Ok(vec![build_draft(&*raop, mirroring, id, name, host, meta)])
}

impl ReceiverDriver for AirplayDriver {
    fn family(&self) -> ReceiverFamily {
        ReceiverFamily::Airplay
    }

    fn mdns_types(&self) -> &'static [&'static str] {
        TYPES
    }

    fn draft_from_mdns(
        &self,
        service: &MdnsService,
        existing: Option<&Receiver>,
    ) -> Option<ReceiverDraft> {
        if service.kind != AIRPLAY_TYPE && service.kind != RAOP_TYPE {
            return None;
        }
        self.draft_of(service, existing)
    }

    fn id_from_mdns(&self, kind: &str, name: &str) -> Option<String> {
        if kind != RAOP_TYPE {
            return None;
        }
        raop_parts(name).0.map(|mac| format!("airplay:{mac}"))
    }

    /// `GET /info` over RTSP, then `/server-info` for receivers older than AirPlay 2. Anything
    /// that does not answer like AirPlay is not one: an empty list, never an error.
    fn probe(&self, host: String) -> Task<Result<Vec<ReceiverDraft>>> {
        let (raop, port) = (self.deps.raop.clone(), self.options.probe_port);
        let mirroring = self.options.mirroring;
        Box::pin(async move {
            match probe_at(raop, mirroring, host, port).await {
                Ok(found) => Ok(found),
                Err(e) => {
                    tracing::debug!("AirPlay probe: {}", e.message);
                    Ok(Vec::new())
                }
            }
        })
    }

    fn live_formats(&self, receiver: &Receiver, want: Want) -> Vec<LiveFormat> {
        let p = profile_of(&receiver.meta);
        if p.excluded.is_some() {
            return Vec::new();
        }
        let video = (p.video_v1 || p.video_v2) && p.hls;
        let audio = p.raop.as_ref().is_some_and(|r| {
            matches!(
                self.deps.raop.can_stream(&r.txt),
                Ok(()) | Err((RaopNeeds::Password, _))
            )
        });
        let mut out = Vec::new();
        if want.video {
            // Real-time mirroring first (with the computer's sound as ALAC), the HLS copy as the fallback.
            if self.options.mirroring && can_mirror(&p) && self.mirror_ok(receiver) {
                out.push(LiveFormat::AirplayMirror { audio: want.audio });
            }
            if video {
                for segments in [LiveContainer::MpegTs, LiveContainer::Mp4] {
                    out.push(LiveFormat::Hls {
                        segments,
                        video: true,
                        audio: want.audio,
                    });
                }
            }
            return out;
        }
        if !want.audio {
            return out;
        }
        // AirPlay sound is a real-time sink: 44.1 kHz PCM in packets of 352 frames.
        if audio {
            out.push(LiveFormat::Pcm {
                sample_rate: 44_100,
                block_frames: 352,
            });
        }
        if video {
            out.push(LiveFormat::Hls {
                segments: LiveContainer::MpegTs,
                video: false,
                audio: true,
            });
        }
        out
    }

    fn live_limits(&self, _receiver: &Receiver) -> Option<LiveLimits> {
        Some(LiveLimits {
            max_width: 1920,
            max_height: 1080,
            max_fps: 30,
            max_video_kbps: 8000,
        })
    }

    fn media_support(&self, receiver: &Receiver, item: &MediaItem) -> MediaSupport {
        let p = profile_of(&receiver.meta);
        let c = &receiver.capabilities;
        let name = &receiver.name;
        let unsupported = |reason: String| MediaSupport::Unsupported { reason };
        if let Some(reason) = p.excluded {
            return unsupported(reason);
        }
        let mime = item
            .mime
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        let known = |list: &[&str], codec: &Option<String>| {
            codec.as_deref().is_none_or(|c| list.contains(&c))
        };
        if item.kind == MediaKind::Image {
            if !c.images {
                return unsupported(format!("{name} cannot show pictures."));
            }
            if mime == "image/jpeg" {
                return MediaSupport::Direct { mime };
            }
            return unsupported(format!("{name} can only show JPEG pictures."));
        }
        if !c.media_video {
            if !c.media_audio {
                return unsupported(format!("{name} cannot play sound files."));
            }
            // A speaker is a live sink: the file is played on this computer and its sound sent live.
            return MediaSupport::Live {
                reason: format!(
                    "{name} takes sound only live, so the file is played on this computer and its sound sent as it plays."
                ),
            };
        }
        if item.kind == MediaKind::Video {
            let video_ok = known(VIDEO_CODECS, &item.video_codec);
            let audio_ok = known(VIDEO_AUDIO, &item.audio_codec);
            if MP4_MIMES.contains(&mime.as_str()) && video_ok && audio_ok {
                return MediaSupport::Direct { mime };
            }
            let surround = item.audio_channels.unwrap_or(2) > 2;
            return MediaSupport::Convert {
                reason: format!("{name} cannot play this kind of video file as it is."),
                // AirPlay receivers read files with byte ranges.
                target: ConvertTarget {
                    container: ConvertContainer::Mp4,
                    h264: true,
                    audio: if surround {
                        ConvertAudio::Ac3
                    } else {
                        ConvertAudio::Aac
                    },
                    max_audio_channels: if surround { 6 } else { 2 },
                    max_height: 1080,
                    needs_ranges: true,
                },
            };
        }
        if !c.media_audio {
            return unsupported(format!("{name} cannot play sound files."));
        }
        if AUDIO_MIMES.contains(&mime.as_str()) && known(AUDIO_CODECS, &item.audio_codec) {
            return MediaSupport::Direct { mime };
        }
        MediaSupport::Convert {
            reason: format!("{name} cannot play this kind of sound file as it is."),
            target: ConvertTarget {
                container: ConvertContainer::Mp3,
                h264: false,
                audio: ConvertAudio::Mp3,
                max_audio_channels: 2,
                max_height: 0,
                needs_ranges: false,
            },
        }
    }

    fn connect(
        &self,
        receiver: Receiver,
        credential: Option<StoredCredential>,
    ) -> Task<Result<Opened<dyn ReceiverConnection, ConnectionEvent>>> {
        let profile = profile_of(&receiver.meta);
        if receiver.auth == ReceiverAuth::Unsupported || profile.excluded.is_some() {
            let text = receiver
                .note
                .clone()
                .or_else(|| profile.excluded.clone())
                .unwrap_or_else(|| format!("{} cannot be used by Farscreen.", receiver.name));
            return Box::pin(std::future::ready(Err(error(ErrorCode::Unsupported, text))));
        }
        let failed = Rc::downgrade(&self.mirror_failed);
        let clock = self.deps.base.clock.clone();
        let (id, name) = (receiver.id.clone(), receiver.name.clone());
        let ctx = ConnContext {
            receiver,
            profile,
            credential,
            sender: self.sender_info(),
            raop: self.deps.raop.clone(),
            clock: self.deps.base.clock.clone(),
            timings: self.options.timings,
            random: self.options.random,
            on_mirror_failed: Rc::new(move || {
                tracing::info!(
                    "screen mirroring failed on {name}: offering the HLS stream for a while"
                );
                if let Some(failed) = failed.upgrade() {
                    failed.borrow_mut().insert(id.clone(), clock.now_ms());
                }
            }),
        };
        Box::pin(async move {
            let (sender, stream) = events();
            let conn = Conn::new(ctx, sender);
            let handle = AirplayConnection(conn.clone());
            if let Err(e) = conn.open().await {
                handle.close().await;
                return Err(e);
            }
            let handle: Rc<dyn ReceiverConnection> = Rc::new(handle);
            Ok(Opened {
                handle,
                events: stream,
            })
        })
    }

    fn begin_pairing(&self, receiver: Receiver) -> Task<Result<Box<dyn PairingFlow>>> {
        let profile = profile_of(&receiver.meta);
        let legacy = profile.auth == AuthMode::LegacyPin;
        if !legacy && profile.auth != AuthMode::HapPin {
            let text = format!("{} does not pair with a code.", receiver.name);
            return Box::pin(std::future::ready(Err(error(ErrorCode::Unsupported, text))));
        }
        let random = self.options.random;
        let display_name = self.sender_info().name;
        let clock = self.deps.base.clock.clone();
        let connect = self.options.timings.connect;
        let flows = self.flows.clone();
        flows.borrow_mut().retain(|w| w.strong_count() > 0);
        Box::pin(async move {
            let wire =
                Wire::connect(&receiver.host, receiver.port, &receiver.name, connect).await?;
            flows.borrow_mut().push(Rc::downgrade(&wire));
            let res = pin_start(&wire, if legacy { None } else { Some(3) }).await?;
            if res.status != 200 {
                let text = format!(
                    "{} did not show a code (status {}).",
                    receiver.name, res.status
                );
                return Err(error(ErrorCode::Rejected, text));
            }
            let start = if legacy {
                None
            } else {
                Some(hap_setup_start(&wire, false).await?)
            };
            let idle_wire = Rc::downgrade(&wire);
            let idle = spawn_scoped("airplay pairing idle", async move {
                tokio::time::sleep(PAIRING_IDLE).await;
                if let Some(wire) = idle_wire.upgrade() {
                    wire.close("pairing timed out");
                }
                Ok(())
            });
            let flow: Box<dyn PairingFlow> = Box::new(CodeFlow {
                wire,
                start,
                display_name,
                random,
                clock,
                _idle: idle,
            });
            Ok(flow)
        })
    }

    fn dispose(&self) {
        let flows = std::mem::take(&mut *self.flows.borrow_mut());
        for wire in flows.iter().filter_map(Weak::upgrade) {
            wire.close("cancelled");
        }
    }
}

/// A pairing that waits for the code on the receiver's screen. Dropping it closes the connection.
struct CodeFlow {
    wire: Rc<Wire>,
    /// `None` for AirPlay 1 device verification.
    start: Option<SetupStart>,
    display_name: String,
    random: Random,
    clock: Rc<dyn WallClock>,
    _idle: Lease,
}

impl PairingFlow for CodeFlow {
    fn submit(self: Box<Self>, code: String) -> Task<Result<StoredCredential>> {
        Box::pin(async move {
            let pin = code.trim();
            let digits = (4..=8).contains(&pin.len()) && pin.bytes().all(|b| b.is_ascii_digit());
            if !digits {
                let text = "Enter the digits shown on the screen.";
                return Err(error(ErrorCode::AuthFailed, text));
            }
            if self.wire.is_closed() {
                let text = "The pairing timed out. Try again.";
                return Err(error(ErrorCode::Rejected, text));
            }
            let issued = self.clock.now_ms();
            let wire = &self.wire;
            let pairing = match &self.start {
                Some(start) => {
                    let credential =
                        hap_setup_finish(wire, start, pin, &self.display_name, self.random).await;
                    credential.map(|credential| Pairing::Hap { issued, credential })
                }
                None => legacy_pair_setup(wire, pin, self.random)
                    .await
                    .map(|credential| Pairing::Legacy { issued, credential }),
            };
            wire.close("paired");
            Ok(pairing?.stored())
        })
    }
}

impl Drop for CodeFlow {
    fn drop(&mut self) {
        self.wire.close("closed");
    }
}
