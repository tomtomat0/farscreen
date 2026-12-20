//! Which files a browser can play. The receiver page runs `canPlayType()` over [`probes`] and
//! reports the accepted ones (`ReceiverPageCaps::playable`); the driver compares files with that
//! list. The page keeps its own copy of the list in `src/main/receivers/browser/formats.ts`, so
//! both must change together.

use farscreen_core::{ConvertAudio, ConvertContainer, ConvertTarget, MediaSupport};
use farscreen_model::{MediaItem, MediaKind};

/// Codec names as ffprobe reports them, with the type that tells whether a browser decodes them.
const VIDEO_CODECS: [(&str, &str); 5] = [
    ("h264", "video/mp4; codecs=\"avc1.640028\""),
    ("hevc", "video/mp4; codecs=\"hvc1.1.6.L120.90\""),
    ("av1", "video/mp4; codecs=\"av01.0.08M.08\""),
    ("vp9", "video/webm; codecs=\"vp9\""),
    ("vp8", "video/webm; codecs=\"vp8\""),
];

const AUDIO_CODECS: [(&str, &str); 7] = [
    ("aac", "audio/mp4; codecs=\"mp4a.40.2\""),
    ("mp3", "audio/mpeg"),
    ("ac3", "audio/mp4; codecs=\"ac-3\""),
    ("eac3", "audio/mp4; codecs=\"ec-3\""),
    ("opus", "audio/webm; codecs=\"opus\""),
    ("vorbis", "audio/webm; codecs=\"vorbis\""),
    ("flac", "audio/flac"),
];

const CONTAINERS: [&str; 10] = [
    "video/mp4",
    "video/webm",
    "video/ogg",
    "video/mp2t",
    "video/x-matroska",
    "audio/mp4",
    "audio/webm",
    "audio/ogg",
    "audio/aac",
    "audio/wav",
];

const ALIASES: [(&str, &str); 15] = [
    ("video/x-m4v", "video/mp4"),
    ("video/m4v", "video/mp4"),
    ("video/mpeg2-ts", "video/mp2t"),
    ("video/vnd.dlna.mpeg-tts", "video/mp2t"),
    ("video/matroska", "video/x-matroska"),
    ("audio/x-m4a", "audio/mp4"),
    ("audio/m4a", "audio/mp4"),
    ("audio/mp3", "audio/mpeg"),
    ("audio/x-wav", "audio/wav"),
    ("audio/wave", "audio/wav"),
    ("audio/vnd.wave", "audio/wav"),
    ("audio/x-flac", "audio/flac"),
    ("audio/opus", "audio/ogg"),
    ("audio/x-aac", "audio/aac"),
    ("application/ogg", "audio/ogg"),
];

const IMAGES: [&str; 8] = [
    "image/jpeg",
    "image/png",
    "image/gif",
    "image/webp",
    "image/bmp",
    "image/svg+xml",
    "image/avif",
    "image/x-icon",
];

/// The types the page asks its browser about, each once, in a fixed order.
pub fn probes() -> Vec<&'static str> {
    let all = CONTAINERS.iter().copied();
    let all = all.chain(VIDEO_CODECS.iter().map(|c| c.1));
    let all = all.chain(AUDIO_CODECS.iter().map(|c| c.1));
    let mut probes: Vec<&'static str> = Vec::new();
    for probe in all {
        if !probes.contains(&probe) {
            probes.push(probe);
        }
    }
    probes
}

fn lookup(table: &[(&str, &'static str)], key: &str) -> Option<&'static str> {
    table.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
}

/// The type without parameters, in lower case, with aliases resolved.
fn plain_mime(mime: &str) -> String {
    let bare = mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    lookup(&ALIASES, &bare).map_or(bare, str::to_owned)
}

/// How `item` gets to a page that can play `playable`. `name` is the receiver's, for the reasons.
pub fn browser_media_support(name: &str, playable: &[String], item: &MediaItem) -> MediaSupport {
    let mime = plain_mime(&item.mime);
    if item.kind == MediaKind::Image {
        return if IMAGES.contains(&mime.as_str()) {
            MediaSupport::Direct { mime }
        } else {
            MediaSupport::Unsupported {
                reason: format!("{name} cannot show pictures of this type."),
            }
        };
    }
    let can = |probe: &str| playable.iter().any(|p| p == probe);
    let is_video = item.kind == MediaKind::Video;
    let video = if is_video {
        item.video_codec.as_deref().map(str::to_ascii_lowercase)
    } else {
        None
    };
    let audio = item.audio_codec.as_deref().map(str::to_ascii_lowercase);
    let pcm = audio.as_deref().is_some_and(|a| a.starts_with("pcm_"));

    let video_ok = video
        .as_deref()
        .is_none_or(|v| lookup(&VIDEO_CODECS, v).is_some_and(can));
    let audio_ok = audio.as_deref().is_none_or(|a| {
        if pcm {
            mime == "audio/wav"
        } else {
            lookup(&AUDIO_CODECS, a).is_some_and(can)
        }
    });
    // QuickTime files with ordinary codecs play everywhere once they are labelled MP4.
    let container = if mime == "video/quicktime" && video.is_some() {
        "video/mp4".to_owned()
    } else {
        mime
    };
    if video_ok && audio_ok && can(&container) {
        return MediaSupport::Direct { mime: container };
    }

    let what = if is_video { "video" } else { "audio" };
    let reason = format!("{name} cannot play this {what} format.");
    let aac = lookup(&AUDIO_CODECS, "aac").is_some_and(can);
    let target = |container, h264, audio, max_height| ConvertTarget {
        container,
        h264,
        audio,
        max_audio_channels: 2,
        max_height,
        needs_ranges: false,
    };
    if is_video {
        let h264 = lookup(&VIDEO_CODECS, "h264").is_some_and(can);
        if !aac || !h264 || !can("video/mp4") {
            return MediaSupport::Unsupported { reason };
        }
        let target = target(ConvertContainer::Mp4, true, ConvertAudio::Aac, 1080);
        return MediaSupport::Convert { reason, target };
    }
    if can("audio/mpeg") {
        let target = target(ConvertContainer::Mp3, false, ConvertAudio::Mp3, 0);
        return MediaSupport::Convert { reason, target };
    }
    if aac {
        let target = target(ConvertContainer::Mp4, false, ConvertAudio::Aac, 0);
        return MediaSupport::Convert { reason, target };
    }
    MediaSupport::Unsupported { reason }
}
