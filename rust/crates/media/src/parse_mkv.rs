//! Matroska and WebM header reader (EBML). Reads Info and Tracks of the Segment, following the
//! SeekHead when they sit behind the clusters. Never loads clusters.

#![deny(clippy::indexing_slicing)]

use crate::formats::{
    AudioStream, Container, ProbeInfo, SubtitleStream, VideoStream, is_text_subtitle, mime_for,
};
use crate::languages::normalize_language;
use crate::source::{ByteSource, at, positive, sub, u8_at, u32be};
use farscreen_model::MediaKind;
use std::collections::HashMap;
use std::io;

const EBML: u32 = 0x1a45_dfa3;
const DOC_TYPE: u32 = 0x4282;
const SEGMENT: u32 = 0x1853_8067;
const SEEK_HEAD: u32 = 0x114d_9b74;
const SEEK: u32 = 0x4dbb;
const SEEK_ID: u32 = 0x53ab;
const SEEK_POSITION: u32 = 0x53ac;
const INFO: u32 = 0x1549_a966;
const TIMECODE_SCALE: u32 = 0x2a_d7b1;
const DURATION: u32 = 0x4489;
const TITLE: u32 = 0x7ba9;
const TRACKS: u32 = 0x1654_ae6b;
const TRACK_ENTRY: u32 = 0xae;
const TRACK_TYPE: u32 = 0x83;
const CODEC_ID: u32 = 0x86;
const CODEC_PRIVATE: u32 = 0x63a2;
const NAME: u32 = 0x536e;
const LANGUAGE: u32 = 0x22_b59c;
const LANGUAGE_IETF: u32 = 0x22_b59d;
const FLAG_DEFAULT: u32 = 0x88;
const FLAG_FORCED: u32 = 0x55aa;
const VIDEO: u32 = 0xe0;
const PIXEL_WIDTH: u32 = 0xb0;
const PIXEL_HEIGHT: u32 = 0xba;
const COLOUR: u32 = 0x55b0;
const BITS_PER_CHANNEL: u32 = 0x55b2;
const AUDIO: u32 = 0xe1;
const CHANNELS: u32 = 0x9f;
const BIT_DEPTH: u32 = 0x6264;
const CLUSTER: u32 = 0x1f43_b675;

const MAX_ELEMENT_BODY: u64 = 1024 * 1024;
const MAX_SEGMENT_CHILDREN: usize = 1024;

/// An element in the file. `size` is `None` when the file leaves it open (unknown size).
struct Element {
    id: u32,
    size: Option<u64>,
    data: u64,
}

/// A variable-length integer at `o`: its value and length. The value is `None` when all data
/// bits are set, which means "unknown" for sizes. IDs keep their marker bit.
fn vint(b: &[u8], o: usize, keep_marker: bool) -> Option<(Option<u64>, usize)> {
    let first = u8_at(b, o);
    if o >= b.len() || first == 0 {
        return None;
    }
    let len = first.leading_zeros() as usize + 1;
    if o.saturating_add(len) > b.len() {
        return None;
    }
    let mask = 0xffu8.checked_shr(len as u32).unwrap_or(0);
    let mut value = u64::from(if keep_marker { first } else { first & mask });
    let mut all_ones = first & mask == mask;
    for byte in sub(b, o + 1, o + len) {
        if *byte != 0xff {
            all_ones = false;
        }
        value = (value << 8) | u64::from(*byte);
    }
    if !keep_marker && all_ones {
        return Some((None, len));
    }
    Some((Some(value), len))
}

/// ID, size and header length of the element at `o`.
fn header(b: &[u8], o: usize) -> Option<(u32, Option<u64>, usize)> {
    let (id, id_len) = vint(b, o, true)?;
    if id_len > 4 {
        return None;
    }
    let (size, size_len) = vint(b, o + id_len, false)?;
    Some((u32::try_from(id?).ok()?, size, id_len + size_len))
}

fn read_header(src: &dyn ByteSource, pos: u64) -> io::Result<Option<Element>> {
    let b = src.read(pos, 12)?;
    Ok(header(&b, 0).map(|(id, size, length)| Element {
        id,
        size,
        data: at(pos, length as u64),
    }))
}

/// Children of a master element loaded into memory.
fn children(b: &[u8]) -> Vec<(u32, &[u8])> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < b.len() && out.len() < 4096 {
        let Some((id, size, length)) = header(b, pos) else {
            break;
        };
        let start = pos + length;
        let end = match size {
            Some(size) => b
                .len()
                .min(start.saturating_add(usize::try_from(size).unwrap_or(usize::MAX))),
            None => b.len(),
        };
        out.push((id, sub(b, start, end)));
        if size.is_none() {
            break;
        }
        pos = end.max(start);
    }
    out
}

fn get<'a>(fields: &[(u32, &'a [u8])], id: u32) -> Option<&'a [u8]> {
    fields.iter().find(|(i, _)| *i == id).map(|(_, b)| *b)
}

fn uint(b: &[u8]) -> u64 {
    sub(b, 0, 7)
        .iter()
        .fold(0, |v, byte| (v << 8) | u64::from(*byte))
}

fn float(b: &[u8]) -> Option<f64> {
    match b.len() {
        4 => Some(f64::from(f32::from_bits(u32be(b, 0)))),
        8 => Some(f64::from_bits(crate::source::u64be(b, 0))),
        _ => None,
    }
}

fn text(b: &[u8]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(sub(b, 0, end)).trim().to_owned()
}

fn video_codec(id: &str) -> Option<&'static str> {
    Some(match id {
        "V_MPEG4/ISO/AVC" => "h264",
        "V_MPEGH/ISO/HEVC" => "hevc",
        "V_VP8" => "vp8",
        "V_VP9" => "vp9",
        "V_AV1" => "av1",
        "V_MPEG2" => "mpeg2video",
        "V_MPEG1" => "mpeg1video",
        "V_MPEG4/MS/V3" => "msmpeg4v3",
        "V_THEORA" => "theora",
        "V_MJPEG" => "mjpeg",
        "V_PRORES" => "prores",
        _ if id.starts_with("V_MPEG4/ISO/") => "mpeg4",
        _ => return None,
    })
}

fn audio_codec(id: &str, bit_depth: Option<u64>) -> Option<&'static str> {
    Some(match id {
        _ if id.starts_with("A_AAC") => "aac",
        "A_AC3" => "ac3",
        "A_EAC3" => "eac3",
        "A_OPUS" => "opus",
        "A_VORBIS" => "vorbis",
        "A_FLAC" => "flac",
        "A_MPEG/L3" => "mp3",
        "A_MPEG/L2" => "mp2",
        "A_TRUEHD" => "truehd",
        "A_ALAC" => "alac",
        "A_PCM/FLOAT/IEEE" => "pcm_f32le",
        "A_PCM/INT/LIT" => match bit_depth {
            Some(24) => "pcm_s24le",
            Some(32) => "pcm_s32le",
            _ => "pcm_s16le",
        },
        _ if id.starts_with("A_DTS") => "dts",
        _ => return None,
    })
}

fn subtitle_codec(id: &str) -> Option<&'static str> {
    Some(match id {
        "S_TEXT/UTF8" | "S_TEXT/ASCII" => "subrip",
        "S_TEXT/ASS" | "S_ASS" => "ass",
        "S_TEXT/SSA" | "S_SSA" => "ssa",
        "S_TEXT/WEBVTT" | "D_WEBVTT/SUBTITLES" => "webvtt",
        "S_HDMV/PGS" => "hdmv_pgs_subtitle",
        "S_VOBSUB" => "dvd_subtitle",
        "S_DVBSUB" => "dvb_subtitle",
        _ => return None,
    })
}

fn parse_tracks(b: &[u8], info: &mut ProbeInfo) {
    let entries = children(b).into_iter().filter(|(id, _)| *id == TRACK_ENTRY);
    for (index, (_, entry)) in (0u32..).zip(entries.take(128)) {
        let fields = children(entry);
        let kind = uint(get(&fields, TRACK_TYPE).unwrap_or_default());
        let codec_id = text(get(&fields, CODEC_ID).unwrap_or_default());
        let tag = get(&fields, LANGUAGE_IETF).or_else(|| get(&fields, LANGUAGE));
        let language = normalize_language(tag.map(text).as_deref());
        let name = get(&fields, NAME).map(text).filter(|n| !n.is_empty());
        let is_default = get(&fields, FLAG_DEFAULT).is_none_or(|f| uint(f) == 1);
        if kind == 1 && info.video.is_none() {
            let v = children(get(&fields, VIDEO).unwrap_or_default());
            let dimension = |id| positive(uint(get(&v, id).unwrap_or_default()) as f64);
            let mut video = VideoStream {
                index: Some(index),
                codec: video_codec(&codec_id).map(str::to_owned),
                width: dimension(PIXEL_WIDTH).map(|n| n as u32),
                height: dimension(PIXEL_HEIGHT).map(|n| n as u32),
                ..VideoStream::default()
            };
            if let Some(colour) = get(&v, COLOUR)
                && get(&children(colour), BITS_PER_CHANNEL).is_some_and(|bits| uint(bits) > 8)
            {
                video.high_bit_depth = true;
            }
            if let Some(private) = get(&fields, CODEC_PRIVATE) {
                let profile = u8_at(private, 1);
                match video.codec.as_deref() {
                    Some("h264") if [110, 122, 244].contains(&profile) => {
                        video.high_bit_depth = true;
                    }
                    Some("hevc") if profile & 0x1f == 2 => video.high_bit_depth = true,
                    _ => {}
                }
            }
            info.video = Some(video);
        } else if kind == 2 {
            let a = children(get(&fields, AUDIO).unwrap_or_default());
            let depth = get(&a, BIT_DEPTH).map(uint);
            let channels = match get(&a, CHANNELS) {
                Some(c) => u32::try_from(uint(c)).ok().filter(|&n| n > 0),
                None => Some(1),
            };
            info.audio.push(AudioStream {
                index: Some(index),
                codec: audio_codec(&codec_id, depth).map(str::to_owned),
                channels,
                language,
                title: name,
                default: is_default,
            });
        } else if kind == 17 {
            let codec = subtitle_codec(&codec_id);
            info.subtitles.push(SubtitleStream {
                index: Some(index),
                codec: codec.map(str::to_owned),
                language,
                title: name,
                text: is_text_subtitle(codec),
                forced: get(&fields, FLAG_FORCED).is_some_and(|f| uint(f) == 1),
            });
        }
    }
}

fn parse_info(b: &[u8], info: &mut ProbeInfo) {
    let fields = children(b);
    let scale = match get(&fields, TIMECODE_SCALE).map(uint) {
        Some(0) | None => 1_000_000,
        Some(scale) => scale,
    };
    if let Some(value) = get(&fields, DURATION).and_then(float) {
        info.duration_sec = positive(value * scale as f64 / 1e9);
    }
    if let Some(title) = get(&fields, TITLE) {
        let title = text(title);
        info.title = (!title.is_empty()).then_some(title);
    }
}

/// Element ID to its position in the file.
fn parse_seek_head(b: &[u8], segment_data: u64) -> HashMap<u64, u64> {
    let mut out = HashMap::new();
    for (_, seek) in children(b).into_iter().filter(|(id, _)| *id == SEEK) {
        let fields = children(seek);
        if let (Some(id), Some(pos)) = (get(&fields, SEEK_ID), get(&fields, SEEK_POSITION)) {
            out.entry(uint(id))
                .or_insert_with(|| at(segment_data, uint(pos)));
        }
    }
    out
}

/// The file starts with an EBML header.
pub(crate) fn looks_like_ebml(head: &[u8]) -> bool {
    head.len() >= 4 && u32be(head, 0) == EBML
}

/// Parses a Matroska or WebM file. `None` when it has no usable tracks.
pub(crate) fn parse_mkv(src: &dyn ByteSource) -> io::Result<Option<ProbeInfo>> {
    let Some(ebml) = read_header(src, 0)? else {
        return Ok(None);
    };
    let Some(ebml_size) = ebml.size.filter(|_| ebml.id == EBML) else {
        return Ok(None);
    };
    let ebml_body = src.read(ebml.data, ebml_size.min(4096))?;
    let doc_type = text(get(&children(&ebml_body), DOC_TYPE).unwrap_or_default());
    let Some(segment) = read_header(src, at(ebml.data, ebml_size))? else {
        return Ok(None);
    };
    if segment.id != SEGMENT {
        return Ok(None);
    }
    let segment_end = match segment.size {
        Some(size) => src.size().min(at(segment.data, size)),
        None => src.size(),
    };
    let container = if doc_type == "webm" {
        Container::Webm
    } else {
        Container::Matroska
    };
    let mut info = ProbeInfo::empty(container, MediaKind::Audio, "");
    let (mut got_info, mut got_tracks) = (false, false);
    let mut seeks = HashMap::new();
    let load = |el: &Element| -> io::Result<Option<Vec<u8>>> {
        match el.size {
            Some(size) if size <= MAX_ELEMENT_BODY => src.read(el.data, size).map(Some),
            _ => Ok(None),
        }
    };
    let mut pos = segment.data;
    for _ in 0..MAX_SEGMENT_CHILDREN {
        if pos >= segment_end {
            break;
        }
        let Some(el) = read_header(src, pos)? else {
            break;
        };
        if el.id == CLUSTER {
            break;
        }
        if matches!(el.id, INFO | TRACKS | SEEK_HEAD)
            && let Some(b) = load(&el)?
        {
            match el.id {
                INFO => {
                    parse_info(&b, &mut info);
                    got_info = true;
                }
                TRACKS => {
                    parse_tracks(&b, &mut info);
                    got_tracks = true;
                }
                _ if seeks.is_empty() => seeks = parse_seek_head(&b, segment.data),
                _ => {}
            }
        }
        let Some(size) = el.size else { break };
        if got_info && got_tracks {
            break;
        }
        pos = at(el.data, size);
    }
    for (id, done) in [(INFO, got_info), (TRACKS, got_tracks)] {
        let Some(&place) = seeks.get(&u64::from(id)) else {
            continue;
        };
        if done || place >= segment_end {
            continue;
        }
        let Some(el) = read_header(src, place)? else {
            continue;
        };
        if el.id != id {
            continue;
        }
        if let Some(b) = load(&el)? {
            if id == INFO {
                parse_info(&b, &mut info);
            } else {
                parse_tracks(&b, &mut info);
            }
        }
    }
    if info.video.is_none() && info.audio.is_empty() {
        return Ok(None);
    }
    info.kind = if info.video.is_some() {
        MediaKind::Video
    } else {
        MediaKind::Audio
    };
    info.mime = mime_for(container, info.kind, "");
    Ok(Some(info))
}
