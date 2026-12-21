//! MPEG transport stream for one H.264 and one AAC track (program 1). The muxer is pure: callers
//! pass access units with 90 kHz time stamps and get 188-byte packets back. Byte for byte the same
//! as `src/main/streams/mpegts.ts`, which receivers have played for a long time.

use crate::aac::AacConfig;
use crate::packets::Packet;
use bytes::{BufMut, Bytes, BytesMut};
use std::collections::VecDeque;

/// Size of one packet.
pub const TS_PACKET: usize = 188;
/// PID of the program map table.
pub const PID_PMT: u16 = 0x1000;
/// PID of the picture.
pub const PID_VIDEO: u16 = 0x100;
/// PID of the sound.
pub const PID_AUDIO: u16 = 0x101;
/// Shift applied to every time stamp so that the PCR never starts negative.
pub const TS_BASE: i64 = CLOCK;

const CLOCK: i64 = 90000;
const WRAP: i64 = 1 << 33;
/// Presentation runs this far behind the PCR so that receivers can buffer a little.
const PCR_LEAD: i64 = 36000;
const PCR_INTERVAL: i64 = 7200;
/// Longest time one track may run ahead before its data is sent without waiting for the other.
const MAX_SKEW: i64 = 135_000;
/// Streams of sound alone repeat PAT and PMT this often.
const AUDIO_TABLES_INTERVAL: i64 = 45000;

const fn crc_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = (i as u32) << 24;
        let mut k = 0;
        while k < 8 {
            c = if c & 0x8000_0000 != 0 {
                (c << 1) ^ 0x04c1_1db7
            } else {
                c << 1
            };
            k += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
}

const CRC_TABLE: [u32; 256] = crc_table();

/// CRC-32/MPEG-2 of PSI sections.
pub fn crc32_mpeg(data: &[u8]) -> u32 {
    data.iter().fold(0xffff_ffff, |crc, &b| {
        (crc << 8) ^ CRC_TABLE[(((crc >> 24) ^ u32::from(b)) & 0xff) as usize]
    })
}

fn put_timestamp(buf: &mut [u8], prefix: u8, value: i64) {
    let v = value.rem_euclid(WRAP);
    let high = ((v >> 30) & 7) as u8;
    let low = v & ((1 << 30) - 1);
    buf[0] = (prefix << 4) | (high << 1) | 1;
    buf[1] = ((low >> 22) & 0xff) as u8;
    buf[2] = (((low >> 14) & 0xfe) | 1) as u8;
    buf[3] = ((low >> 7) & 0xff) as u8;
    buf[4] = (((low << 1) & 0xfe) | 1) as u8;
}

fn pcr_field(value: i64) -> [u8; 6] {
    let v = value.rem_euclid(WRAP);
    let high = ((v / 2) as u32).to_be_bytes();
    [
        high[0],
        high[1],
        high[2],
        high[3],
        (((v % 2) << 7) | 0x7e) as u8,
        0,
    ]
}

fn blank_packet() -> [u8; TS_PACKET] {
    let mut p = [0xff; TS_PACKET];
    p[0] = 0x47;
    p
}

/// Writes the packets of one program. Keeps the continuity counters and the clock.
pub struct TsMuxer {
    cc: [Option<u8>; 4],
    last_pcr: Option<i64>,
    has_video: bool,
    psi: [Vec<u8>; 2],
}

impl TsMuxer {
    /// A program with these tracks.
    pub fn new(video: bool, audio: bool) -> Self {
        let pcr_pid = if video { PID_VIDEO } else { PID_AUDIO };
        let pat = section(0x00, 1, &[0, 1, 0xe0 | (PID_PMT >> 8) as u8, PID_PMT as u8]);
        let mut body = vec![0xe0 | (pcr_pid >> 8) as u8, pcr_pid as u8, 0xf0, 0];
        let mut stream = |kind: u8, pid: u16| {
            body.extend_from_slice(&[kind, 0xe0 | (pid >> 8) as u8, pid as u8, 0xf0, 0]);
        };
        if video {
            stream(0x1b, PID_VIDEO);
        }
        if audio {
            stream(0x0f, PID_AUDIO);
        }
        let pmt = section(0x02, 1, &body);
        Self {
            cc: [None; 4],
            last_pcr: None,
            has_video: video,
            psi: [pat, pmt],
        }
    }

    fn pcr_pid(&self) -> u16 {
        if self.has_video { PID_VIDEO } else { PID_AUDIO }
    }

    fn counter_mut(&mut self, pid: u16) -> &mut Option<u8> {
        let index = match pid {
            0 => 0,
            PID_PMT => 1,
            PID_VIDEO => 2,
            _ => 3,
        };
        &mut self.cc[index]
    }

    fn next_cc(&mut self, pid: u16) -> u8 {
        let cc = self.counter_mut(pid);
        let value = cc.map_or(0, |v| (v + 1) & 15);
        *cc = Some(value);
        value
    }

    /// PAT and PMT. Receivers can start decoding right after these.
    pub fn tables(&mut self) -> Bytes {
        let mut out = BytesMut::with_capacity(2 * TS_PACKET);
        for i in 0..2 {
            let pid = if i == 0 { 0 } else { PID_PMT };
            let mut p = blank_packet();
            p[1] = 0x40 | (pid >> 8) as u8;
            p[2] = pid as u8;
            p[3] = 0x10 | self.next_cc(pid);
            p[4] = 0;
            let section = &self.psi[i];
            p[5..5 + section.len()].copy_from_slice(section);
            out.put_slice(&p);
        }
        out.freeze()
    }

    /// One picture in Annex B form, delimiter included.
    pub fn video(&mut self, pts: i64, dts: i64, key: bool, annex_b: &[u8]) -> Bytes {
        let mut head = vec![0u8; if pts == dts { 14 } else { 19 }];
        pes_head(&mut head, 0xe0, 0, pts, dts);
        self.packetize(PID_VIDEO, &[&head, annex_b], dts, key)
    }

    /// One raw AAC frame; the ADTS header is added here.
    pub fn audio(&mut self, pts: i64, aac: AacConfig, frame: &[u8]) -> Bytes {
        let mut head = [0u8; 14];
        let adts = aac.adts_header(frame.len());
        pes_head(&mut head, 0xc0, 8 + adts.len() + frame.len(), pts, pts);
        self.packetize(PID_AUDIO, &[&head, &adts, frame], pts, true)
    }

    fn packetize(&mut self, pid: u16, parts: &[&[u8]], dts: i64, random_access: bool) -> Bytes {
        let payload: Vec<u8> = parts.concat();
        let packets = payload.len().div_ceil(TS_PACKET - 4) + 2;
        let mut out = BytesMut::with_capacity(packets * TS_PACKET);
        let pcr_pid = self.pcr_pid();
        let pcr_base = dts + TS_BASE - PCR_LEAD;
        let pcr_due = self
            .last_pcr
            .is_none_or(|last| pcr_base - last >= PCR_INTERVAL || pcr_base < last);
        let own_pcr = pid == pcr_pid && (pcr_due || pid == PID_VIDEO);
        if own_pcr {
            self.last_pcr = Some(pcr_base);
        } else if pcr_due && pid != pcr_pid {
            // Pictures can be far apart (a still screen): keep the clock running while sound flows.
            out.put_slice(&self.pcr_only(pcr_base));
            self.last_pcr = Some(pcr_base);
        }
        let mut pos = 0;
        let mut first = true;
        while pos < payload.len() {
            let mut p = blank_packet();
            p[1] = if first { 0x40 } else { 0 } | (pid >> 8) as u8;
            p[2] = pid as u8;
            let pcr = first && own_pcr;
            // Adaptation field bytes including its length byte.
            let mut af = match (first && (pcr || random_access), pcr) {
                (false, _) => 0,
                (true, true) => 8,
                (true, false) => 2,
            };
            let left = payload.len() - pos;
            if left < TS_PACKET - 4 - af {
                af = TS_PACKET - 4 - left;
            }
            p[3] = if af > 0 { 0x30 } else { 0x10 } | self.next_cc(pid);
            if af > 0 {
                p[4] = (af - 1) as u8;
                if af > 1 {
                    p[5] =
                        if first && random_access { 0x40 } else { 0 } | if pcr { 0x10 } else { 0 };
                    if pcr {
                        p[6..12].copy_from_slice(&pcr_field(pcr_base));
                    }
                }
            }
            let take = TS_PACKET - 4 - af;
            p[4 + af..].copy_from_slice(&payload[pos..pos + take]);
            pos += take;
            first = false;
            out.put_slice(&p);
        }
        out.freeze()
    }

    fn pcr_only(&mut self, value: i64) -> [u8; TS_PACKET] {
        let pid = self.pcr_pid();
        let mut p = blank_packet();
        p[1] = (pid >> 8) as u8;
        p[2] = pid as u8;
        // No payload: the counter does not advance.
        p[3] = 0x20 | self.counter_mut(pid).unwrap_or(0);
        p[4] = 183;
        p[5] = 0x10;
        p[6..12].copy_from_slice(&pcr_field(value));
        p
    }
}

fn section(table_id: u8, id: u16, body: &[u8]) -> Vec<u8> {
    let len = 5 + body.len() + 4;
    let mut s = vec![
        table_id,
        0xb0 | (len >> 8) as u8,
        len as u8,
        (id >> 8) as u8,
        id as u8,
        0xc1,
        0,
        0,
    ];
    s.extend_from_slice(body);
    let crc = crc32_mpeg(&s);
    s.extend_from_slice(&crc.to_be_bytes());
    s
}

/// `length` 0 means unbounded, which only video may use.
fn pes_head(head: &mut [u8], stream_id: u8, length: usize, pts: i64, dts: i64) {
    head[..4].copy_from_slice(&(0x100 | u32::from(stream_id)).to_be_bytes());
    let length = if length <= 0xffff { length as u16 } else { 0 };
    head[4..6].copy_from_slice(&length.to_be_bytes());
    head[6] = 0x84; // data_alignment_indicator
    if head.len() == 19 {
        head[7] = 0xc0;
        head[8] = 10;
        put_timestamp(&mut head[9..14], 3, pts + TS_BASE);
        put_timestamp(&mut head[14..19], 1, dts + TS_BASE);
    } else {
        head[7] = 0x80;
        head[8] = 5;
        put_timestamp(&mut head[9..14], 2, pts + TS_BASE);
    }
}

struct Unit {
    dts: i64,
    pts: i64,
    end: i64,
    key: bool,
    data: Bytes,
}

/// Interleaves pictures and sound in decode order and writes them, as `TsPacketizer` did.
pub struct TsInterleaver {
    muxer: TsMuxer,
    video: bool,
    audio: Option<AacConfig>,
    video_queue: VecDeque<Unit>,
    audio_queue: VecDeque<Unit>,
    last_video_dts: i64,
    last_audio_dts: i64,
    last_tables: Option<i64>,
}

impl TsInterleaver {
    /// A program with a picture, sound, or both.
    pub fn new(video: bool, audio: Option<AacConfig>) -> Self {
        Self {
            muxer: TsMuxer::new(video, audio.is_some()),
            video,
            audio,
            video_queue: VecDeque::new(),
            audio_queue: VecDeque::new(),
            last_video_dts: -1,
            last_audio_dts: -1,
            last_tables: None,
        }
    }

    /// A picture, 90 kHz. Decode times never go back.
    pub fn queue_video(&mut self, dts: i64, pts: i64, duration: i64, key: bool, annex_b: Bytes) {
        let dts = dts.max(self.last_video_dts + 1);
        self.last_video_dts = dts;
        self.video_queue.push_back(Unit {
            dts,
            pts: pts.max(dts),
            end: dts + duration,
            key,
            data: annex_b,
        });
    }

    /// A raw AAC frame, 90 kHz.
    pub fn queue_audio(&mut self, dts: i64, duration: i64, frame: Bytes) {
        let dts = dts.max(self.last_audio_dts + 1);
        self.last_audio_dts = dts;
        self.audio_queue.push_back(Unit {
            dts,
            pts: dts,
            end: dts + duration,
            key: true,
            data: frame,
        });
    }

    /// Writes queued units in decode order. Both tracks must be known up to a point, unless
    /// `flush` or one runs too far ahead.
    pub fn drain(&mut self, flush: bool, out: &mut Vec<Packet>) {
        loop {
            let take_video = match (self.video_queue.front(), self.audio_queue.front()) {
                (None, None) => return,
                (Some(v), Some(a)) => v.dts <= a.dts,
                (front, _) => {
                    let is_video = front.is_some();
                    let queue = if is_video {
                        &self.video_queue
                    } else {
                        &self.audio_queue
                    };
                    let other = if is_video {
                        self.audio.is_some()
                    } else {
                        self.video
                    };
                    let span = match (queue.front(), queue.back()) {
                        (Some(first), Some(last)) => last.dts - first.dts,
                        _ => 0,
                    };
                    if other && !flush && span < MAX_SKEW {
                        return;
                    }
                    is_video
                }
            };
            let queue = if take_video {
                &mut self.video_queue
            } else {
                &mut self.audio_queue
            };
            if let Some(unit) = queue.pop_front() {
                out.push(self.write(unit, take_video));
            }
        }
    }

    fn write(&mut self, unit: Unit, is_video: bool) -> Packet {
        let mut data = BytesMut::new();
        let tables_due = self
            .last_tables
            .is_none_or(|last| unit.dts - last >= AUDIO_TABLES_INTERVAL);
        let start = if is_video {
            unit.key
        } else {
            !self.video && tables_due
        };
        if start {
            self.last_tables = Some(unit.dts);
            data.put_slice(&self.muxer.tables());
        }
        let body = match (is_video, self.audio) {
            (true, _) => self.muxer.video(unit.pts, unit.dts, unit.key, &unit.data),
            (false, Some(aac)) => self.muxer.audio(unit.pts, aac, &unit.data),
            (false, None) => Bytes::new(),
        };
        data.put_slice(&body);
        Packet {
            data: data.freeze(),
            start,
            time: unit.dts as f64 / CLOCK as f64,
            end: unit.end as f64 / CLOCK as f64,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reference_crc() {
        assert_eq!(crc32_mpeg(b"123456789"), 0x0376_e6e7);
    }

    #[test]
    fn timestamps_wrap_after_33_bits() {
        let mut a = [0u8; 5];
        let mut b = [0u8; 5];
        put_timestamp(&mut a, 2, 5);
        put_timestamp(&mut b, 2, WRAP + 5);
        assert_eq!(a, b);
        put_timestamp(&mut b, 2, -WRAP + 5);
        assert_eq!(a, b);
    }
}
