//! Live HLS window: cuts packets into segments and writes the rolling media playlist. Pure; the
//! same playlists as `src/main/streams/hls.ts`.

use crate::packets::Packet;
use bytes::{Bytes, BytesMut};
use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write;

/// Sizes of the window.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HlsOptions {
    /// Aim for segments of this length; cuts happen at key frames.
    pub segment_sec: f64,
    /// Segments listed in the playlist.
    pub listed: usize,
    /// Segments kept after they left the playlist, for receivers that are behind.
    pub grace: usize,
}

impl Default for HlsOptions {
    fn default() -> Self {
        Self {
            segment_sec: 2.0,
            listed: 6,
            grace: 6,
        }
    }
}

struct Segment {
    seq: u64,
    duration_sec: f64,
    data: Bytes,
    /// Which init segment it needs.
    map: Option<u32>,
    discontinuity: bool,
    independent: bool,
}

struct Current {
    parts: Vec<Bytes>,
    start: f64,
    end: f64,
    independent: bool,
}

/// The segments of one live stream.
pub struct HlsWindow {
    options: HlsOptions,
    ext: &'static str,
    segments: VecDeque<Segment>,
    maps: BTreeMap<u32, Bytes>,
    map_index: Option<u32>,
    next_seq: u64,
    discontinuity_next: bool,
    /// Discontinuities that slid out of the playlist.
    discontinuity_seq: u64,
    target_sec: i64,
    current: Option<Current>,
}

impl HlsWindow {
    /// `fmp4` gives `.m4s` segments with init segments, otherwise `.ts`.
    pub fn new(fmp4: bool, options: HlsOptions) -> Self {
        Self {
            options,
            ext: if fmp4 { "m4s" } else { "ts" },
            segments: VecDeque::new(),
            maps: BTreeMap::new(),
            map_index: None,
            next_seq: 0,
            discontinuity_next: false,
            discontinuity_seq: 0,
            target_sec: options.segment_sec.ceil() as i64 + 1,
            current: None,
        }
    }

    /// Number of complete segments in the playlist.
    pub fn size(&self) -> usize {
        self.segments.len().min(self.options.listed)
    }

    /// What follows is a new encoding, maybe with a new init segment.
    pub fn header(&mut self, init: Option<Bytes>) {
        self.cut(None);
        if self.next_seq > 0 {
            self.discontinuity_next = true;
        }
        if let Some(init) = init {
            let index = self.map_index.map_or(0, |i| i + 1);
            self.map_index = Some(index);
            self.maps.insert(index, init);
        }
    }

    /// Returns true when a segment was completed.
    pub fn push(&mut self, packet: &Packet) -> bool {
        let mut done = false;
        if let Some(current) = &self.current {
            let length = packet.time - current.start;
            let longest = (packet.end - current.start).max(length);
            // 0.25 s of slack: key frames rarely fall exactly on the target.
            if packet.start && length >= self.options.segment_sec - 0.25 {
                done = self.cut(Some(packet.time));
            } else if longest > self.target_sec as f64 + 0.49 && length >= 1.0 {
                // No key frame in sight: an unaligned cut is better than breaking the announced
                // duration.
                done = self.cut(Some(packet.time));
            }
        }
        let current = match &mut self.current {
            Some(current) => current,
            None => {
                // The very first segment of an encoding must be decodable on its own.
                if !packet.start && (self.next_seq == 0 || self.discontinuity_next) {
                    return done;
                }
                self.current.insert(Current {
                    parts: Vec::new(),
                    start: packet.time,
                    end: packet.end,
                    independent: packet.start,
                })
            }
        };
        current.parts.push(packet.data.clone());
        current.end = current.end.max(packet.end);
        done
    }

    fn cut(&mut self, at: Option<f64>) -> bool {
        let Some(current) = self.current.take() else {
            return false;
        };
        let duration_sec = (at.unwrap_or(current.end) - current.start).max(0.001);
        self.target_sec = self.target_sec.max(duration_sec.round() as i64);
        let mut data = BytesMut::with_capacity(current.parts.iter().map(Bytes::len).sum());
        current.parts.iter().for_each(|p| data.extend_from_slice(p));
        self.segments.push_back(Segment {
            seq: self.next_seq,
            duration_sec,
            data: data.freeze(),
            map: self.map_index,
            discontinuity: self.discontinuity_next,
            independent: current.independent,
        });
        self.next_seq += 1;
        self.discontinuity_next = false;
        // A segment sliding out takes its discontinuity tag with it, which the counter must
        // reflect.
        let listed = self.options.listed;
        if let Some(out) = (self.segments.len().checked_sub(listed + 1))
            .and_then(|index| self.segments.get(index))
            && out.discontinuity
        {
            self.discontinuity_seq += 1;
        }
        while self.segments.len() > listed + self.options.grace {
            self.segments.pop_front();
        }
        if let Some(oldest) = self.segments.front().and_then(|s| s.map) {
            self.maps.retain(|&key, _| key >= oldest);
        }
        true
    }

    /// The media playlist.
    pub fn playlist(&self) -> String {
        let skip = self.segments.len().saturating_sub(self.options.listed);
        let list: Vec<&Segment> = self.segments.iter().skip(skip).collect();
        let mut text = String::new();
        let first = list.first().map_or(0, |s| s.seq);
        let _ = write!(
            text,
            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:{}\n#EXT-X-MEDIA-SEQUENCE:{first}\n\
             #EXT-X-DISCONTINUITY-SEQUENCE:{}\n",
            self.target_sec, self.discontinuity_seq
        );
        if !list.is_empty() && list.iter().all(|s| s.independent) {
            text.push_str("#EXT-X-INDEPENDENT-SEGMENTS\n");
        }
        let mut map = None;
        for s in list {
            if s.discontinuity {
                text.push_str("#EXT-X-DISCONTINUITY\n");
            }
            if s.map.is_some() && s.map != map {
                let _ = writeln!(text, "#EXT-X-MAP:URI=\"{}\"", init_name(s.map.unwrap_or(0)));
                map = s.map;
            }
            let _ = write!(
                text,
                "#EXTINF:{:.3},\nseg-{}.{}\n",
                s.duration_sec, s.seq, self.ext
            );
        }
        text
    }

    /// A segment or init segment by file name; `None` when unknown or long gone.
    pub fn file(&self, name: &str) -> Option<Bytes> {
        if let Some(rest) = name.strip_prefix("seg-") {
            let (number, ext) = rest.split_once('.')?;
            if ext != self.ext || !is_number(number, 12) {
                return None;
            }
            let seq: u64 = number.parse().ok()?;
            return (self.segments.iter())
                .find(|s| s.seq == seq)
                .map(|s| s.data.clone());
        }
        let index = match name.strip_prefix("init") {
            Some(".mp4") => 0,
            Some(rest) => {
                let number = rest.strip_prefix('-')?.strip_suffix(".mp4")?;
                if !is_number(number, 9) {
                    return None;
                }
                number.parse().ok()?
            }
            None => return None,
        };
        self.maps.get(&index).cloned()
    }
}

fn is_number(text: &str, longest: usize) -> bool {
    (1..=longest).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_digit())
}

fn init_name(index: u32) -> String {
    if index == 0 {
        "init.mp4".into()
    } else {
        format!("init-{index}.mp4")
    }
}
