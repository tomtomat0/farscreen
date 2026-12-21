//! Probing a file: the content decides which parser reads it (the extension is only a hint), the
//! parsers read its headers, and ffprobe's JSON, when ffmpeg is installed, refines the details.

use crate::formats::{
    AudioStream, Container, ProbeInfo, SubtitleStream, VideoStream, by_extension, extension_of,
    file_name, is_heic_extension, is_text_subtitle, mime_for,
};
use crate::languages::normalize_language;
use crate::parse_audio::{parse_adts, parse_flac, parse_mp3, parse_ogg, parse_wav, read_id3};
use crate::parse_misc::{looks_like_ts, parse_avi, parse_image, parse_ts};
use crate::parse_mkv::{looks_like_ebml, parse_mkv};
use crate::parse_mp4::{HEIF_BRANDS, looks_like_iso_bmff, parse_mp4};
use crate::source::{ByteSource, ascii, has, positive, u8_at};
use farscreen_model::{ErrorCode, FarscreenError, MediaKind};
use serde_json::Value;

const ASF_GUID: [u8; 8] = [0x30, 0x26, 0xb2, 0x75, 0x8e, 0x66, 0xcf, 0x11];

/// What the first bytes of a file are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sniffed {
    /// A container that some parser or ffmpeg knows.
    Container(Container),
    /// A HEIF picture, which nothing we send to can show.
    Heic,
}

/// Which parser the first bytes call for.
pub fn sniff(head: &[u8]) -> Option<Sniffed> {
    use Container as C;
    if head.len() < 4 {
        return None;
    }
    let (b0, b1, b2, b3) = (
        u8_at(head, 0),
        u8_at(head, 1),
        u8_at(head, 2),
        u8_at(head, 3),
    );
    let tag = |at: usize, text: &[u8]| has(head, at, text);
    let found = if looks_like_iso_bmff(head) {
        let brand = ascii(head, 8, 12);
        if tag(4, b"ftyp") && HEIF_BRANDS.contains(&brand.as_str()) {
            return Some(Sniffed::Heic);
        }
        if brand == "qt  " { C::Mov } else { C::Mp4 }
    } else if looks_like_ebml(head) {
        C::Matroska
    } else if tag(0, b"fLaC") {
        C::Flac
    } else if tag(0, b"OggS") {
        C::Ogg
    } else if (tag(0, b"RIFF") || tag(0, b"RF64")) && tag(8, b"WAVE") {
        C::Wav
    } else if tag(0, b"RIFF") && tag(8, b"AVI ") {
        C::Avi
    } else if tag(0, &ASF_GUID) {
        C::Asf
    } else if (tag(0, b"RIFF") && tag(8, b"WEBP"))
        || (b0 == 0x89 && tag(1, b"PNG"))
        || tag(0, b"GIF8")
        || (b0 == 0xff && b1 == 0xd8 && b2 == 0xff)
        || (tag(0, b"BM") && head.len() >= 26)
    {
        C::Image
    } else if tag(0, b"FLV") {
        C::Flv
    } else if b0 == 0 && b1 == 0 && b2 == 1 && (b3 == 0xba || b3 == 0xb3) {
        C::Mpeg
    } else if tag(0, b"FORM") && (tag(8, b"AIFF") || tag(8, b"AIFC")) {
        C::Aiff
    } else if b0 == 0x0b && b1 == 0x77 {
        C::Ac3
    } else if looks_like_ts(head) {
        C::Mpegts
    } else if tag(0, b"ID3") {
        // Could also be ADTS or FLAC behind ID3: `probe_headers` looks behind the tag.
        C::Mp3
    } else if b0 == 0xff && b1 & 0xf6 == 0xf0 {
        C::Aac
    } else if b0 == 0xff && b1 & 0xe0 == 0xe0 {
        C::Mp3
    } else {
        return None;
    };
    Some(Sniffed::Container(found))
}

/// The file name without its extension.
fn plain_name(path: &str) -> &str {
    let name = file_name(path);
    match name.rfind('.') {
        Some(dot) if dot > 0 => name.get(..dot).unwrap_or(name),
        _ => name,
    }
}

fn unreadable(name: &str) -> FarscreenError {
    let text = format!("\"{name}\" could not be read. The file may be damaged.");
    FarscreenError::new(ErrorCode::Invalid, text)
}

fn heic(name: &str) -> FarscreenError {
    let text = format!(
        "\"{name}\" is a HEIC picture, which TVs and browsers cannot show. Save it as JPEG first."
    );
    FarscreenError::new(ErrorCode::Unsupported, text)
}

fn unsupported(name: &str) -> FarscreenError {
    let text = format!("\"{name}\" is not a video, music or picture file Farscreen can play.");
    FarscreenError::new(ErrorCode::Unsupported, text)
}

/// Reads the headers of `src`, which is the file at `path`. The error has a sentence for the
/// user when the file cannot be used. Reads synchronously: run it on the blocking pool.
pub fn probe_headers(src: &dyn ByteSource, path: &str) -> Result<ProbeInfo, FarscreenError> {
    let name = file_name(path);
    let read_failed = |e: std::io::Error| unreadable(name).with_source(e);
    let ext = extension_of(path);
    if is_heic_extension(&ext) {
        return Err(heic(name));
    }
    if src.size() == 0 {
        return Err(FarscreenError::new(
            ErrorCode::Invalid,
            format!("\"{name}\" is empty."),
        ));
    }
    let head = src.read(0, 4096).map_err(read_failed)?;
    let mut kind = sniff(&head);
    if kind == Some(Sniffed::Container(Container::Mp3)) && has(&head, 0, b"ID3") {
        // Look behind the tag: FLAC and AAC files sometimes carry one too.
        let id3 = read_id3(src, 0).map_err(read_failed)?;
        let after = src.read(id3.size, 16).map_err(read_failed)?;
        let inner = sniff(&after);
        if matches!(
            inner,
            Some(Sniffed::Container(Container::Flac | Container::Aac))
        ) {
            kind = inner;
        }
    }
    let by_ext = by_extension(&ext);
    let container = match kind {
        Some(Sniffed::Heic) => return Err(heic(name)),
        None if by_ext.is_none() => return Err(unsupported(name)),
        None => return Err(unreadable(name)),
        Some(Sniffed::Container(c)) => c,
    };
    let same = by_ext.filter(|e| e.container == container);
    let fallback_mime = match same {
        Some(e) => e.mime.to_owned(),
        None => mime_for(
            container,
            by_ext.map_or(MediaKind::Video, |e| e.kind),
            by_ext.map_or("application/octet-stream", |e| e.mime),
        ),
    };
    let parsed = match container {
        Container::Mp4 | Container::Mov => parse_mp4(src, &fallback_mime),
        Container::Matroska => parse_mkv(src),
        Container::Mp3 => parse_mp3(src),
        Container::Flac => parse_flac(src),
        Container::Wav => parse_wav(src),
        Container::Ogg => parse_ogg(src),
        Container::Aac => parse_adts(src),
        Container::Mpegts => parse_ts(src),
        Container::Avi => parse_avi(src),
        Container::Image => parse_image(src).map(|picture| {
            picture.map(|p| {
                let mut info = ProbeInfo::empty(Container::Image, MediaKind::Image, p.mime);
                if p.width.is_some() {
                    info.video = Some(VideoStream {
                        width: p.width,
                        height: p.height,
                        ..VideoStream::default()
                    });
                }
                info
            })
        }),
        _ => {
            // Containers without a reader of ours: accepted on their extension, details unknown.
            let kind = match by_ext {
                Some(e) if e.kind != MediaKind::Image => e.kind,
                _ if matches!(container, Container::Aiff | Container::Ac3) => MediaKind::Audio,
                _ => MediaKind::Video,
            };
            let mime = match same {
                Some(e) => e.mime.to_owned(),
                None => mime_for(container, kind, &fallback_mime),
            };
            let mut info = ProbeInfo::empty(container, kind, mime);
            if container == Container::Ac3 {
                info.audio.push(AudioStream {
                    index: Some(0),
                    codec: Some("ac3".into()),
                    ..AudioStream::default()
                });
            }
            Ok(Some(info))
        }
    };
    parsed.map_err(read_failed)?.ok_or_else(|| unreadable(name))
}

/// The title to show: the one inside the file when it is usable, else the file name.
pub fn display_title(info: &ProbeInfo, path: &str) -> String {
    if let Some(title) = &info.title {
        let clean: String = title.chars().filter(|c| u32::from(*c) >= 0x20).collect();
        let clean = clean.trim();
        // 300 in UTF-16 units, as the TypeScript counted.
        if !clean.is_empty() && clean.encode_utf16().count() <= 300 {
            return clean.to_owned();
        }
    }
    plain_name(path).to_owned()
}

// ---- ffprobe ----------------------------------------------------------------------------------------

/// Pixel formats of 8-bit 4:2:0 pictures, the only kind every TV decodes.
const PLAIN_420: &[&str] = &["yuv420p", "yuvj420p", "nv12", "nv21"];

/// The longest prefix of `text` that is a number, as JavaScript's `parseFloat` reads it.
fn parse_float(text: &str) -> Option<f64> {
    let t = text.trim_start();
    let end = t
        .char_indices()
        .take_while(|(_, c)| c.is_ascii_digit() || matches!(c, '.' | '-' | '+' | 'e' | 'E'))
        .last()
        .map_or(0, |(i, c)| i + c.len_utf8());
    (1..=end)
        .rev()
        .find_map(|n| t.get(..n)?.parse::<f64>().ok())
}

/// A finite number, from a JSON number or a string that starts with one.
fn num(v: Option<&Value>) -> Option<f64> {
    let n = match v? {
        Value::Number(n) => n.as_f64()?,
        Value::String(s) => parse_float(s)?,
        _ => return None,
    };
    n.is_finite().then_some(n)
}

/// A finite number above zero, as a count.
fn count(v: Option<&Value>) -> Option<u32> {
    positive(num(v)?).map(|n| n.min(f64::from(u32::MAX)) as u32)
}

/// A stream index of ffmpeg.
fn stream_index(v: Option<&Value>) -> Option<u32> {
    num(v)
        .filter(|n| *n >= 0.0 && *n <= f64::from(u32::MAX))
        .map(|n| n as u32)
}

/// A trimmed text that is not empty, at most `max` characters long.
fn text(v: Option<&Value>, max: usize) -> Option<String> {
    let s = v?.as_str()?.trim();
    (!s.is_empty()).then(|| s.chars().take(max).collect())
}

/// Frames per second of `"24000/1001"`.
fn rate(v: Option<&Value>) -> Option<f64> {
    let s = v?.as_str()?;
    let mut parts = s
        .split('/')
        .map(|p| p.trim().parse::<f64>().unwrap_or(f64::NAN));
    let (a, b) = (parts.next()?, parts.next()?);
    if a == 0.0 || b == 0.0 || a.is_nan() || b.is_nan() {
        return None;
    }
    positive(a / b)
}

/// Merges ffprobe's JSON (`-show_format -show_streams`) into what the headers said. ffprobe wins
/// on the details of the streams; the title of the headers wins over that of ffprobe.
pub fn apply_ffprobe(base: &ProbeInfo, json: &Value) -> ProbeInfo {
    let Some(root) = json.as_object() else {
        return base.clone();
    };
    let streams = root.get("streams").and_then(Value::as_array);
    let mut info = ProbeInfo {
        audio: Vec::new(),
        subtitles: Vec::new(),
        video: None,
        ..base.clone()
    };
    for s in streams.into_iter().flatten().take(256) {
        let Some(s) = s.as_object() else { continue };
        let index = stream_index(s.get("index"));
        let codec = text(s.get("codec_name"), 40);
        let tags = s.get("tags");
        let language =
            normalize_language(text(tags.and_then(|t| t.get("language")), 20).as_deref());
        let title = text(tags.and_then(|t| t.get("title")), 200);
        let disposition =
            |key: &str| num(s.get("disposition").and_then(|d| d.get(key))) == Some(1.0);
        match s.get("codec_type").and_then(Value::as_str) {
            Some("video") => {
                if disposition("attached_pic")
                    || info.video.is_some()
                    || base.kind == MediaKind::Image
                {
                    continue;
                }
                let pix = text(s.get("pix_fmt"), 40).unwrap_or_default();
                // Anything but 8-bit 4:2:0 (10-bit, 4:2:2, 4:4:4, RGB) has to be encoded again.
                let known = !pix.is_empty() && pix != "unknown" && pix != "none";
                let high_bit_depth = if known {
                    !PLAIN_420.contains(&pix.as_str())
                } else {
                    base.video.as_ref().is_some_and(|v| v.high_bit_depth)
                };
                info.video = Some(VideoStream {
                    index,
                    codec,
                    width: count(s.get("width")),
                    height: count(s.get("height")),
                    high_bit_depth,
                    fps: rate(s.get("avg_frame_rate")).or_else(|| rate(s.get("r_frame_rate"))),
                });
            }
            Some("audio") => info.audio.push(AudioStream {
                index,
                channels: count(s.get("channels")),
                default: disposition("default"),
                codec,
                language,
                title,
            }),
            Some("subtitle") => info.subtitles.push(SubtitleStream {
                index,
                text: is_text_subtitle(codec.as_deref()),
                forced: disposition("forced"),
                codec,
                language,
                title,
            }),
            _ => {}
        }
    }
    if base.kind == MediaKind::Image || (info.video.is_none() && info.audio.is_empty()) {
        return base.clone();
    }
    info.kind = if info.video.is_some() {
        MediaKind::Video
    } else {
        MediaKind::Audio
    };
    info.mime = mime_for(info.container, info.kind, &base.mime);
    let format = root.get("format");
    info.duration_sec = num(format.and_then(|f| f.get("duration")))
        .and_then(positive)
        .or(base.duration_sec);
    let tags = format.and_then(|f| f.get("tags")).filter(|t| t.is_object());
    let tag_title = tags.and_then(|t| {
        let title = t.get("title").filter(|v| !v.is_null());
        text(title.or_else(|| t.get("TITLE")), 300)
    });
    info.title = base.title.clone().or(tag_title);
    // A default sound track goes first: it is the one played and converted.
    if let Some(preferred) = info.audio.iter().position(|a| a.default)
        && preferred > 0
    {
        let track = info.audio.remove(preferred);
        info.audio.insert(0, track);
    }
    info
}
