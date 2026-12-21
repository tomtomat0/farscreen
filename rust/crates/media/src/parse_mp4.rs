//! ISO base media (MP4, M4A, MOV, 3GP): walks box headers with small reads and only loads the
//! boxes it needs (mvhd, tkhd, mdhd, hdlr, stsd, ilst), never the sample tables.

#![deny(clippy::indexing_slicing)]

use crate::formats::{AudioStream, Container, CoverRef, ProbeInfo, SubtitleStream, VideoStream};
use crate::languages::normalize_language;
use crate::source::{
    ByteSource, ascii, at, has, nonzero, positive, sub, u8_at, u16be, u32be, u64be,
};
use farscreen_model::MediaKind;
use std::io;

#[derive(Debug, Clone)]
struct BoxRef {
    kind: [u8; 4],
    /// Start of the payload.
    body: u64,
    end: u64,
}

const MAX_TOP_LEVEL: usize = 4096;
const MAX_CHILDREN: usize = 512;

/// Major brands of HEIF pictures, which nothing we send to can show.
pub(crate) const HEIF_BRANDS: &[&str] = &[
    "heic", "heix", "heim", "heis", "hevc", "hevx", "mif1", "msf1", "avif", "avis",
];

fn four(b: &[u8], o: usize) -> [u8; 4] {
    [
        u8_at(b, o),
        u8_at(b, o + 1),
        u8_at(b, o + 2),
        u8_at(b, o + 3),
    ]
}

/// Children of the byte range `[start, end)`, at most `limit`. Stops quietly at damaged headers.
fn children(src: &dyn ByteSource, start: u64, end: u64, limit: usize) -> io::Result<Vec<BoxRef>> {
    let mut out = Vec::new();
    let end = end.min(src.size());
    let mut pos = start;
    while at(pos, 8u64) <= end && out.len() < limit {
        let h = src.read(pos, 16)?;
        if h.len() < 8 {
            break;
        }
        let mut size = u64::from(u32be(&h, 0));
        let kind = four(&h, 4);
        let mut header = 8;
        if size == 1 {
            if h.len() < 16 {
                break;
            }
            size = u64be(&h, 8);
            header = 16;
        } else if size == 0 {
            size = end - pos;
        }
        if size < header {
            break;
        }
        out.push(BoxRef {
            kind,
            body: pos + header,
            end: end.min(at(pos, size)),
        });
        pos = at(pos, size);
    }
    Ok(out)
}

fn body(src: &dyn ByteSource, b: &BoxRef, max: u64) -> io::Result<Vec<u8>> {
    src.read(b.body, b.end.saturating_sub(b.body).min(max))
}

/// Sub-boxes inside a loaded payload.
fn inner(b: &[u8], start: usize, limit: usize) -> Vec<([u8; 4], &[u8])> {
    let mut out = Vec::new();
    let mut pos = start;
    while pos.saturating_add(8) <= b.len() && out.len() < limit {
        let mut size = u32be(b, pos) as usize;
        let mut header = 8;
        if size == 1 {
            size = usize::try_from(u64be(b, pos + 8)).unwrap_or(usize::MAX);
            header = 16;
        } else if size == 0 {
            size = b.len() - pos;
        }
        if size < header {
            break;
        }
        let end = pos.saturating_add(size);
        out.push((four(b, pos + 4), sub(b, pos + header, end)));
        pos = end;
    }
    out
}

fn find<'a>(boxes: &'a [BoxRef], kind: &[u8; 4]) -> Option<&'a BoxRef> {
    boxes.iter().find(|b| &b.kind == kind)
}

/// The major brand of the `ftyp` box, if the file starts with one.
fn major_brand(src: &dyn ByteSource) -> io::Result<Option<String>> {
    let h = src.read(0, 64)?;
    if h.len() < 12 || !has(&h, 4, b"ftyp") {
        return Ok(None);
    }
    Ok(Some(ascii(&h, 8, 12)))
}

/// True when the first box looks like an ISO BMFF file (ftyp, or a QuickTime file starting with
/// moov, mdat, wide or free).
pub(crate) fn looks_like_iso_bmff(head: &[u8]) -> bool {
    let kind = four(head, 4);
    let known: [&[u8; 4]; 7] = [
        b"ftyp", b"moov", b"mdat", b"wide", b"free", b"skip", b"pnot",
    ];
    known.contains(&&kind) && u32be(head, 0) >= 8
}

#[derive(Default)]
struct TrackInfo {
    handler: [u8; 4],
    language: Option<String>,
    sample_type: Option<[u8; 4]>,
    video: Option<VideoStream>,
    audio: Option<AudioStream>,
    tkhd_width: Option<u32>,
    tkhd_height: Option<u32>,
    duration_sec: Option<f64>,
}

/// Time scale and duration of mvhd, mdhd or mehd-like payloads.
fn scaled(b: &[u8]) -> (u32, u64) {
    if u8_at(b, 0) == 1 {
        (u32be(b, 20), u64be(b, 24))
    } else {
        (u32be(b, 12), u64::from(u32be(b, 16)))
    }
}

fn mdhd_info(b: &[u8], info: &mut TrackInfo) {
    let (timescale, duration) = scaled(b);
    let packed = if u8_at(b, 0) == 1 {
        u16be(b, 32)
    } else {
        u16be(b, 20)
    };
    if packed != 0 && packed != 0x7fff {
        let code: String = [10, 5, 0]
            .iter()
            .map(|shift| char::from((((packed >> shift) & 31) as u8).wrapping_add(0x60)))
            .collect();
        if code.bytes().all(|c| c.is_ascii_lowercase()) {
            info.language = normalize_language(Some(&code));
        }
    }
    if timescale > 0 {
        info.duration_sec = positive(duration as f64 / f64::from(timescale));
    }
}

const AC3_CHANNELS: [u32; 8] = [2, 1, 2, 3, 3, 4, 4, 5];

/// Reads bits, most significant first; zeros past the end.
pub(crate) struct Bits<'a> {
    b: &'a [u8],
    pos: usize,
}

impl<'a> Bits<'a> {
    pub(crate) fn new(b: &'a [u8]) -> Self {
        Self { b, pos: 0 }
    }

    pub(crate) fn read(&mut self, n: u32) -> u32 {
        let mut v: u32 = 0;
        for _ in 0..n {
            let byte = u8_at(self.b, self.pos >> 3);
            v = (v << 1) | u32::from((byte >> (7 - (self.pos & 7))) & 1);
            self.pos += 1;
        }
        v
    }
}

#[derive(Default)]
struct Esds {
    object_type: Option<u8>,
    channels: Option<u32>,
}

/// MPEG-4 descriptor walk inside esds: object type and the channels of AudioSpecificConfig.
fn parse_esds(b: &[u8]) -> Esds {
    let mut pos = 4; // version and flags
    let mut out = Esds::default();
    for _ in 0..8 {
        if pos >= b.len() {
            break;
        }
        let tag = u8_at(b, pos);
        pos += 1;
        let mut len = 0usize;
        for _ in 0..4 {
            if pos >= b.len() {
                break;
            }
            let c = u8_at(b, pos);
            pos += 1;
            len = (len << 7) | usize::from(c & 0x7f);
            if c & 0x80 == 0 {
                break;
            }
        }
        match tag {
            0x03 => {
                let flags = u8_at(b, pos + 2);
                pos += 3;
                if flags & 0x80 != 0 {
                    pos += 2;
                }
                if flags & 0x40 != 0 {
                    pos += 1 + usize::from(u8_at(b, pos));
                }
                if flags & 0x20 != 0 {
                    pos += 2;
                }
            }
            0x04 => {
                out.object_type = Some(u8_at(b, pos));
                pos += 13;
            }
            0x05 => {
                let mut bits = Bits::new(sub(b, pos, pos.saturating_add(len)));
                let aot = bits.read(5);
                if aot == 31 {
                    bits.read(6);
                }
                if bits.read(4) == 15 {
                    bits.read(24);
                }
                let config = bits.read(4);
                if (1..=6).contains(&config) {
                    out.channels = Some(config);
                } else if config == 7 {
                    out.channels = Some(8);
                }
                return out;
            }
            _ => pos = pos.saturating_add(len),
        }
    }
    out
}

fn ac3_channels(acmod: u32) -> u32 {
    AC3_CHANNELS.get(acmod as usize).copied().unwrap_or(2)
}

fn parse_dac3(b: &[u8]) -> Option<u32> {
    if b.len() < 3 {
        return None;
    }
    let mut bits = Bits::new(b);
    bits.read(2 + 5 + 3);
    let acmod = bits.read(3);
    let lfe = bits.read(1);
    Some(ac3_channels(acmod) + lfe)
}

fn parse_dec3(b: &[u8]) -> Option<u32> {
    if b.len() < 5 {
        return None;
    }
    let mut bits = Bits::new(b);
    bits.read(13);
    bits.read(3); // num_ind_sub - 1
    bits.read(2 + 5 + 1 + 1 + 3);
    let acmod = bits.read(3);
    let lfe = bits.read(1);
    bits.read(3);
    let deps = bits.read(4);
    let mut extra = 0;
    if deps > 0 {
        let loc = bits.read(9);
        let weights = [2, 2, 1, 1, 2, 2, 2, 1, 1];
        for (i, weight) in weights.iter().enumerate() {
            if loc & (1 << (8 - i)) != 0 {
                extra += weight;
            }
        }
    }
    Some(ac3_channels(acmod) + lfe + extra)
}

fn video_codec(kind: &[u8; 4]) -> Option<&'static str> {
    Some(match kind {
        b"avc1" | b"avc3" => "h264",
        b"hvc1" | b"hev1" | b"dvh1" | b"dvhe" => "hevc",
        b"av01" => "av1",
        b"vp09" => "vp9",
        b"vp08" => "vp8",
        b"mp4v" => "mpeg4",
        b"jpeg" | b"mjpa" => "mjpeg",
        b"apcn" | b"apch" | b"apcs" | b"apco" | b"ap4h" => "prores",
        b"s263" | b"h263" => "h263",
        _ => return None,
    })
}

fn audio_codec(kind: &[u8; 4]) -> Option<&'static str> {
    Some(match kind {
        b"mp4a" => "aac",
        b"ac-3" => "ac3",
        b"ec-3" => "eac3",
        b"Opus" => "opus",
        b"fLaC" => "flac",
        b"alac" => "alac",
        b".mp3" => "mp3",
        b"sowt" | b"lpcm" => "pcm_s16le",
        b"twos" => "pcm_s16be",
        b"ulaw" => "pcm_mulaw",
        b"alaw" => "pcm_alaw",
        b"samr" => "amr_nb",
        _ => return None,
    })
}

fn subtitle_codec(kind: &[u8; 4]) -> Option<&'static str> {
    Some(match kind {
        b"tx3g" | b"text" => "mov_text",
        b"wvtt" => "webvtt",
        b"c608" => "eia_608",
        b"stpp" => "ttml",
        _ => return None,
    })
}

fn owned(codec: Option<&'static str>) -> Option<String> {
    codec.map(str::to_owned)
}

fn parse_stsd(b: &[u8], info: &mut TrackInfo) {
    // version and flags, entry count, then the first sample entry box.
    let Some(&(kind, e)) = inner(b, 8, 1).first() else {
        return;
    };
    info.sample_type = Some(kind);
    match &info.handler {
        b"vide" => {
            let mut video = VideoStream {
                codec: owned(video_codec(&kind)),
                width: nonzero(u16be(e, 24)),
                height: nonzero(u16be(e, 26)),
                ..VideoStream::default()
            };
            for (child, body) in inner(e, 78, 64) {
                let high = match &child {
                    b"avcC" => [110, 122, 244].contains(&u8_at(body, 1)),
                    b"hvcC" => u8_at(body, 1) & 0x1f == 2,
                    // version and flags (4), profile, level, then the bit depth in 4 bits.
                    b"vpcC" => (u8_at(body, 6) >> 4) > 8,
                    _ => false,
                };
                video.high_bit_depth |= high;
            }
            info.video = Some(video);
        }
        b"soun" => {
            let version = u16be(e, 8);
            let mut channels = u32::from(u16be(e, 16));
            let mut child_start = 28;
            if version == 1 {
                child_start = 44;
            } else if version == 2 {
                channels = u32be(e, 40);
                child_start = 64;
            }
            let mut audio = AudioStream {
                codec: owned(audio_codec(&kind)),
                channels: nonzero(channels),
                ..AudioStream::default()
            };
            for (child, body) in inner(e, child_start, 64) {
                match &child {
                    b"esds" => {
                        let esds = parse_esds(body);
                        match esds.object_type {
                            Some(0x69 | 0x6b) => audio.codec = owned(Some("mp3")),
                            Some(0xa5) => audio.codec = owned(Some("ac3")),
                            Some(0xa6) => audio.codec = owned(Some("eac3")),
                            _ => {}
                        }
                        if esds.channels.is_some() {
                            audio.channels = esds.channels;
                        }
                    }
                    b"dac3" => audio.channels = parse_dac3(body).or(audio.channels),
                    b"dec3" => audio.channels = parse_dec3(body).or(audio.channels),
                    b"dOps" => audio.channels = nonzero(u8_at(body, 1)).or(audio.channels),
                    b"wave" => {
                        // QuickTime wraps esds in a 'wave' atom.
                        for (w, wbody) in inner(body, 0, 64) {
                            if &w == b"esds"
                                && let Some(channels) = parse_esds(wbody).channels
                            {
                                audio.channels = Some(channels);
                            }
                        }
                    }
                    _ => {}
                }
            }
            info.audio = Some(audio);
        }
        _ => {}
    }
}

fn parse_track(src: &dyn ByteSource, trak: &BoxRef) -> io::Result<Option<TrackInfo>> {
    let parts = children(src, trak.body, trak.end, MAX_CHILDREN)?;
    let mut info = TrackInfo::default();
    if let Some(tkhd) = find(&parts, b"tkhd") {
        let b = body(src, tkhd, 128)?;
        let v1 = u8_at(&b, 0) == 1;
        let fixed = |o: usize| nonzero((f64::from(u32be(&b, o)) / 65536.0).round() as u32);
        info.tkhd_width = fixed(if v1 { 88 } else { 76 });
        info.tkhd_height = fixed(if v1 { 92 } else { 80 });
    }
    let Some(mdia) = find(&parts, b"mdia") else {
        return Ok(None);
    };
    let m = children(src, mdia.body, mdia.end, MAX_CHILDREN)?;
    if let Some(hdlr) = find(&m, b"hdlr") {
        info.handler = four(&body(src, hdlr, 64)?, 8);
    }
    if let Some(mdhd) = find(&m, b"mdhd") {
        mdhd_info(&body(src, mdhd, 64)?, &mut info);
    }
    let Some(minf) = find(&m, b"minf") else {
        return Ok(Some(info));
    };
    let parts = children(src, minf.body, minf.end, MAX_CHILDREN)?;
    let Some(stbl) = find(&parts, b"stbl") else {
        return Ok(Some(info));
    };
    let parts = children(src, stbl.body, stbl.end, MAX_CHILDREN)?;
    if let Some(stsd) = find(&parts, b"stsd") {
        parse_stsd(&body(src, stsd, 256 * 1024)?, &mut info);
    }
    Ok(Some(info))
}

/// Title and cover from moov/udta/meta/ilst.
fn parse_metadata(src: &dyn ByteSource, udta: &BoxRef, info: &mut ProbeInfo) -> io::Result<()> {
    let parts = children(src, udta.body, udta.end, MAX_CHILDREN)?;
    let Some(meta) = find(&parts, b"meta") else {
        return Ok(());
    };
    // ISO meta is a full box (4 bytes version and flags); QuickTime's is not.
    let probe = src.read(meta.body, 12)?;
    let offset: u64 = if has(&probe, 4, b"hdlr") { 0 } else { 4 };
    let parts = children(src, at(meta.body, offset), meta.end, MAX_CHILDREN)?;
    let Some(ilst) = find(&parts, b"ilst") else {
        return Ok(());
    };
    for entry in children(src, ilst.body, ilst.end, 256)? {
        let title = &entry.kind == b"\xa9nam";
        if !title && &entry.kind != b"covr" {
            continue;
        }
        let data = children(src, entry.body, entry.end, 4)?;
        let Some(data) = find(&data, b"data") else {
            continue;
        };
        let head = src.read(data.body, 8)?;
        let kind = u32be(&head, 0) & 0xff_ffff;
        let value_start = at(data.body, 8u64);
        let length = data.end.saturating_sub(value_start);
        if title && length > 0 && length < 4096 {
            let text = String::from_utf8_lossy(&src.read(value_start, length)?)
                .trim()
                .to_owned();
            if !text.is_empty() {
                info.title = Some(text);
            }
        } else if !title && length > 0 && info.cover.is_none() {
            let mime = if kind == 14 {
                "image/png"
            } else {
                "image/jpeg"
            };
            info.cover = Some(CoverRef {
                offset: value_start,
                length,
                mime,
            });
        }
    }
    Ok(())
}

/// Parses an ISO BMFF file. `None` when it has no usable movie header.
pub(crate) fn parse_mp4(
    src: &dyn ByteSource,
    fallback_mime: &str,
) -> io::Result<Option<ProbeInfo>> {
    let top = children(src, 0, src.size(), MAX_TOP_LEVEL)?;
    let Some(moov) = find(&top, b"moov") else {
        return Ok(None);
    };
    let container = if major_brand(src)?.as_deref() == Some("qt  ") {
        Container::Mov
    } else {
        Container::Mp4
    };
    let parts = children(src, moov.body, moov.end, MAX_CHILDREN)?;
    let mut info = ProbeInfo::empty(container, MediaKind::Audio, fallback_mime);
    let mvhd = match find(&parts, b"mvhd") {
        Some(mvhd) => Some(body(src, mvhd, 64)?),
        None => None,
    };
    if let Some(m) = &mvhd {
        let (timescale, duration) = scaled(m);
        if timescale > 0 {
            info.duration_sec = positive(duration as f64 / f64::from(timescale));
        }
    }
    if info.duration_sec.is_none()
        && let (Some(mvex), Some(m)) = (find(&parts, b"mvex"), &mvhd)
    {
        let mvex = children(src, mvex.body, mvex.end, MAX_CHILDREN)?;
        if let Some(mehd) = find(&mvex, b"mehd") {
            let b = body(src, mehd, 16)?;
            let (timescale, _) = scaled(m);
            let duration = if u8_at(&b, 0) == 1 {
                u64be(&b, 4)
            } else {
                u64::from(u32be(&b, 4))
            };
            if timescale > 0 {
                info.duration_sec = positive(duration as f64 / f64::from(timescale));
            }
        }
    }
    let mut track_duration: f64 = 0.0;
    let traks = parts.iter().filter(|p| &p.kind == b"trak").take(64);
    for (index, trak) in (0u32..).zip(traks) {
        let Some(t) = parse_track(src, trak)? else {
            continue;
        };
        track_duration = track_duration.max(t.duration_sec.unwrap_or(0.0));
        match &t.handler {
            b"vide" => {
                if let Some(video) = t.video
                    && info.video.is_none()
                {
                    info.video = Some(VideoStream {
                        index: Some(index),
                        width: video.width.or(t.tkhd_width),
                        height: video.height.or(t.tkhd_height),
                        ..video
                    });
                }
            }
            b"soun" => {
                if let Some(audio) = t.audio {
                    info.audio.push(AudioStream {
                        index: Some(index),
                        language: t.language,
                        ..audio
                    });
                }
            }
            b"text" | b"sbtl" | b"subt" | b"clcp" => {
                let codec = t.sample_type.as_ref().and_then(subtitle_codec);
                info.subtitles.push(SubtitleStream {
                    index: Some(index),
                    codec: owned(codec),
                    language: t.language,
                    text: matches!(codec, Some("mov_text" | "webvtt")),
                    ..SubtitleStream::default()
                });
            }
            _ => {}
        }
    }
    if info.duration_sec.is_none() && track_duration > 0.0 {
        info.duration_sec = Some(track_duration);
    }
    if let Some(udta) = find(&parts, b"udta") {
        parse_metadata(src, udta, &mut info)?;
    }
    if info.video.is_none() && info.audio.is_empty() {
        return Ok(None);
    }
    info.kind = if info.video.is_some() {
        MediaKind::Video
    } else {
        MediaKind::Audio
    };
    info.mime = crate::formats::mime_for(container, info.kind, fallback_mime);
    Ok(Some(info))
}
