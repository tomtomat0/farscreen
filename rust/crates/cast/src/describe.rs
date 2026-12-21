use crate::playback::base_mime;
use farscreen_core::{
    ConvertAudio, ConvertContainer, ConvertTarget, LiveContainer, LiveFormat, LiveLimits,
    MdnsService, MediaSupport, ReceiverDraft, Want,
};
use farscreen_model::{
    LatencyClass, MediaItem, MediaKind, Receiver, ReceiverAuth, ReceiverCapabilities,
    ReceiverFamily, ReceiverKind,
};
use std::net::IpAddr;

pub(crate) const CAST_TYPE: &str = "_googlecast._tcp.local";
pub(crate) const CAST_PORT: u16 = 8009;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Class {
    Video,
    Audio,
    Group,
}

pub(crate) fn normalize_id(raw: &str) -> Option<String> {
    let id = raw.trim().replace('-', "").to_ascii_lowercase();
    ((8..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_hexdigit())).then_some(id)
}

pub(crate) fn id_from_instance(name: &str) -> Option<String> {
    let plain = name.replace('-', "");
    let id = plain.get(plain.len().checked_sub(32)?..)?;
    normalize_id(id).map(|id| format!("cast:{id}"))
}

pub(crate) fn classify(port: u16, model: &str, capabilities: &str) -> Class {
    if port != CAST_PORT {
        return Class::Group;
    }
    match model.trim().to_ascii_lowercase().as_str() {
        "chromecast"
        | "eureka dongle"
        | "chromecast ultra"
        | "chromecast hd"
        | "google tv streamer"
        | "google nest hub"
        | "google nest hub max"
        | "google home hub" => return Class::Video,
        "chromecast audio" | "google home" | "google home mini" | "google home max"
        | "google nest mini" | "nest audio" | "google nest audio" => return Class::Audio,
        "google cast group" => return Class::Group,
        _ => {}
    }
    let text = capabilities.trim();
    let bits = if text.len() <= 10 && text.bytes().all(|b| b.is_ascii_digit()) {
        text.parse::<u64>().unwrap_or_default()
    } else {
        0
    };
    if bits & 1 != 0 {
        Class::Video
    } else if bits & 32 != 0 {
        Class::Group
    } else if bits & 4 != 0 {
        Class::Audio
    } else {
        Class::Video
    }
}

pub(crate) fn draft(
    id: String,
    name: &str,
    host: String,
    port: u16,
    class: Class,
    model: Option<&str>,
    manufacturer: Option<&str>,
) -> ReceiverDraft {
    let video = class == Class::Video;
    let (kind, cls) = match class {
        Class::Video => (ReceiverKind::Tv, "video"),
        Class::Audio => (ReceiverKind::Speaker, "audio"),
        Class::Group => (ReceiverKind::Group, "group"),
    };
    ReceiverDraft {
        id: format!("cast:{id}"),
        family: ReceiverFamily::Cast,
        name: if name.is_empty() {
            "Cast device".into()
        } else {
            name.chars().take(120).collect()
        },
        kind,
        model: model.map(str::to_owned),
        manufacturer: manufacturer.or(model.map(|_| "Google")).map(str::to_owned),
        host,
        port,
        capabilities: ReceiverCapabilities {
            live_video: video,
            live_audio: true,
            media_video: video,
            media_audio: true,
            images: video,
            volume: true,
            live_latency: LatencyClass::Seconds,
            subtitles: Some(video),
        },
        auth: ReceiverAuth::None,
        note: (class == Class::Group).then(|| "Plays sound on every speaker of the group.".into()),
        meta: [
            ("castId".into(), id),
            ("cls".into(), cls.into()),
            ("md".into(), model.unwrap_or_default().into()),
        ]
        .into(),
    }
}

pub(crate) fn from_mdns(service: &MdnsService) -> Option<ReceiverDraft> {
    if !service.kind.eq_ignore_ascii_case(CAST_TYPE) || service.port == 0 {
        return None;
    }
    let id = normalize_id(service.txt.get("id")?)?;
    let host = service
        .addresses
        .iter()
        .find(|ip| ip.is_ipv4())
        .or_else(|| service.addresses.first())?;
    let txt = |key| {
        service
            .txt
            .get(key)
            .map(|value| value.trim())
            .filter(|s| !s.is_empty())
    };
    let model = txt("md");
    let class = classify(
        service.port,
        model.unwrap_or_default(),
        txt("ca").unwrap_or_default(),
    );
    Some(draft(
        id,
        txt("fn").unwrap_or(&service.name),
        IpAddr::to_string(host),
        service.port,
        class,
        model,
        None,
    ))
}

struct ModelInfo {
    limits: LiveLimits,
    vp9: bool,
    hevc: bool,
    av1: bool,
}

fn model_info(receiver: &Receiver) -> ModelInfo {
    let model = receiver
        .meta
        .get("md")
        .filter(|s| !s.is_empty())
        .or(receiver.model.as_ref())
        .map_or_else(String::new, |s| s.to_ascii_lowercase());
    let (width, height, fps, kbps, vp9, hevc, av1) = if model.contains("nest hub max") {
        (1280, 720, 30, 4000, true, false, false)
    } else if model.contains("nest hub") || model.contains("home hub") {
        (1280, 720, 60, 5000, true, false, false)
    } else if model.contains("tv streamer") {
        (3840, 2160, 60, 25000, true, true, true)
    } else if model.contains("google tv") {
        (3840, 2160, 30, 20000, true, true, false)
    } else if model.contains("ultra") {
        // Ultra decodes H.264 at 1080p60 and VP9/HEVC at 4K.
        (1920, 1080, 60, 10000, true, true, false)
    } else {
        (1920, 1080, 30, 8000, false, false, false)
    };
    ModelInfo {
        limits: LiveLimits {
            max_width: width,
            max_height: height,
            max_fps: fps,
            max_video_kbps: kbps,
        },
        vp9,
        hevc,
        av1,
    }
}

pub(crate) fn limits(receiver: &Receiver) -> LiveLimits {
    model_info(receiver).limits
}

pub(crate) fn live_formats(receiver: &Receiver, want: Want) -> Vec<LiveFormat> {
    let caps = &receiver.capabilities;
    if (want.video && !caps.live_video) || (!want.video && !(want.audio && caps.live_audio)) {
        return Vec::new();
    }
    let audio = want.audio && caps.live_audio;
    let mut formats = vec![LiveFormat::Http {
        container: LiveContainer::Mp4,
        video: want.video,
        audio,
    }];
    if want.video {
        formats.push(LiveFormat::Hls {
            segments: LiveContainer::Mp4,
            video: true,
            audio,
        });
    }
    formats
}

pub(crate) fn media_support(receiver: &Receiver, item: &MediaItem, surround: bool) -> MediaSupport {
    let mime = base_mime(&item.mime);
    let caps = &receiver.capabilities;
    let audio_only = !caps.live_video && !caps.media_video;
    let unsupported = |reason: &str| MediaSupport::Unsupported {
        reason: reason.into(),
    };
    let direct = |mime: &str| MediaSupport::Direct { mime: mime.into() };
    if item.kind == MediaKind::Image {
        if audio_only || !caps.images {
            return unsupported("This device has no screen to show pictures on.");
        }
        return match mime.as_str() {
            "image/jpeg" | "image/png" | "image/gif" | "image/webp" | "image/bmp"
            | "image/apng" => direct(&mime),
            _ => unsupported("This device cannot show this kind of picture."),
        };
    }
    let audio = item.audio_codec.as_deref().map(str::to_ascii_lowercase);
    let audio_ok = match audio.as_deref() {
        Some("aac") => item.audio_channels.unwrap_or(2) <= 2,
        Some("ac3" | "eac3") => surround && item.kind == MediaKind::Video,
        None | Some("mp3" | "opus" | "vorbis" | "flac" | "pcm_s16le" | "pcm_s24le" | "pcm_u8") => {
            true
        }
        _ => false,
    };
    if item.kind == MediaKind::Audio {
        if !caps.media_audio {
            return unsupported("This device cannot play sound files.");
        }
        let announced = match mime.as_str() {
            "audio/mpeg" | "audio/mp3" => Some("audio/mpeg"),
            "audio/mp4" | "audio/x-m4a" | "audio/m4a" => Some("audio/mp4"),
            "audio/aac" | "audio/aacp" => Some("audio/aac"),
            "audio/flac" | "audio/x-flac" => Some("audio/flac"),
            "audio/wav" | "audio/x-wav" | "audio/wave" => Some("audio/wav"),
            "audio/ogg" | "audio/opus" => Some("audio/ogg"),
            "audio/webm" => Some("audio/webm"),
            _ => None,
        };
        if audio_ok && let Some(mime) = announced {
            return direct(mime);
        }
        return MediaSupport::Convert {
            reason: "This device cannot play this sound file as it is.".into(),
            target: ConvertTarget {
                container: ConvertContainer::Mp3,
                h264: false,
                audio: ConvertAudio::Mp3,
                max_audio_channels: 2,
                max_height: 0,
                needs_ranges: false,
            },
        };
    }
    if audio_only || !caps.media_video {
        return unsupported("This device only plays sound.");
    }
    let info = model_info(receiver);
    let video = item.video_codec.as_deref().map(str::to_ascii_lowercase);
    let video_ok = match video.as_deref() {
        Some("h264" | "vp8") => {
            item.height.unwrap_or(0).min(item.width.unwrap_or(0)) <= info.limits.max_height
        }
        Some("vp9") => info.vp9,
        Some("hevc") => info.hevc,
        Some("av1") => info.av1,
        None => true,
        _ => false,
    };
    let announced = match mime.as_str() {
        "video/mp4" | "video/x-m4v" | "video/quicktime" => Some("video/mp4"),
        "video/webm" | "video/x-matroska" | "video/mp2t" => Some(mime.as_str()),
        _ => None,
    };
    if audio_ok
        && video_ok
        && let Some(mime) = announced
    {
        return direct(mime);
    }
    MediaSupport::Convert {
        reason: "This device cannot play the file as it is.".into(),
        target: ConvertTarget {
            container: ConvertContainer::Mp4,
            h264: true,
            audio: ConvertAudio::Aac,
            max_audio_channels: 2,
            max_height: info.limits.max_height.min(1080),
            needs_ranges: false,
        },
    }
}
