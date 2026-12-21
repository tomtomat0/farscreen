//! Header readers for sound files: ID3v2, MP3 (Xing, VBRI or a constant bit rate), FLAC, WAV,
//! Ogg and ADTS AAC. Positions come from the file, so all arithmetic on them saturates.

#![deny(clippy::indexing_slicing)]

use crate::formats::{AudioStream, Container, CoverRef, ProbeInfo};
use crate::source::{
    ByteSource, ascii, at, has, nonzero, positive, sub, u8_at, u16le, u32be, u32le, u64le,
};
use farscreen_model::MediaKind;
use std::io;

// ---- ID3v2 ------------------------------------------------------------------------------------------

/// What an ID3v2 tag at the start of a file holds.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Id3 {
    /// Bytes taken by the tag, 0 when there is none.
    pub size: u64,
    pub title: Option<String>,
    pub cover: Option<CoverRef>,
}

const MAX_ID3_READ: u64 = 8 * 1024 * 1024;

fn syncsafe(b: &[u8], o: usize) -> u32 {
    let part = |i: usize, shift: u32| u32::from(u8_at(b, o.saturating_add(i)) & 0x7f) << shift;
    part(0, 21) | part(1, 14) | part(2, 7) | part(3, 0)
}

/// Text of an ID3 frame in its encoding, up to the first zero, trimmed.
fn decode_text(b: &[u8], encoding: u8) -> String {
    let text = if encoding == 1 || encoding == 2 {
        let mut data = b;
        let mut little = encoding == 1;
        if encoding == 1 && data.len() >= 2 {
            match (u8_at(data, 0), u8_at(data, 1)) {
                (0xfe, 0xff) => {
                    little = false;
                    data = sub(data, 2, data.len());
                }
                (0xff, 0xfe) => data = sub(data, 2, data.len()),
                _ => {}
            }
        }
        utf16(data, little)
    } else if encoding == 3 {
        String::from_utf8_lossy(b).into_owned()
    } else {
        latin1(b)
    };
    let end = text.find('\0').unwrap_or(text.len());
    text.get(..end).unwrap_or_default().trim().to_owned()
}

/// UTF-16 in either byte order; an odd last byte is ignored.
pub(crate) fn utf16(b: &[u8], little: bool) -> String {
    let (pairs, _) = b.as_chunks::<2>();
    let units: Vec<u16> = pairs
        .iter()
        .map(|&pair| {
            if little {
                u16::from_le_bytes(pair)
            } else {
                u16::from_be_bytes(pair)
            }
        })
        .collect();
    String::from_utf16_lossy(&units)
}

fn latin1(b: &[u8]) -> String {
    b.iter().map(|&c| char::from(c)).collect()
}

/// Index just past the end of a string in `encoding` that starts at `o`.
fn skip_string(b: &[u8], o: usize, encoding: u8) -> usize {
    if encoding == 1 || encoding == 2 {
        let mut i = o;
        while i.saturating_add(1) < b.len() {
            if u8_at(b, i) == 0 && u8_at(b, i + 1) == 0 {
                return i + 2;
            }
            i += 2;
        }
        return b.len();
    }
    match b
        .get(o..)
        .and_then(|rest| rest.iter().position(|&c| c == 0))
    {
        Some(zero) => o + zero + 1,
        None => b.len(),
    }
}

/// Reads an ID3v2 tag at `start`; an empty [`Id3`] when there is none.
pub(crate) fn read_id3(src: &dyn ByteSource, start: u64) -> io::Result<Id3> {
    let h = src.read(start, 10)?;
    let version = u8_at(&h, 3);
    if h.len() < 10 || !has(&h, 0, b"ID3") || !(2..=4).contains(&version) {
        return Ok(Id3::default());
    }
    let flags = u8_at(&h, 5);
    let body_size = u64::from(syncsafe(&h, 6));
    let footer = if flags & 0x10 != 0 { 10 } else { 0 };
    let mut out = Id3 {
        size: 10 + body_size + footer,
        ..Id3::default()
    };
    // Unsynchronised tags would need un-escaping first; they are rare, so only their size counts.
    if flags & 0x80 != 0 {
        return Ok(out);
    }
    let b = src.read(at(start, 10u64), body_size.min(MAX_ID3_READ))?;
    let mut pos: usize = 0;
    if flags & 0x40 != 0 {
        pos = if version == 4 {
            syncsafe(&b, 0) as usize
        } else {
            (u32be(&b, 0) as usize).saturating_add(4)
        };
    }
    let (id_len, head_len) = if version == 2 { (3, 6) } else { (4, 10) };
    for _ in 0..512 {
        if pos.saturating_add(head_len) > b.len() {
            break;
        }
        let id = sub(&b, pos, pos + id_len);
        if !id
            .iter()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
        {
            break;
        }
        let len = match version {
            2 => {
                (usize::from(u8_at(&b, pos + 3)) << 16)
                    | (usize::from(u8_at(&b, pos + 4)) << 8)
                    | usize::from(u8_at(&b, pos + 5))
            }
            4 => syncsafe(&b, pos + 4) as usize,
            _ => u32be(&b, pos + 4) as usize,
        };
        let start_of_frame = pos + head_len;
        let frame = sub(&b, start_of_frame, start_of_frame.saturating_add(len));
        let encoding = u8_at(frame, 0);
        if (id == b"TIT2" || id == b"TT2") && frame.len() > 1 && out.title.is_none() {
            let text = decode_text(sub(frame, 1, frame.len()), encoding);
            out.title = (!text.is_empty()).then_some(text);
        } else if (id == b"APIC" || id == b"PIC") && frame.len() > 4 && out.cover.is_none() {
            let (mime, mut o) = if id == b"PIC" {
                let png = ascii(frame, 1, 4).eq_ignore_ascii_case("PNG");
                (if png { "image/png" } else { "image/jpeg" }.to_owned(), 4)
            } else {
                match sub(frame, 1, frame.len()).iter().position(|&c| c == 0) {
                    Some(zero) => (ascii(frame, 1, zero + 1).to_lowercase(), zero + 2),
                    None => (String::new(), frame.len()),
                }
            };
            o += 1; // picture type
            o = skip_string(frame, o, encoding);
            let length = frame.len().saturating_sub(o);
            // Only usable when the whole picture lies inside what was read.
            if length > 0 && start_of_frame.saturating_add(len) <= b.len() {
                let offset = at(at(start, 10u64), (start_of_frame + o) as u64);
                let mime = if mime.contains("png") {
                    "image/png"
                } else {
                    "image/jpeg"
                };
                out.cover = Some(CoverRef {
                    offset,
                    length: length as u64,
                    mime,
                });
            }
        }
        if len == 0 {
            break;
        }
        pos = start_of_frame.saturating_add(len);
    }
    Ok(out)
}

// ---- MP3 --------------------------------------------------------------------------------------------

/// kbit/s by MPEG-1 (row 0..3) or MPEG-2 (row 3..6) and layer 1 to 3, then the bit rate index.
const BITRATES: [[u32; 15]; 6] = [
    [
        0, 32, 64, 96, 128, 160, 192, 224, 256, 288, 320, 352, 384, 416, 448,
    ],
    [
        0, 32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384,
    ],
    [
        0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
    ],
    [
        0, 32, 48, 56, 64, 80, 96, 112, 128, 144, 160, 176, 192, 224, 256,
    ],
    [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160],
    [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160],
];

/// Sample rates by version bits (3 = MPEG-1, 2 = MPEG-2, 0 = MPEG-2.5).
fn sample_rate(version: u8, index: u8) -> Option<u32> {
    let rates: &[u32] = match version {
        0 => &[11025, 12000, 8000],
        2 => &[22050, 24000, 16000],
        3 => &[44100, 48000, 32000],
        _ => &[],
    };
    rates.get(usize::from(index)).copied()
}

/// One MPEG audio frame header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MpegFrame {
    /// 3 = MPEG-1, 2 = MPEG-2, 0 = MPEG-2.5.
    pub version: u8,
    pub layer: u8,
    /// kbit/s.
    pub bitrate: u32,
    pub sample_rate: u32,
    pub channels: u32,
    /// Bytes of the whole frame.
    pub length: usize,
    pub samples: u32,
    pub mono: bool,
}

/// The MPEG audio frame header at `o`, if there is a valid one.
pub(crate) fn mpeg_frame(b: &[u8], o: usize) -> Option<MpegFrame> {
    let (b0, b1, b2, b3) = (
        u8_at(b, o),
        u8_at(b, o.saturating_add(1)),
        u8_at(b, o.saturating_add(2)),
        u8_at(b, o.saturating_add(3)),
    );
    if o.saturating_add(4) > b.len() || b0 != 0xff || b1 & 0xe0 != 0xe0 {
        return None;
    }
    let version = (b1 >> 3) & 3;
    let layer_bits = (b1 >> 1) & 3;
    let bitrate_index = b2 >> 4;
    let rate_index = (b2 >> 2) & 3;
    if version == 1 || layer_bits == 0 || bitrate_index == 0 || bitrate_index == 15 {
        return None;
    }
    let layer = 4 - layer_bits;
    let row = usize::from(layer - 1) + if version == 3 { 0 } else { 3 };
    let bitrate = *BITRATES.get(row)?.get(usize::from(bitrate_index))?;
    let sample_rate = sample_rate(version, rate_index)?;
    let padding = u32::from((b2 >> 1) & 1);
    let mono = b3 >> 6 == 3;
    let (length, samples) = if layer == 1 {
        (((12 * bitrate * 1000) / sample_rate + padding) * 4, 384)
    } else {
        let low = layer == 3 && version != 3;
        let factor = if low { 72 } else { 144 };
        let samples = if low { 576 } else { 1152 };
        ((factor * bitrate * 1000) / sample_rate + padding, samples)
    };
    if length < 4 {
        return None;
    }
    Some(MpegFrame {
        version,
        layer,
        bitrate,
        sample_rate,
        channels: if mono { 1 } else { 2 },
        length: length as usize,
        samples,
        mono,
    })
}

/// MPEG audio (mostly MP3), after an optional ID3 tag.
pub(crate) fn parse_mp3(src: &dyn ByteSource) -> io::Result<Option<ProbeInfo>> {
    let id3 = read_id3(src, 0)?;
    let b = src.read(id3.size, 128 * 1024)?;
    let mut found = None;
    for i in 0..b.len().saturating_sub(3) {
        let Some(frame) = mpeg_frame(&b, i) else {
            continue;
        };
        let next = i.saturating_add(frame.length);
        // A second header right behind the first makes a false sync very unlikely.
        if next.saturating_add(4) <= b.len() && mpeg_frame(&b, next).is_none() {
            continue;
        }
        found = Some((i, frame));
        break;
    }
    let Some((first, frame)) = found else {
        return Ok(None);
    };
    let mut info = ProbeInfo::empty(Container::Mp3, MediaKind::Audio, "audio/mpeg");
    info.title = id3.title;
    info.cover = id3.cover;
    let codec = match frame.layer {
        3 => "mp3",
        2 => "mp2",
        _ => "mp1",
    };
    info.audio.push(AudioStream {
        index: Some(0),
        codec: Some(codec.into()),
        channels: Some(frame.channels),
        ..AudioStream::default()
    });
    let side = match (frame.version == 3, frame.mono) {
        (true, true) => 17,
        (true, false) => 32,
        (false, true) => 9,
        (false, false) => 17,
    };
    let xing = first + 4 + side;
    let tag = ascii(&b, xing, xing + 4);
    let per_second = f64::from(frame.sample_rate);
    if (tag == "Xing" || tag == "Info") && u32be(&b, xing + 4) & 1 != 0 {
        let frames = f64::from(u32be(&b, xing + 8));
        info.duration_sec = positive(frames * f64::from(frame.samples) / per_second);
    } else if has(&b, first + 36, b"VBRI") {
        let frames = f64::from(u32be(&b, first + 36 + 14));
        info.duration_sec = positive(frames * f64::from(frame.samples) / per_second);
    }
    if info.duration_sec.is_none() {
        // Without a VBR header: the size of the sound at the bit rate of the first frame.
        let size = src.size();
        let tail = if size >= 128 {
            src.read(size - 128, 3)?
        } else {
            Vec::new()
        };
        let trailer = if has(&tail, 0, b"TAG") { 128.0 } else { 0.0 };
        let bytes = size as f64 - id3.size as f64 - first as f64 - trailer;
        info.duration_sec = positive(bytes * 8.0 / (f64::from(frame.bitrate) * 1000.0));
    }
    Ok(Some(info))
}

// ---- FLAC -------------------------------------------------------------------------------------------

/// The fields of a FLAC STREAMINFO block at `o`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct StreamInfo {
    pub rate: u32,
    pub channels: u32,
    pub samples: u64,
}

pub(crate) fn stream_info(b: &[u8], o: usize) -> StreamInfo {
    let byte = |i: usize| u8_at(b, o.saturating_add(i));
    let rate =
        (u32::from(byte(10)) << 12) | (u32::from(byte(11)) << 4) | (u32::from(byte(12)) >> 4);
    let channels = u32::from((byte(12) >> 1) & 7) + 1;
    let samples = (u64::from(byte(13) & 0x0f) << 32) | u64::from(u32be(b, o.saturating_add(14)));
    StreamInfo {
        rate,
        channels,
        samples,
    }
}

/// The TITLE of a Vorbis comment block.
fn vorbis_title(b: &[u8]) -> Option<String> {
    let mut pos = (u32le(b, 0) as usize).saturating_add(4);
    let count = u32le(b, pos);
    pos = pos.saturating_add(4);
    for _ in 0..count.min(1024) {
        if pos.saturating_add(4) > b.len() {
            break;
        }
        let len = u32le(b, pos) as usize;
        let start = pos + 4;
        let text = String::from_utf8_lossy(sub(b, start, start.saturating_add(len)));
        pos = start.saturating_add(len);
        if let Some(eq) = text.find('=')
            && eq > 0
            && text
                .get(..eq)
                .is_some_and(|k| k.eq_ignore_ascii_case("TITLE"))
        {
            let value = text.get(eq + 1..).unwrap_or_default().trim();
            return (!value.is_empty()).then(|| value.to_owned());
        }
    }
    None
}

/// FLAC, also behind an ID3 tag.
pub(crate) fn parse_flac(src: &dyn ByteSource) -> io::Result<Option<ProbeInfo>> {
    let id3 = read_id3(src, 0)?;
    let mut pos = id3.size;
    if !has(&src.read(pos, 4)?, 0, b"fLaC") {
        return Ok(None);
    }
    pos = at(pos, 4u64);
    let mut info = ProbeInfo::empty(Container::Flac, MediaKind::Audio, "audio/flac");
    info.title = id3.title;
    info.cover = id3.cover;
    let mut found = false;
    for _ in 0..128 {
        if at(pos, 4u64) > src.size() {
            break;
        }
        let h = src.read(pos, 4)?;
        if h.len() < 4 {
            break;
        }
        let last = u8_at(&h, 0) & 0x80 != 0;
        let kind = u8_at(&h, 0) & 0x7f;
        let len = (u64::from(u8_at(&h, 1)) << 16)
            | (u64::from(u8_at(&h, 2)) << 8)
            | u64::from(u8_at(&h, 3));
        let start = at(pos, 4u64);
        if kind == 0 && len >= 34 {
            let s = stream_info(&src.read(start, 34)?, 0);
            info.audio.push(AudioStream {
                index: Some(0),
                codec: Some("flac".into()),
                channels: Some(s.channels),
                ..AudioStream::default()
            });
            if s.rate > 0 && s.samples > 0 {
                info.duration_sec = Some(s.samples as f64 / f64::from(s.rate));
            }
            found = true;
        } else if kind == 4 && info.title.is_none() {
            info.title = vorbis_title(&src.read(start, len.min(1024 * 1024))?);
        } else if kind == 6 && info.cover.is_none() {
            let p = src.read(start, len.min(4096))?;
            let mime_len = u32be(&p, 4) as usize;
            let mime = ascii(&p, 8, 8usize.saturating_add(mime_len)).to_lowercase();
            let desc_len = u32be(&p, 8usize.saturating_add(mime_len)) as usize;
            let data_len_at = 8usize
                .saturating_add(mime_len)
                .saturating_add(4)
                .saturating_add(desc_len)
                .saturating_add(16);
            let data_len = u32be(&p, data_len_at) as usize;
            let data_at = data_len_at.saturating_add(4);
            if data_at <= p.len() && data_len > 0 && data_at.saturating_add(data_len) as u64 <= len
            {
                info.cover = Some(CoverRef {
                    offset: at(start, data_at as u64),
                    length: data_len as u64,
                    mime: if mime.contains("png") {
                        "image/png"
                    } else {
                        "image/jpeg"
                    },
                });
            }
        }
        pos = at(start, len);
        if last {
            break;
        }
    }
    Ok(found.then_some(info))
}

// ---- WAV --------------------------------------------------------------------------------------------

fn wav_codec(tag: u16, bits: u16) -> Option<&'static str> {
    Some(match tag {
        1 => match bits {
            8 => "pcm_u8",
            24 => "pcm_s24le",
            32 => "pcm_s32le",
            _ => "pcm_s16le",
        },
        3 if bits == 64 => "pcm_f64le",
        3 => "pcm_f32le",
        6 => "pcm_alaw",
        7 => "pcm_mulaw",
        0x11 => "adpcm_ima_wav",
        0x55 => "mp3",
        0x50 => "mp2",
        0x2000 => "ac3",
        0x2001 => "dts",
        0xff => "aac",
        _ => return None,
    })
}

/// RIFF and RF64 WAVE files.
pub(crate) fn parse_wav(src: &dyn ByteSource) -> io::Result<Option<ProbeInfo>> {
    let h = src.read(0, 12)?;
    if !(has(&h, 0, b"RIFF") || has(&h, 0, b"RF64")) || !has(&h, 8, b"WAVE") {
        return Ok(None);
    }
    let mut info = ProbeInfo::empty(Container::Wav, MediaKind::Audio, "audio/wav");
    let mut pos: u64 = 12;
    let mut byte_rate: u32 = 0;
    let mut data_size: Option<u64> = None;
    let mut ds64: u64 = 0;
    let mut have_format = false;
    for _ in 0..256 {
        if at(pos, 8u64) > src.size() {
            break;
        }
        let c = src.read(pos, 8)?;
        if c.len() < 8 {
            break;
        }
        let size = u64::from(u32le(&c, 4));
        if has(&c, 0, b"fmt ") {
            let f = src.read(at(pos, 8u64), size.min(64))?;
            let mut tag = u16le(&f, 0);
            let channels = u16le(&f, 2);
            byte_rate = u32le(&f, 8);
            let bits = u16le(&f, 14);
            if tag == 0xfffe && f.len() >= 26 {
                tag = u16le(&f, 24);
            }
            info.audio.push(AudioStream {
                index: Some(0),
                codec: wav_codec(tag, bits).map(str::to_owned),
                channels: nonzero(channels),
                ..AudioStream::default()
            });
            have_format = true;
        } else if has(&c, 0, b"ds64") {
            ds64 = u64le(&src.read(at(pos, 8u64), 16)?, 8);
        } else if has(&c, 0, b"data") {
            data_size = Some(if size == 0xffff_ffff && ds64 > 0 {
                ds64
            } else {
                size
            });
            break;
        }
        pos = at(at(pos, 8u64), size + (size & 1));
    }
    if !have_format {
        return Ok(None);
    }
    if let Some(data) = data_size
        && byte_rate > 0
    {
        let available = src.size().saturating_sub(at(pos, 8u64));
        info.duration_sec = positive(data.min(available) as f64 / f64::from(byte_rate));
    }
    Ok(Some(info))
}

// ---- Ogg --------------------------------------------------------------------------------------------

struct OggStream {
    serial: u32,
    codec: &'static str,
    channels: Option<u32>,
    rate: u32,
    preskip: u32,
    video: bool,
}

struct OggPage<'a> {
    header_type: u8,
    granule: i64,
    serial: u32,
    first_packet: &'a [u8],
    end: usize,
}

fn ogg_page(b: &[u8], o: usize) -> Option<OggPage<'_>> {
    if !has(b, o, b"OggS") || u8_at(b, o + 4) != 0 {
        return None;
    }
    let segments = usize::from(u8_at(b, o + 26));
    let table_end = o + 27 + segments;
    if table_end > b.len() {
        return None;
    }
    let mut total = 0usize;
    let mut first = None;
    for lace in sub(b, o + 27, table_end) {
        total += usize::from(*lace);
        if first.is_none() && *lace < 255 {
            first = Some(total);
        }
    }
    let low = i64::from(u32le(b, o + 6));
    let high = i64::from(u32le(b, o + 10) as i32);
    Some(OggPage {
        header_type: u8_at(b, o + 5),
        granule: high * (1 << 32) + low,
        serial: u32le(b, o + 14),
        first_packet: sub(b, table_end, table_end + first.unwrap_or(total)),
        end: table_end + total,
    })
}

fn identify(serial: u32, p: &[u8]) -> Option<OggStream> {
    let sound = |codec, channels, rate, preskip| OggStream {
        serial,
        codec,
        channels: nonzero(channels),
        rate,
        preskip,
        video: false,
    };
    if has(p, 0, b"\x01vorbis") {
        return Some(sound("vorbis", u32::from(u8_at(p, 11)), u32le(p, 12), 0));
    }
    if has(p, 0, b"OpusHead") {
        let preskip = u32::from(u16le(p, 10));
        return Some(sound("opus", u32::from(u8_at(p, 9)), 48000, preskip));
    }
    if has(p, 0, b"\x7fFLAC") && has(p, 9, b"fLaC") {
        let s = stream_info(p, 17);
        return Some(sound("flac", s.channels, s.rate, 0));
    }
    if has(p, 0, b"\x80theora") {
        return Some(OggStream {
            serial,
            codec: "theora",
            channels: None,
            rate: 0,
            preskip: 0,
            video: true,
        });
    }
    if has(p, 0, b"Speex   ") {
        return Some(sound("speex", u32le(p, 48), u32le(p, 36), 0));
    }
    None
}

/// Ogg with Vorbis, Opus, FLAC, Speex or Theora. The duration is the granule position of the
/// last page.
pub(crate) fn parse_ogg(src: &dyn ByteSource) -> io::Result<Option<ProbeInfo>> {
    let b = src.read(0, 64 * 1024)?;
    let mut streams: Vec<OggStream> = Vec::new();
    let mut pos = 0;
    for _ in 0..16 {
        let Some(page) = ogg_page(&b, pos) else { break };
        if page.header_type & 2 == 0 {
            break;
        }
        if let Some(s) = identify(page.serial, page.first_packet) {
            streams.push(s);
        }
        pos = page.end;
    }
    let video = streams.iter().position(|s| s.video);
    let audio = streams.iter().position(|s| !s.video);
    if streams.is_empty() {
        return Ok(None);
    }
    // The sound sets the duration, or else the first stream.
    let timed = audio.unwrap_or(0);
    let (kind, mime) = if video.is_some() {
        (MediaKind::Video, "video/ogg")
    } else {
        (MediaKind::Audio, "audio/ogg")
    };
    let mut info = ProbeInfo::empty(Container::Ogg, kind, mime);
    if let Some(v) = video.and_then(|i| Some((i, streams.get(i)?))) {
        info.video = Some(crate::formats::VideoStream {
            index: u32::try_from(v.0).ok(),
            codec: Some(v.1.codec.into()),
            ..Default::default()
        });
    }
    if let Some((i, a)) = audio.and_then(|i| Some((i, streams.get(i)?))) {
        info.audio.push(AudioStream {
            index: u32::try_from(i).ok(),
            codec: Some(a.codec.into()),
            channels: a.channels,
            ..AudioStream::default()
        });
    }
    if let Some(timed) = streams.get(timed)
        && timed.rate > 0
    {
        let size = src.size();
        let tail = src.read(size.saturating_sub(64 * 1024), 64 * 1024)?;
        for i in (0..tail.len().saturating_sub(26)).rev() {
            if u8_at(&tail, i) != 0x4f || !has(&tail, i, b"OggS") {
                continue;
            }
            let Some(page) = ogg_page(&tail, i) else {
                continue;
            };
            if page.serial != timed.serial || page.granule < 0 {
                continue;
            }
            let samples = (page.granule - i64::from(timed.preskip)) as f64;
            info.duration_sec = positive(samples / f64::from(timed.rate));
            break;
        }
    }
    Ok(Some(info))
}

// ---- ADTS AAC ---------------------------------------------------------------------------------------

const AAC_RATES: [u32; 13] = [
    96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
];

fn adts_sync(b: &[u8], o: usize) -> bool {
    u8_at(b, o) == 0xff && u8_at(b, o.saturating_add(1)) & 0xf6 == 0xf0
}

/// Raw AAC with ADTS headers. The duration is estimated from the first 400 frames.
pub(crate) fn parse_adts(src: &dyn ByteSource) -> io::Result<Option<ProbeInfo>> {
    let id3 = read_id3(src, 0)?;
    let b = src.read(id3.size, 256 * 1024)?;
    if b.len() < 7 || !adts_sync(&b, 0) {
        return Ok(None);
    }
    let Some(&rate) = AAC_RATES.get(usize::from((u8_at(&b, 2) >> 2) & 0xf)) else {
        return Ok(None);
    };
    let config = u32::from(((u8_at(&b, 2) & 1) << 2) | (u8_at(&b, 3) >> 6));
    let mut pos = 0usize;
    let mut frames = 0u32;
    while pos.saturating_add(7) <= b.len() && frames < 400 {
        if !adts_sync(&b, pos) {
            break;
        }
        let len = (usize::from(u8_at(&b, pos + 3) & 3) << 11)
            | (usize::from(u8_at(&b, pos + 4)) << 3)
            | (usize::from(u8_at(&b, pos + 5)) >> 5);
        if len < 7 {
            break;
        }
        pos += len;
        frames += 1;
    }
    let mut info = ProbeInfo::empty(Container::Aac, MediaKind::Audio, "audio/aac");
    info.title = id3.title;
    info.audio.push(AudioStream {
        index: Some(0),
        codec: Some("aac".into()),
        channels: if config == 7 {
            Some(8)
        } else {
            nonzero(config)
        },
        ..AudioStream::default()
    });
    if frames > 0 {
        let average = pos.min(b.len()) as f64 / f64::from(frames);
        let bytes = src.size().saturating_sub(id3.size) as f64;
        info.duration_sec = positive(bytes / average * 1024.0 / f64::from(rate));
    }
    Ok(Some(info))
}
