//! What the media crate knows about a file after probing (`MediaItem` is the public view), and
//! the tables of file types. Codec names always follow ffprobe's vocabulary (`h264`, `hevc`,
//! `aac`, `ac3`, `eac3`, `pcm_s16le` and so on), because the drivers compare those exact strings.

use farscreen_model::MediaKind;

/// The kind of container, named as ffprobe's format would be.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Container {
    Mp4,
    Mov,
    Matroska,
    Webm,
    Mp3,
    Flac,
    Wav,
    Ogg,
    Aac,
    Mpegts,
    Avi,
    Asf,
    Mpeg,
    Flv,
    Aiff,
    Ac3,
    Image,
}

impl Container {
    /// The name used in TypeScript and in the logs.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mp4 => "mp4",
            Self::Mov => "mov",
            Self::Matroska => "matroska",
            Self::Webm => "webm",
            Self::Mp3 => "mp3",
            Self::Flac => "flac",
            Self::Wav => "wav",
            Self::Ogg => "ogg",
            Self::Aac => "aac",
            Self::Mpegts => "mpegts",
            Self::Avi => "avi",
            Self::Asf => "asf",
            Self::Mpeg => "mpeg",
            Self::Flv => "flv",
            Self::Aiff => "aiff",
            Self::Ac3 => "ac3",
            Self::Image => "image",
        }
    }
}

/// The picture track.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct VideoStream {
    /// ffmpeg stream index (for `-map`), when known.
    pub index: Option<u32>,
    pub codec: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// Not plain 8-bit 4:2:0: more than 8 bits per sample (10-bit HEVC or H.264, HDR) or 4:2:2,
    /// 4:4:4 or RGB. Needs encoding again for most TVs.
    pub high_bit_depth: bool,
    pub fps: Option<f64>,
}

/// A sound track.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AudioStream {
    pub index: Option<u32>,
    pub codec: Option<String>,
    pub channels: Option<u32>,
    pub language: Option<String>,
    pub title: Option<String>,
    pub default: bool,
}

/// A subtitle track inside the file.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SubtitleStream {
    pub index: Option<u32>,
    pub codec: Option<String>,
    pub language: Option<String>,
    pub title: Option<String>,
    /// Text that can become WebVTT; pictures cannot.
    pub text: bool,
    pub forced: bool,
}

/// Cover art inside the file, as a byte range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoverRef {
    pub offset: u64,
    pub length: u64,
    pub mime: &'static str,
}

/// What probing found out about a file.
#[derive(Debug, Clone, PartialEq)]
pub struct ProbeInfo {
    pub container: Container,
    pub kind: MediaKind,
    pub mime: String,
    pub title: Option<String>,
    pub duration_sec: Option<f64>,
    pub video: Option<VideoStream>,
    pub audio: Vec<AudioStream>,
    pub subtitles: Vec<SubtitleStream>,
    pub cover: Option<CoverRef>,
}

impl ProbeInfo {
    /// Nothing known yet but the container.
    pub fn empty(container: Container, kind: MediaKind, mime: impl Into<String>) -> Self {
        Self {
            container,
            kind,
            mime: mime.into(),
            title: None,
            duration_sec: None,
            video: None,
            audio: Vec::new(),
            subtitles: Vec::new(),
            cover: None,
        }
    }

    /// Text subtitle tracks that ffmpeg can turn into WebVTT, at most 32.
    pub fn text_subtitles(&self) -> Vec<&SubtitleStream> {
        self.subtitles.iter().filter(|s| s.text).take(32).collect()
    }
}

/// Codecs of subtitle streams ffmpeg can turn into WebVTT.
pub const TEXT_SUBTITLE_CODECS: &[&str] =
    &["subrip", "srt", "ass", "ssa", "mov_text", "webvtt", "text"];

/// Whether ffmpeg can turn subtitles of this codec into WebVTT.
pub fn is_text_subtitle(codec: Option<&str>) -> bool {
    codec.is_some_and(|c| TEXT_SUBTITLE_CODECS.contains(&c))
}

/// What a file extension promises.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TypeEntry {
    pub kind: MediaKind,
    pub mime: &'static str,
    pub container: Container,
}

const fn entry(kind: MediaKind, mime: &'static str, container: Container) -> TypeEntry {
    TypeEntry {
        kind,
        mime,
        container,
    }
}

/// The file type that an extension (lower case, without dot) stands for.
pub fn by_extension(ext: &str) -> Option<TypeEntry> {
    use Container as C;
    use MediaKind::{Audio, Image, Video};
    Some(match ext {
        "mp4" | "m4v" => entry(Video, "video/mp4", C::Mp4),
        "mov" => entry(Video, "video/quicktime", C::Mov),
        "3gp" => entry(Video, "video/3gpp", C::Mp4),
        "mkv" => entry(Video, "video/x-matroska", C::Matroska),
        "webm" => entry(Video, "video/webm", C::Webm),
        "avi" => entry(Video, "video/x-msvideo", C::Avi),
        "ts" | "m2ts" | "mts" => entry(Video, "video/mp2t", C::Mpegts),
        "wmv" => entry(Video, "video/x-ms-wmv", C::Asf),
        "mpg" | "mpeg" => entry(Video, "video/mpeg", C::Mpeg),
        "flv" => entry(Video, "video/x-flv", C::Flv),
        "ogv" => entry(Video, "video/ogg", C::Ogg),
        "mp3" => entry(Audio, "audio/mpeg", C::Mp3),
        "m4a" => entry(Audio, "audio/mp4", C::Mp4),
        "aac" => entry(Audio, "audio/aac", C::Aac),
        "flac" => entry(Audio, "audio/flac", C::Flac),
        "wav" => entry(Audio, "audio/wav", C::Wav),
        "ogg" | "oga" | "opus" => entry(Audio, "audio/ogg", C::Ogg),
        "wma" => entry(Audio, "audio/x-ms-wma", C::Asf),
        "mka" => entry(Audio, "audio/x-matroska", C::Matroska),
        "aiff" | "aif" => entry(Audio, "audio/aiff", C::Aiff),
        "ac3" => entry(Audio, "audio/ac3", C::Ac3),
        "jpg" | "jpeg" => entry(Image, "image/jpeg", C::Image),
        "png" => entry(Image, "image/png", C::Image),
        "gif" => entry(Image, "image/gif", C::Image),
        "webp" => entry(Image, "image/webp", C::Image),
        "bmp" => entry(Image, "image/bmp", C::Image),
        "avif" => entry(Image, "image/avif", C::Image),
        _ => return None,
    })
}

/// Pictures we recognise but cannot send anywhere.
pub fn is_heic_extension(ext: &str) -> bool {
    ext == "heic" || ext == "heif"
}

/// The file name of a path, after the last slash or backslash.
pub fn file_name(path: &str) -> &str {
    path.rsplit(['\\', '/']).next().unwrap_or(path)
}

/// The extension of a path in lower case without the dot; empty for none and for dot files.
pub fn extension_of(path: &str) -> String {
    let name = file_name(path);
    match name.rfind('.') {
        Some(dot) if dot > 0 => name.get(dot + 1..).unwrap_or_default().to_lowercase(),
        _ => String::new(),
    }
}

/// The mime type of a container once the kind (video or audio only) is known.
pub fn mime_for(container: Container, kind: MediaKind, fallback: &str) -> String {
    let video = kind == MediaKind::Video;
    let pick = |v: &'static str, a: &'static str| if video { v } else { a };
    match container {
        Container::Mp4 if video && fallback == "video/3gpp" => fallback,
        Container::Mp4 => pick("video/mp4", "audio/mp4"),
        Container::Mov => pick("video/quicktime", "audio/mp4"),
        Container::Matroska => pick("video/x-matroska", "audio/x-matroska"),
        Container::Webm => pick("video/webm", "audio/webm"),
        Container::Ogg => pick("video/ogg", "audio/ogg"),
        Container::Mp3 => "audio/mpeg",
        Container::Flac => "audio/flac",
        Container::Wav => "audio/wav",
        Container::Aac => "audio/aac",
        Container::Mpegts => "video/mp2t",
        Container::Avi => "video/x-msvideo",
        Container::Asf => pick("video/x-ms-wmv", "audio/x-ms-wma"),
        _ => fallback,
    }
    .to_owned()
}
