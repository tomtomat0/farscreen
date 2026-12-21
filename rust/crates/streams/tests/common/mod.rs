//! Builders of synthetic engine output and readers of what the crate makes of it. The readers
//! are strict: they fail on lost sync, continuity errors and malformed headers.
#![allow(dead_code)]

use bytes::Bytes;
use farscreen_core::{AacFrame, EncodedPicture, H264Config, MediaPacket, MediaTime};
use std::path::PathBuf;
use std::sync::Arc;

pub const SPS: [u8; 6] = [0x67, 0x64, 0x00, 0x2a, 0xac, 0x11];
pub const PPS: [u8; 4] = [0x68, 0xee, 0x3c, 0x80];

pub fn data_file(name: &str) -> Vec<u8> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data")
        .join(name);
    std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

pub fn config(width: u32) -> Arc<H264Config> {
    Arc::new(H264Config {
        sps: Bytes::from_static(&SPS),
        pps: Bytes::from_static(&PPS),
        width,
        height: 1080,
    })
}

/// The NAL unit of `synth.ts` `frame()`: `size` bytes of `fill`, the first one naming the type.
pub fn frame_nal(key: bool, fill: u8, size: usize) -> Vec<u8> {
    let mut nal = vec![fill; size];
    nal[0] = if key { 0x65 } else { 0x41 };
    nal
}

pub fn picture(key: bool, fill: u8, at: i64, config: &Arc<H264Config>, size: usize) -> MediaPacket {
    let mut annex_b = vec![0, 0, 0, 1];
    annex_b.extend(frame_nal(key, fill, size));
    MediaPacket::Picture(EncodedPicture {
        annex_b: annex_b.into(),
        config: config.clone(),
        key,
        captured: MediaTime(at),
        encoded: MediaTime(at),
    })
}

pub fn sound(fill: u8, at: i64) -> MediaPacket {
    MediaPacket::Sound(AacFrame {
        data: vec![fill; 200].into(),
        captured: MediaTime(at),
    })
}

/// Division rounding up, for numbers not below zero.
pub fn ceil_div(a: i64, b: i64) -> i64 {
    (a + b - 1) / b
}

/// When AAC frame `k` at 48 kHz begins, in 100 ns steps.
pub fn sound_time(k: i64) -> i64 {
    k * 1024 * 10_000_000 / 48000
}

/// One second at 30 pictures per second (the first a key frame) and its sound, sound first, as
/// `makeSecond` of `synth.ts`.
pub fn second(n: i64, video: bool, audio: bool, width: u32, size: usize) -> Vec<MediaPacket> {
    let mut out = Vec::new();
    if audio {
        let from = ceil_div(n * 48000, 1024);
        let to = ceil_div((n + 1) * 48000, 1024);
        out.extend((from..to).map(|k| sound((k & 0xff) as u8, sound_time(k))));
    }
    if video {
        let config = config(width);
        for i in 0..30 {
            let at = n * 10_000_000 + i * 10_000_000 / 30;
            let fill = ((n * 30 + i) & 0x7f) as u8;
            out.push(picture(i == 0, fill, at, &config, size));
        }
    }
    out
}

/// Like [`second`], in the order of capture, as the engine delivers it.
pub fn interleaved(n: i64, video: bool, audio: bool) -> Vec<MediaPacket> {
    let mut packets = second(n, video, audio, 1920, 300);
    packets.sort_by_key(|p| match p {
        MediaPacket::Picture(p) => p.captured.0,
        MediaPacket::Sound(s) => s.captured.0,
    });
    packets
}

// ---- transport stream reader ---------------------------------------------------------------------

#[derive(Debug)]
pub struct TsPes {
    pub pid: u16,
    pub pts: i64,
    pub dts: i64,
    pub data: Vec<u8>,
    pub random_access: bool,
}

#[derive(Debug, Default)]
pub struct TsRead {
    pub pes: Vec<TsPes>,
    pub pcrs: Vec<i64>,
    pub pmt: Vec<(u8, u16)>,
    pub first_pids: Vec<u16>,
}

fn stamp(b: &[u8]) -> i64 {
    (i64::from((b[0] >> 1) & 7) << 30)
        + (i64::from(b[1]) << 22)
        + (i64::from(b[2] >> 1) << 15)
        + (i64::from(b[3]) << 7)
        + i64::from(b[4] >> 1)
}

/// The reader of `synth.ts`.
pub fn read_ts(ts: &[u8]) -> Result<TsRead, String> {
    if !ts.len().is_multiple_of(188) {
        return Err("not a whole number of packets".into());
    }
    let mut out = TsRead::default();
    let mut cc = std::collections::HashMap::<u16, u8>::new();
    let mut open = std::collections::HashMap::<u16, (Vec<u8>, bool)>::new();
    let mut order = Vec::new();
    let finish = |pid: u16, part: (Vec<u8>, bool), out: &mut TsRead| -> Result<(), String> {
        let (b, ra) = part;
        if b.len() < 14 || b[..3] != [0, 0, 1] {
            return Err("PES start code missing".into());
        }
        let declared = usize::from(u16::from_be_bytes([b[4], b[5]]));
        if declared != 0 && declared != b.len() - 6 {
            return Err(format!("PES length {declared} but {} bytes", b.len() - 6));
        }
        let pts = stamp(&b[9..14]);
        let dts = if b[7] >> 6 == 3 {
            stamp(&b[14..19])
        } else {
            pts
        };
        let data = b[9 + usize::from(b[8])..].to_vec();
        out.pes.push(TsPes {
            pid,
            pts,
            dts,
            data,
            random_access: ra,
        });
        Ok(())
    };
    for p in ts.chunks(188) {
        if p[0] != 0x47 {
            return Err("sync byte missing".into());
        }
        let pid = (u16::from(p[1] & 0x1f) << 8) | u16::from(p[2]);
        if out.first_pids.len() < 4 {
            out.first_pids.push(pid);
        }
        let has_payload = p[3] & 0x10 != 0;
        let now = p[3] & 15;
        if let Some(prev) = cc.get(&pid) {
            let expected = if has_payload { (prev + 1) & 15 } else { *prev };
            if now != expected {
                return Err(format!("continuity error on pid {pid}"));
            }
        }
        cc.insert(pid, now);
        let mut body = 4;
        let mut ra = false;
        if p[3] & 0x20 != 0 {
            body = 5 + usize::from(p[4]);
            if p[4] > 0 {
                ra = p[5] & 0x40 != 0;
                if p[5] & 0x10 != 0 {
                    let base = i64::from(u32::from_be_bytes([p[6], p[7], p[8], p[9]]));
                    out.pcrs.push(base * 2 + i64::from(p[10] >> 7));
                }
            }
        }
        if !has_payload || pid == 0 {
            continue;
        }
        let payload = &p[body..];
        if pid == 0x1000 {
            let s = &payload[1..];
            let end = 3 + ((usize::from(s[1] & 15) << 8) | usize::from(s[2])) - 4;
            out.pmt.clear();
            let mut q = 12;
            while q < end {
                let stream = (u16::from(s[q + 1] & 31) << 8) | u16::from(s[q + 2]);
                out.pmt.push((s[q], stream));
                q += 5;
            }
            continue;
        }
        if p[1] & 0x40 != 0 {
            if let Some(part) = open.remove(&pid) {
                finish(pid, part, &mut out)?;
            }
            open.insert(pid, (Vec::new(), ra));
            order.push(pid);
        }
        if let Some(part) = open.get_mut(&pid) {
            part.0.extend_from_slice(payload);
        }
    }
    let mut left: Vec<u16> = open.keys().copied().collect();
    left.sort();
    for pid in left {
        if let Some(part) = open.remove(&pid) {
            finish(pid, part, &mut out)?;
        }
    }
    Ok(out)
}

/// NAL units of Annex B data with four-byte start codes.
pub fn nals(b: &[u8]) -> Vec<Vec<u8>> {
    let find =
        |from: usize| (from..b.len().saturating_sub(3)).find(|&i| b[i..i + 4] == [0, 0, 0, 1]);
    let mut out = Vec::new();
    let mut at = find(0);
    while let Some(start) = at {
        let next = find(start + 4);
        out.push(b[start + 4..next.unwrap_or(b.len())].to_vec());
        at = next;
    }
    out
}

// ---- MP4 reader ----------------------------------------------------------------------------------

/// Boxes inside `data[from..to]`: type and body range.
pub fn boxes(data: &[u8], from: usize, to: usize) -> Vec<(String, usize, usize)> {
    let mut out = Vec::new();
    let mut pos = from;
    while pos + 8 <= to {
        let size = u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]);
        let kind = String::from_utf8_lossy(&data[pos + 4..pos + 8]).into_owned();
        let end = pos + size as usize;
        assert!(size >= 8 && end <= to, "bad size of {kind} box at {pos}");
        out.push((kind, pos + 8, end));
        pos = end;
    }
    assert_eq!(pos, to, "boxes do not fill their parent");
    out
}

/// Body of the box found by following `path`. Sample entries are entered past their fixed
/// fields.
pub fn find<'a>(data: &'a [u8], path: &[&str]) -> Option<&'a [u8]> {
    let (mut from, mut to) = (0, data.len());
    for (depth, name) in path.iter().enumerate() {
        let skip = match path.get(depth.wrapping_sub(1)).copied() {
            Some("stsd") => 8,
            Some("avc1") => 78,
            Some("mp4a") => 28,
            Some("dref") => 8,
            _ => 0,
        };
        let found = boxes(data, from + skip, to)
            .into_iter()
            .find(|b| b.0 == *name)?;
        (from, to) = (found.1, found.2);
    }
    Some(&data[from..to])
}

pub fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

#[derive(Debug, Clone)]
pub struct Mp4Run {
    pub track: u32,
    pub base: u64,
    /// Duration, key, data.
    pub samples: Vec<(u32, bool, Vec<u8>)>,
}

/// Runs of one `moof` + `mdat`, with the sample data taken from the `mdat`.
pub fn read_fragment(data: &[u8]) -> (u32, Vec<Mp4Run>) {
    let top = boxes(data, 0, data.len());
    assert_eq!(top.len(), 2, "one moof and one mdat");
    let (moof, mdat) = (&top[0], &top[1]);
    assert_eq!((moof.0.as_str(), mdat.0.as_str()), ("moof", "mdat"));
    let moof_start = moof.1 - 8;
    let mut sequence = 0;
    let mut runs = Vec::new();
    for (kind, from, to) in boxes(data, moof.1, moof.2) {
        if kind == "mfhd" {
            sequence = u32_at(data, from + 4);
            continue;
        }
        assert_eq!(kind, "traf");
        let parts = boxes(data, from, to);
        let get = |name: &str| parts.iter().find(|b| b.0 == name).expect(name);
        let tfhd = get("tfhd");
        assert_eq!(
            u32_at(data, tfhd.1) & 0xff_ffff,
            0x02_0000,
            "base is the moof"
        );
        let track = u32_at(data, tfhd.1 + 4);
        let tfdt = get("tfdt");
        assert_eq!(data[tfdt.1], 1, "64-bit tfdt");
        let base = u64::from(u32_at(data, tfdt.1 + 4)) << 32 | u64::from(u32_at(data, tfdt.1 + 8));
        let trun = get("trun");
        assert_eq!(u32_at(data, trun.1) & 0xff_ffff, 0x0701);
        let count = u32_at(data, trun.1 + 4) as usize;
        let mut at = moof_start + u32_at(data, trun.1 + 8) as usize;
        let mut samples = Vec::new();
        for i in 0..count {
            let entry = trun.1 + 12 + i * 12;
            let (duration, size, flags) = (
                u32_at(data, entry),
                u32_at(data, entry + 4) as usize,
                u32_at(data, entry + 8),
            );
            assert!(
                at >= mdat.1 && at + size <= mdat.2,
                "sample outside of mdat"
            );
            let key = flags & 0x1_0000 == 0;
            samples.push((duration, key, data[at..at + size].to_vec()));
            at += size;
        }
        runs.push(Mp4Run {
            track,
            base,
            samples,
        });
    }
    (sequence, runs)
}

/// The bytes after each four-byte length.
pub fn length_prefixed(sample: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut at = 0;
    while at + 4 <= sample.len() {
        let len = u32_at(sample, at) as usize;
        out.push(sample[at + 4..at + 4 + len].to_vec());
        at += 4 + len;
    }
    assert_eq!(at, sample.len());
    out
}

/// Small numbers of a golden index: `[[length, start, time, end], ...]`.
pub fn golden_index(name: &str) -> Vec<(usize, bool, f64, f64)> {
    let text = String::from_utf8(data_file(name)).unwrap_or_default();
    let numbers: Vec<f64> = text
        .split(|c: char| c == '[' || c == ']' || c == ',' || c.is_whitespace())
        .filter(|s| !s.is_empty())
        .map(|s| s.parse().unwrap())
        .collect();
    numbers
        .chunks(4)
        .map(|c| (c[0] as usize, c[1] != 0.0, c[2], c[3]))
        .collect()
}
