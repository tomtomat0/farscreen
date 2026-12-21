use farscreen_core::{
    ConvertAudio, ConvertContainer, ConvertTarget, LiveContainer, LiveFormat, MediaSupport, Want,
};
use farscreen_model::{MediaItem, MediaKind, Receiver};
use std::collections::BTreeSet;

pub(crate) const COMMON: &str = "video/mp4,video/mpeg,audio/mpeg,image/jpeg";
const ALIASES: &[&[&str]] = &[
    &["video/x-matroska", "video/x-mkv", "video/mkv"],
    &["video/mp4", "video/x-m4v", "video/mpeg4"],
    &["video/quicktime", "video/mov"],
    &[
        "video/x-msvideo",
        "video/avi",
        "video/x-avi",
        "video/divx",
        "video/x-divx",
    ],
    &[
        "video/mp2t",
        "video/mpeg",
        "video/vnd.dlna.mpeg-tts",
        "video/x-mpegts",
        "video/mp2p",
    ],
    &["audio/mpeg", "audio/mp3", "audio/x-mp3"],
    &[
        "audio/mp4",
        "audio/x-m4a",
        "audio/m4a",
        "audio/aac",
        "audio/vnd.dlna.adts",
    ],
    &["audio/flac", "audio/x-flac"],
    &["audio/wav", "audio/x-wav", "audio/wave"],
    &["audio/ogg", "application/ogg", "audio/x-ogg"],
    &["image/jpeg", "image/jpg"],
];
const TV_VIDEO: &[&str] = &["h264", "hevc", "mpeg4", "mpeg2video"];
const TV_AUDIO: &[&str] = &[
    "aac",
    "mp3",
    "ac3",
    "eac3",
    "mp2",
    "flac",
    "pcm_s16le",
    "vorbis",
    "opus",
];

pub(crate) fn bare_mime(mime: &str) -> &str {
    mime.split_once(';').map_or(mime, |(bare, _)| bare).trim()
}

pub(crate) fn parse_sink(info: &str) -> String {
    let mut seen = BTreeSet::new();
    let mut sink = Vec::new();
    for entry in info.split(',') {
        let mut fields = entry.trim().split(':');
        if fields.next() != Some("http-get") {
            continue;
        }
        if let Some(mime) = fields.nth(1).map(bare_mime).filter(|m| !m.is_empty()) {
            let mime = mime.to_ascii_lowercase();
            if seen.insert(mime.clone()) {
                sink.push(mime);
            }
        }
    }
    sink.join(",")
}

pub(crate) fn sink_of(receiver: &Receiver) -> &str {
    receiver.meta.get("sink").map_or("", String::as_str)
}

pub(crate) fn match_mime(sink: &str, mime: &str) -> Option<String> {
    let bare = bare_mime(mime).to_ascii_lowercase();
    if bare.is_empty() {
        return None;
    }
    let listed = |value| sink.split(',').any(|entry| entry == value);
    if listed(bare.as_str()) {
        return Some(bare);
    }
    if let Some(alias) = ALIASES
        .iter()
        .find(|group| group.contains(&bare.as_str()))
        .and_then(|group| group.iter().find(|&&value| listed(value)))
    {
        return Some((*alias).into());
    }
    let wildcard = bare.split_once('/').is_some_and(|(kind, _)| {
        sink.split(',')
            .any(|entry| entry.strip_suffix("/*") == Some(kind))
    });
    (listed("*") || wildcard).then_some(bare)
}

fn prefer_mp4(sink: &str, usual: &str, mp4: &str) -> bool {
    match_mime(sink, usual).is_none() && match_mime(sink, mp4).is_some()
}

pub(crate) fn audio_formats(sink: &str, assumed: bool) -> Vec<LiveFormat> {
    let mut formats = Vec::new();
    let audio = |container| LiveFormat::Http {
        container,
        video: false,
        audio: true,
    };
    if assumed || match_mime(sink, "audio/mp4").is_some() {
        formats.push(audio(LiveContainer::Mp4));
    }
    if !assumed && match_mime(sink, "video/mp2t").is_some() {
        formats.push(audio(LiveContainer::MpegTs));
    }
    formats
}

pub(crate) fn live_formats(receiver: &Receiver, want: Want) -> Vec<LiveFormat> {
    let sink = sink_of(receiver);
    if !want.video {
        return if want.audio && receiver.capabilities.live_audio {
            audio_formats(
                sink,
                receiver.meta.get("sinkAssumed").is_some_and(|v| v == "1"),
            )
        } else {
            Vec::new()
        };
    }
    if !receiver.capabilities.live_video {
        return Vec::new();
    }
    let mut containers = [LiveContainer::MpegTs, LiveContainer::Mp4];
    if prefer_mp4(sink, "video/mp2t", "video/mp4") {
        containers.reverse();
    }
    containers
        .into_iter()
        .map(|container| LiveFormat::Http {
            container,
            video: true,
            audio: want.audio,
        })
        .collect()
}

pub(crate) fn media_support(receiver: &Receiver, item: &MediaItem) -> MediaSupport {
    let sink = sink_of(receiver);
    let mime = match_mime(sink, &item.mime);
    let unsupported = |reason: &str| MediaSupport::Unsupported {
        reason: reason.into(),
    };
    match item.kind {
        MediaKind::Image => {
            return mime.map_or_else(
                || unsupported("This device cannot show this kind of picture."),
                |mime| MediaSupport::Direct { mime },
            );
        }
        MediaKind::Video if !receiver.capabilities.media_video => {
            return unsupported("This device only plays sound.");
        }
        MediaKind::Audio if !receiver.capabilities.media_audio => {
            return unsupported("This device cannot play sound files.");
        }
        _ => {}
    }
    let video_ok = item.kind == MediaKind::Audio
        || item
            .video_codec
            .as_deref()
            .is_none_or(|codec| TV_VIDEO.contains(&codec));
    let audio_ok = item
        .audio_codec
        .as_deref()
        .is_none_or(|codec| TV_AUDIO.contains(&codec));
    if let Some(mime) = mime
        && video_ok
        && audio_ok
    {
        return MediaSupport::Direct { mime };
    }
    let (container, audio, max_audio_channels) = if item.kind == MediaKind::Audio {
        if prefer_mp4(sink, "audio/mpeg", "audio/mp4") {
            (ConvertContainer::Mp4, ConvertAudio::Aac, 2)
        } else {
            (ConvertContainer::Mp3, ConvertAudio::Mp3, 2)
        }
    } else {
        let container = if prefer_mp4(sink, "video/mp2t", "video/mp4") {
            ConvertContainer::Mp4
        } else {
            ConvertContainer::MpegTs
        };
        let (audio, channels) = if item.audio_channels.unwrap_or(2) > 2 {
            (ConvertAudio::Ac3, 6)
        } else {
            (ConvertAudio::Aac, 2)
        };
        (container, audio, channels)
    };
    let h264 = item.kind == MediaKind::Video;
    MediaSupport::Convert {
        reason: "This device cannot play the file as it is.".into(),
        target: ConvertTarget {
            container,
            h264,
            audio,
            max_audio_channels,
            max_height: if h264 { 1080 } else { 0 },
            needs_ranges: false,
        },
    }
}
