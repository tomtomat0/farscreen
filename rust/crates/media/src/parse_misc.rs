//! Header readers for MPEG transport streams, AVI and still pictures.

#![deny(clippy::indexing_slicing)]

use crate::formats::{AudioStream, Container, ProbeInfo, SubtitleStream, VideoStream};
use crate::languages::normalize_language;
use crate::source::{
    ByteSource, ascii, has, i32le, nonzero, positive, sub, u8_at, u16be, u16le, u32be, u32le,
};
use farscreen_model::MediaKind;
use std::io;

// ---- MPEG-TS ----------------------------------------------------------------------------------------

const TS_READ: u64 = 2 * 1024 * 1024;

/// Packet size and offset of the sync byte: 188 for .ts, 192 for .m2ts.
#[derive(Debug, Clone, Copy)]
struct Layout {
    size: usize,
    offset: usize,
}

fn ts_layout(b: &[u8]) -> Option<Layout> {
    [(188, 0), (192, 4)]
        .into_iter()
        .map(|(size, offset)| Layout { size, offset })
        .find(|l| {
            b.len() >= l.offset + l.size * 3
                && (0..3).all(|i| u8_at(b, l.offset + i * l.size) == 0x47)
        })
}

/// Three sync bytes one packet apart at the start.
pub(crate) fn looks_like_ts(head: &[u8]) -> bool {
    ts_layout(head).is_some()
}

struct Packet<'a> {
    pid: u16,
    start: bool,
    payload: &'a [u8],
}

fn packets(b: &[u8], layout: Layout) -> impl Iterator<Item = Packet<'_>> {
    let starts = (layout.offset..b.len().saturating_sub(187)).step_by(layout.size.max(1));
    starts.filter_map(move |o| {
        if u8_at(b, o) != 0x47 {
            return None;
        }
        let pid = (u16::from(u8_at(b, o + 1) & 0x1f) << 8) | u16::from(u8_at(b, o + 2));
        let control = (u8_at(b, o + 3) >> 4) & 3;
        let mut p = o + 4;
        if control & 2 != 0 {
            p += 1 + usize::from(u8_at(b, o + 4));
        }
        if control & 1 == 0 || p >= o + 188 {
            return None;
        }
        Some(Packet {
            pid,
            start: u8_at(b, o + 1) & 0x40 != 0,
            payload: sub(b, p, o + 188),
        })
    })
}

fn section<'a>(p: &Packet<'a>) -> Option<&'a [u8]> {
    if !p.start {
        return None;
    }
    let pointer = usize::from(u8_at(p.payload, 0));
    let s = sub(p.payload, 1 + pointer, p.payload.len());
    let length = (usize::from(u8_at(s, 1) & 0x0f) << 8) | usize::from(u8_at(s, 2));
    (s.len() >= 3).then(|| sub(s, 0, 3 + length))
}

fn pes_pts(p: &[u8]) -> Option<u64> {
    if p.len() < 14 || !has(p, 0, &[0, 0, 1]) || (u8_at(p, 7) >> 7) & 1 == 0 {
        return None;
    }
    let byte = |i| u64::from(u8_at(p, i));
    Some(
        ((byte(9) >> 1) & 7) << 30
            | byte(10) << 22
            | (byte(11) >> 1) << 15
            | byte(12) << 7
            | byte(13) >> 1,
    )
}

fn ts_video(kind: u8) -> Option<&'static str> {
    Some(match kind {
        0x01 => "mpeg1video",
        0x02 => "mpeg2video",
        0x10 => "mpeg4",
        0x1b => "h264",
        0x24 => "hevc",
        0xea => "vc1",
        _ => return None,
    })
}

fn ts_audio(kind: u8) -> Option<&'static str> {
    Some(match kind {
        0x03 | 0x04 => "mp2",
        0x0f => "aac",
        0x11 => "aac_latm",
        0x81 => "ac3",
        0x87 | 0x84 | 0xa1 => "eac3",
        0x80 => "pcm_bluray",
        0x82 | 0x85 | 0x86 | 0xa2 => "dts",
        0x83 => "truehd",
        _ => return None,
    })
}

/// The streams of the PMT, read into `info`. Returns the PID that times the file.
fn read_pmt(s: &[u8], info: &mut ProbeInfo) -> Option<u16> {
    let mut timed = None;
    let info_length = usize::from(u16be(s, 10) & 0x0fff);
    let mut o = 12 + info_length;
    // The last 4 bytes are the CRC.
    while o + 9 <= s.len() {
        let kind = u8_at(s, o);
        let pid = u16be(s, o + 1) & 0x1fff;
        let es_length = usize::from(u16be(s, o + 3) & 0x0fff);
        let descriptors = sub(s, o + 5, o + 5 + es_length);
        o += 5 + es_length;
        let mut language = None;
        let mut tag_codec = None;
        let mut d = 0;
        while d + 2 <= descriptors.len() {
            let tag = u8_at(descriptors, d);
            match tag {
                0x0a => language = normalize_language(Some(&ascii(descriptors, d + 2, d + 5))),
                0x6a => tag_codec = Some("ac3"),
                0x7a => tag_codec = Some("eac3"),
                0x7b => tag_codec = Some("dts"),
                0x59 => tag_codec = Some("dvb_subtitle"),
                0x56 => tag_codec = Some("dvb_teletext"),
                0x05 => match ascii(descriptors, d + 2, d + 6).as_str() {
                    "AC-3" => tag_codec = Some("ac3"),
                    "EAC3" => tag_codec = Some("eac3"),
                    "HEVC" => tag_codec = Some("hevc"),
                    _ => {}
                },
                _ => {}
            }
            d += 2 + usize::from(u8_at(descriptors, d + 1));
        }
        let video = ts_video(kind).or(tag_codec.filter(|c| *c == "hevc"));
        let audio = match tag_codec {
            Some(c @ ("ac3" | "eac3" | "dts")) if kind == 0x06 => Some(c),
            _ => ts_audio(kind),
        };
        if let Some(video) = video.filter(|_| info.video.is_none()) {
            info.video = Some(VideoStream {
                codec: Some(video.into()),
                ..VideoStream::default()
            });
            timed = Some(pid);
        } else if let Some(audio) = audio {
            info.audio.push(AudioStream {
                codec: Some(audio.into()),
                language,
                ..AudioStream::default()
            });
            timed = timed.or(Some(pid));
        } else if kind == 0x90 || matches!(tag_codec, Some("dvb_subtitle" | "dvb_teletext")) {
            let codec = if kind == 0x90 {
                Some("hdmv_pgs_subtitle")
            } else {
                tag_codec
            };
            info.subtitles.push(SubtitleStream {
                codec: codec.map(str::to_owned),
                language,
                ..SubtitleStream::default()
            });
        }
    }
    timed
}

/// MPEG transport streams. The duration is the difference of the first and last time stamps.
pub(crate) fn parse_ts(src: &dyn ByteSource) -> io::Result<Option<ProbeInfo>> {
    let b = src.read(0, TS_READ)?;
    let Some(layout) = ts_layout(&b) else {
        return Ok(None);
    };
    let mut info = ProbeInfo::empty(Container::Mpegts, MediaKind::Audio, "video/mp2t");
    let mut pmt_pid = None;
    let mut pmt_done = false;
    let mut timed_pid = None;
    let mut first_pts = None;
    for p in packets(&b, layout) {
        if p.pid == 0 && pmt_pid.is_none() {
            let Some(s) = section(&p).filter(|s| u8_at(s, 0) == 0) else {
                continue;
            };
            let mut o = 8;
            while o + 8 <= s.len() {
                if u16be(s, o) != 0 {
                    pmt_pid = Some(u16be(s, o + 2) & 0x1fff);
                    break;
                }
                o += 4;
            }
        } else if Some(p.pid) == pmt_pid && !pmt_done {
            let Some(s) = section(&p).filter(|s| u8_at(s, 0) == 2) else {
                continue;
            };
            pmt_done = true;
            timed_pid = read_pmt(s, &mut info);
        } else if pmt_done && Some(p.pid) == timed_pid && p.start && first_pts.is_none() {
            first_pts = pes_pts(p.payload);
        }
        if pmt_done && first_pts.is_some() {
            break;
        }
    }
    if !pmt_done || (info.video.is_none() && info.audio.is_empty()) {
        return Ok(None);
    }
    if let Some(first) = first_pts {
        let size = src.size();
        let tail = if size > b.len() as u64 {
            src.read(size.saturating_sub(TS_READ), TS_READ)?
        } else {
            b.clone()
        };
        // Find three sync bytes one packet apart again.
        let n = layout.size;
        let align = (0..tail.len().min(n * 2)).find(|&i| {
            u8_at(&tail, i) == 0x47
                && u8_at(&tail, i + n) == 0x47
                && u8_at(&tail, i + 2 * n) == 0x47
        });
        let mut last = None;
        if let Some(align) = align {
            let rest = sub(&tail, align, tail.len());
            for p in packets(rest, Layout { size: n, offset: 0 }) {
                if Some(p.pid) == timed_pid && p.start {
                    last = pes_pts(p.payload).or(last);
                }
            }
        }
        if let Some(last) = last {
            let mut diff = last as i64 - first as i64;
            if diff < 0 {
                diff += 1 << 33;
            }
            info.duration_sec = positive(diff as f64 / 90000.0);
        }
    }
    info.kind = if info.video.is_some() {
        MediaKind::Video
    } else {
        MediaKind::Audio
    };
    Ok(Some(info))
}

// ---- AVI --------------------------------------------------------------------------------------------

fn avi_video(fourcc: &str) -> Option<&'static str> {
    Some(match fourcc {
        "H264" | "X264" | "AVC1" | "DAVC" => "h264",
        "HEVC" | "H265" | "HVC1" => "hevc",
        "XVID" | "DIVX" | "DX50" | "FMP4" | "MP4V" | "3IV2" => "mpeg4",
        "DIV3" | "MP43" => "msmpeg4v3",
        "MJPG" => "mjpeg",
        "MPG2" => "mpeg2video",
        "WMV3" => "wmv3",
        "VP80" => "vp8",
        _ => return None,
    })
}

fn avi_audio(tag: u16, bits: u16) -> Option<&'static str> {
    Some(match tag {
        1 => match bits {
            8 => "pcm_u8",
            24 => "pcm_s24le",
            _ => "pcm_s16le",
        },
        0x50 => "mp2",
        0x55 => "mp3",
        0x2000 => "ac3",
        0x2001 => "dts",
        0xff | 0x1610 => "aac",
        0x161 => "wmav2",
        _ => return None,
    })
}

#[derive(Default)]
struct AviWalk {
    micro_per_frame: u32,
    total_frames: u32,
    width: u32,
    height: u32,
    video_duration: f64,
    index: u32,
}

fn walk_avi(b: &[u8], depth: u32, w: &mut AviWalk, info: &mut ProbeInfo) {
    let mut pos = 0usize;
    let mut stream_type = String::new();
    for _ in 0..256 {
        if pos.saturating_add(8) > b.len() {
            break;
        }
        let id = sub(b, pos, pos + 4);
        let size = u32le(b, pos + 4) as usize;
        let body = sub(b, pos + 8, (pos + 8).saturating_add(size));
        match id {
            b"LIST" if depth < 3 => {
                if has(body, 0, b"strl") || has(body, 0, b"odml") {
                    walk_avi(sub(body, 4, body.len()), depth + 1, w, info);
                }
            }
            b"avih" => {
                w.micro_per_frame = u32le(body, 0);
                w.total_frames = u32le(body, 16);
                w.width = u32le(body, 32);
                w.height = u32le(body, 36);
            }
            b"dmlh" => w.total_frames = w.total_frames.max(u32le(body, 0)),
            b"strh" => {
                stream_type = ascii(body, 0, 4);
                let scale = f64::from(u32le(body, 20));
                let rate = u32le(body, 24);
                let length = f64::from(u32le(body, 32));
                if stream_type == "vids" && rate > 0 {
                    w.video_duration = length * scale / f64::from(rate);
                }
            }
            b"strf" => {
                let index = w.index;
                w.index += 1;
                if stream_type == "vids" && info.video.is_none() {
                    let fourcc = ascii(body, 16, 20).to_ascii_uppercase();
                    let height = if body.len() >= 12 { i32le(body, 8) } else { 0 };
                    info.video = Some(VideoStream {
                        index: Some(index),
                        codec: avi_video(&fourcc).map(str::to_owned),
                        width: nonzero(u32le(body, 4)),
                        height: nonzero(height.unsigned_abs()),
                        ..VideoStream::default()
                    });
                } else if stream_type == "auds" {
                    let codec = avi_audio(u16le(body, 0), u16le(body, 14));
                    info.audio.push(AudioStream {
                        index: Some(index),
                        codec: codec.map(str::to_owned),
                        channels: nonzero(u16le(body, 2)),
                        ..AudioStream::default()
                    });
                }
            }
            _ => {}
        }
        pos = pos
            .saturating_add(8)
            .saturating_add(size)
            .saturating_add(size & 1);
    }
}

/// AVI. Reads only the `hdrl` list.
pub(crate) fn parse_avi(src: &dyn ByteSource) -> io::Result<Option<ProbeInfo>> {
    let head = src.read(0, 12)?;
    if !has(&head, 0, b"RIFF") || !has(&head, 8, b"AVI ") {
        return Ok(None);
    }
    let list = src.read(12, 12)?;
    if !has(&list, 0, b"LIST") || !has(&list, 8, b"hdrl") {
        return Ok(None);
    }
    let length = u64::from(u32le(&list, 4))
        .saturating_sub(4)
        .min(1024 * 1024);
    let hdrl = src.read(24, length)?;
    let mut info = ProbeInfo::empty(Container::Avi, MediaKind::Video, "video/x-msvideo");
    let mut w = AviWalk::default();
    walk_avi(&hdrl, 0, &mut w, &mut info);
    if info.video.is_none() && info.audio.is_empty() {
        return Ok(None);
    }
    if let Some(video) = &mut info.video {
        video.width = video.width.or(nonzero(w.width));
        video.height = video.height.or(nonzero(w.height));
    } else {
        info.kind = MediaKind::Audio;
    }
    let frames = f64::from(w.micro_per_frame) * f64::from(w.total_frames) / 1e6;
    info.duration_sec = positive(w.video_duration).or(positive(frames));
    Ok(Some(info))
}

// ---- pictures ---------------------------------------------------------------------------------------

/// What the first bytes of a still picture tell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PictureInfo {
    pub mime: &'static str,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

fn picture(mime: &'static str, width: Option<u32>, height: Option<u32>) -> Option<PictureInfo> {
    Some(PictureInfo {
        mime,
        width,
        height,
    })
}

/// Identifies a still picture from its first bytes, with its size where the header has it.
pub(crate) fn parse_image(src: &dyn ByteSource) -> io::Result<Option<PictureInfo>> {
    let b = src.read(0, 64)?;
    let byte = |i| u32::from(u8_at(&b, i));
    if b.len() >= 24 && u32be(&b, 0) == 0x8950_4e47 && has(&b, 12, b"IHDR") {
        return Ok(picture(
            "image/png",
            nonzero(u32be(&b, 16)),
            nonzero(u32be(&b, 20)),
        ));
    }
    if has(&b, 0, b"GIF8") {
        return Ok(picture(
            "image/gif",
            nonzero(u16le(&b, 6)),
            nonzero(u16le(&b, 8)),
        ));
    }
    if has(&b, 0, b"RIFF") && has(&b, 8, b"WEBP") {
        return Ok(if has(&b, 12, b"VP8 ") {
            picture(
                "image/webp",
                nonzero(u16le(&b, 26) & 0x3fff),
                nonzero(u16le(&b, 28) & 0x3fff),
            )
        } else if has(&b, 12, b"VP8L") {
            let w = 1 + (((byte(22) & 0x3f) << 8) | byte(21));
            let h = 1 + (((byte(24) & 0x0f) << 10) | (byte(23) << 2) | ((byte(22) & 0xc0) >> 6));
            picture("image/webp", Some(w), Some(h))
        } else if has(&b, 12, b"VP8X") {
            let w = 1 + (byte(24) | (byte(25) << 8) | (byte(26) << 16));
            let h = 1 + (byte(27) | (byte(28) << 8) | (byte(29) << 16));
            picture("image/webp", Some(w), Some(h))
        } else {
            picture("image/webp", None, None)
        });
    }
    if has(&b, 0, b"BM") {
        let height = if b.len() >= 26 { i32le(&b, 22) } else { 0 };
        return Ok(picture(
            "image/bmp",
            nonzero(u32le(&b, 18)),
            nonzero(height.unsigned_abs()),
        ));
    }
    if has(&b, 0, &[0xff, 0xd8, 0xff]) {
        return Ok(jpeg_size(&src.read(0, 2 * 1024 * 1024)?));
    }
    Ok(None)
}

/// Walks the JPEG markers to the first frame header, which holds the size.
fn jpeg_size(j: &[u8]) -> Option<PictureInfo> {
    let mut pos = 2usize;
    for _ in 0..1000 {
        if pos.saturating_add(9) >= j.len() {
            break;
        }
        if u8_at(j, pos) != 0xff {
            pos += 1;
            continue;
        }
        let marker = u8_at(j, pos + 1);
        if marker == 0xff {
            pos += 1;
            continue;
        }
        if marker == 0xd8 || marker == 0x01 || (0xd0..=0xd7).contains(&marker) {
            pos += 2;
            continue;
        }
        let len = usize::from(u16be(j, pos + 2));
        if (0xc0..=0xcf).contains(&marker) && ![0xc4, 0xc8, 0xcc].contains(&marker) {
            return picture(
                "image/jpeg",
                nonzero(u16be(j, pos + 7)),
                nonzero(u16be(j, pos + 5)),
            );
        }
        if len < 2 {
            break;
        }
        pos += 2 + len;
    }
    picture("image/jpeg", None, None)
}
