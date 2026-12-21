//! Turns pictures and sound of the engine into container packets on one timeline.
//!
//! Both tracks count from the first key picture (or the first sound, without a picture), on the
//! clock of capture. A picture's duration is only known when the next one comes, so MP4 holds one
//! picture back. Sound is kept gapless: a frame follows the one before unless its time stamp is
//! more than two frames later.

use crate::aac::{AacConfig, FRAME};
use crate::fmp4::{self, Mp4Tracks, Run, Sample};
use crate::h264;
use crate::ts::TsInterleaver;
use bytes::Bytes;
use farscreen_core::{AacFrame, EncodedPicture, H264Config, MediaPacket, MediaTime};
use std::collections::VecDeque;
use std::sync::Arc;

/// A piece of output.
#[derive(Debug, Clone)]
pub struct Packet {
    /// Container bytes, ready to send.
    pub data: Bytes,
    /// A receiver can begin here, right after the header if there is one.
    pub start: bool,
    /// Start and end on the main track's timeline, in seconds.
    pub time: f64,
    /// See `time`.
    pub end: f64,
}

/// What the packager makes.
#[derive(Debug, Clone)]
pub enum Item {
    /// A new stream header: the init segment of MP4, nothing for MPEG-TS. `compatible`: receivers
    /// that already play may go on without seeing it.
    Header {
        /// The init segment; `None` for MPEG-TS.
        data: Option<Bytes>,
        /// Receivers that play may go on.
        compatible: bool,
        /// The first header of the stream.
        first: bool,
    },
    /// Media after the last header.
    Packet(Packet),
}

/// Which tracks the output has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tracks {
    /// H.264 pictures.
    pub video: bool,
    /// AAC sound.
    pub audio: bool,
}

/// Fragmented MP4 or MPEG-TS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Container {
    /// Fragmented MP4.
    Mp4,
    /// MPEG-TS.
    Ts,
}

/// MP4 fragments are cut at key frames and at least this often (90 kHz).
const FRAGMENT: i64 = 22500;
/// Sound waits at most this long (in seconds, as a fraction) for a picture to go with.
const SOUND_ALONE: (i64, i64) = (3, 4);
/// A picture that seems to last longer gets the usual duration instead (a pause, a still screen).
const LONGEST_PICTURE: i64 = 135_000;
/// Sound kept while the first key picture is awaited.
const WAITING_SOUND: usize = 256;

/// Converts 100 ns steps into 90 kHz.
pub fn ticks_to_90k(ticks: i64) -> i64 {
    (ticks * 9).div_euclid(1000)
}

fn samples_to_90k(position: i64, rate: u32) -> i64 {
    let rate = i64::from(rate);
    (position * 90000 + rate / 2).div_euclid(rate)
}

struct Picture {
    dts: i64,
    duration: i64,
    key: bool,
    data: Bytes,
}

#[derive(Default)]
struct Mp4State {
    tracks: Option<Mp4Tracks>,
    held: Option<Picture>,
    video: Vec<Picture>,
    /// Sample position and frame.
    sound: Vec<(i64, Bytes)>,
    sequence: u32,
}

/// One output stream. Pure and synchronous.
pub struct Packager {
    container: Container,
    tracks: Tracks,
    aac: AacConfig,
    origin: Option<MediaTime>,
    /// The header for the current tracks went out.
    running: bool,
    headers: u32,
    config: Option<Arc<H264Config>>,
    waiting: VecDeque<AacFrame>,
    next_sound: Option<i64>,
    last_dts: Option<i64>,
    interval: i64,
    mp4: Mp4State,
    ts: Option<TsInterleaver>,
}

impl Packager {
    /// `aac` describes every sound frame that will come.
    pub fn new(container: Container, tracks: Tracks, aac: AacConfig) -> Self {
        Self {
            container,
            tracks,
            aac,
            origin: None,
            running: false,
            headers: 0,
            config: None,
            waiting: VecDeque::new(),
            next_sound: None,
            last_dts: None,
            interval: 3000,
            mp4: Mp4State::default(),
            ts: None,
        }
    }

    /// The tracks now.
    pub fn tracks(&self) -> Tracks {
        self.tracks
    }

    /// Parameter sets of the last picture.
    pub fn config(&self) -> Option<&H264Config> {
        self.config.as_deref()
    }

    /// RFC 6381 names of what the receivers get now.
    pub fn codecs(&self) -> Vec<String> {
        let tracks = Mp4Tracks {
            video: (self.tracks.video)
                .then(|| self.config.as_deref().cloned())
                .flatten(),
            audio: self.tracks.audio.then_some(self.aac),
        };
        tracks.codecs()
    }

    /// Takes one packet of the engine.
    pub fn push(&mut self, packet: MediaPacket) -> Vec<Item> {
        let mut out = Vec::new();
        match packet {
            MediaPacket::Picture(picture) => self.picture(picture, &mut out),
            MediaPacket::Sound(frame) => self.sound(frame, &mut out),
        }
        out
    }

    /// A picture comes or goes. Receivers cannot follow: a new header comes with the next key
    /// picture, or with the next sound if there is no picture.
    pub fn set_tracks(&mut self, tracks: Tracks) -> Vec<Item> {
        let mut out = Vec::new();
        if tracks == self.tracks {
            return out;
        }
        self.finish_at(None, &mut out);
        self.tracks = tracks;
        self.running = false;
        self.ts = None;
        self.mp4.tracks = None;
        self.waiting.clear();
        out
    }

    /// Writes out what is held back, for the end of the stream.
    pub fn finish(&mut self, out: &mut Vec<Item>) {
        self.finish_at(None, out);
    }

    /// Writes out what is held back. The last picture lasts until `until` (90 kHz) if given.
    fn finish_at(&mut self, until: Option<i64>, out: &mut Vec<Item>) {
        if !self.running {
            return;
        }
        match self.container {
            Container::Mp4 => {
                if let Some(mut held) = self.mp4.held.take() {
                    held.duration = until
                        .map(|until| until - held.dts)
                        .filter(|d| *d > 0 && *d <= LONGEST_PICTURE)
                        .unwrap_or(self.interval);
                    self.mp4.video.push(held);
                }
                self.flush_mp4(None, out);
            }
            Container::Ts => {
                let mut packets = Vec::new();
                if let Some(ts) = &mut self.ts {
                    ts.drain(true, &mut packets);
                }
                out.extend(packets.into_iter().map(Item::Packet));
            }
        }
    }

    fn picture(&mut self, picture: EncodedPicture, out: &mut Vec<Item>) {
        if !self.tracks.video {
            return;
        }
        if !self.running {
            if !picture.key {
                return;
            }
            let origin = *self.origin.get_or_insert(picture.captured);
            self.config = Some(picture.config.clone());
            self.begin(out);
            let waiting: Vec<_> = self.waiting.drain(..).collect();
            let from = picture.captured.0.max(origin.0);
            let dts = self.picture_dts(picture.captured);
            self.place_picture(picture, dts, out);
            for frame in waiting.into_iter().filter(|f| f.captured.0 >= from) {
                self.place_sound(frame, out);
            }
            return;
        }
        let dts = self.picture_dts(picture.captured);
        if self.config.as_deref() != Some(&*picture.config) {
            self.finish_at(Some(dts), out);
            self.config = Some(picture.config.clone());
            match self.container {
                // New parameter sets travel in band, but HLS marks the change.
                Container::Ts => out.push(Item::Header {
                    data: None,
                    compatible: true,
                    first: false,
                }),
                Container::Mp4 => self.begin(out),
            }
        }
        self.place_picture(picture, dts, out);
    }

    fn sound(&mut self, frame: AacFrame, out: &mut Vec<Item>) {
        if !self.tracks.audio {
            return;
        }
        if !self.running {
            if self.tracks.video {
                if self.waiting.len() == WAITING_SOUND {
                    self.waiting.pop_front();
                }
                self.waiting.push_back(frame);
                return;
            }
            self.origin.get_or_insert(frame.captured);
            self.begin(out);
        }
        self.place_sound(frame, out);
    }

    /// The header for the current tracks.
    fn begin(&mut self, out: &mut Vec<Item>) {
        let first = self.headers == 0;
        self.headers += 1;
        self.running = true;
        let data = match self.container {
            Container::Mp4 => {
                let tracks = Mp4Tracks {
                    video: (self.tracks.video)
                        .then(|| self.config.as_deref().cloned())
                        .flatten(),
                    audio: self.tracks.audio.then_some(self.aac),
                };
                let init = fmp4::init_segment(&tracks);
                self.mp4.tracks = Some(tracks);
                Some(init)
            }
            Container::Ts => {
                let audio = self.tracks.audio.then_some(self.aac);
                self.ts = Some(TsInterleaver::new(self.tracks.video, audio));
                None
            }
        };
        out.push(Item::Header {
            data,
            compatible: false,
            first,
        });
    }

    /// Decode time of a picture: never earlier than the one before.
    fn picture_dts(&mut self, captured: MediaTime) -> i64 {
        let origin = self.origin.map_or(captured.0, |o| o.0);
        let mut dts = ticks_to_90k(captured.0 - origin).max(0);
        if let Some(last) = self.last_dts {
            dts = dts.max(last + 1);
            let step = dts - last;
            if step <= LONGEST_PICTURE {
                self.interval = step;
            }
        }
        self.last_dts = Some(dts);
        dts
    }

    fn place_picture(&mut self, picture: EncodedPicture, dts: i64, out: &mut Vec<Item>) {
        let nals = h264::split_annex_b(&picture.annex_b);
        match self.container {
            Container::Mp4 => {
                let data = h264::mp4_sample(&nals);
                self.picture_mp4(dts, picture.key, data, out);
            }
            Container::Ts => {
                let data = h264::ts_access_unit(&nals, &picture.config, picture.key);
                let mut packets = Vec::new();
                if let Some(ts) = &mut self.ts {
                    ts.queue_video(dts, dts, self.interval, picture.key, data);
                    ts.drain(false, &mut packets);
                }
                out.extend(packets.into_iter().map(Item::Packet));
            }
        }
    }

    fn place_sound(&mut self, frame: AacFrame, out: &mut Vec<Item>) {
        let Some(origin) = self.origin else { return };
        let ticks = frame.captured.0 - origin.0;
        if ticks < 0 {
            return;
        }
        let rate = i64::from(self.aac.sample_rate);
        let measured = (ticks * rate + 5_000_000) / 10_000_000;
        let position = match self.next_sound {
            Some(next) if measured <= next + 2 * FRAME => next,
            _ => measured,
        };
        self.next_sound = Some(position + FRAME);
        match self.container {
            Container::Mp4 => self.sound_mp4(position, frame.data, out),
            Container::Ts => {
                let rate = self.aac.sample_rate;
                let dts = samples_to_90k(position, rate);
                let duration = samples_to_90k(FRAME, rate);
                let mut packets = Vec::new();
                if let Some(ts) = &mut self.ts {
                    ts.queue_audio(dts, duration, frame.data);
                    ts.drain(false, &mut packets);
                }
                out.extend(packets.into_iter().map(Item::Packet));
            }
        }
    }

    fn picture_mp4(&mut self, dts: i64, key: bool, data: Bytes, out: &mut Vec<Item>) {
        if let Some(mut held) = self.mp4.held.take() {
            let step = dts - held.dts;
            held.duration = if step > 0 && step <= LONGEST_PICTURE {
                step
            } else {
                self.interval
            };
            self.mp4.video.push(held);
        }
        let span = match (self.mp4.video.first(), self.mp4.video.last()) {
            (Some(first), Some(last)) => last.dts + last.duration - first.dts,
            _ => 0,
        };
        if !self.mp4.video.is_empty() && (key || span >= FRAGMENT) {
            self.flush_mp4(Some(dts), out);
        }
        self.mp4.held = Some(Picture {
            dts,
            duration: 0,
            key,
            data,
        });
    }

    fn sound_mp4(&mut self, position: i64, data: Bytes, out: &mut Vec<Item>) {
        self.mp4.sound.push((position, data));
        let rate = i64::from(self.aac.sample_rate);
        let pending = self.mp4.sound.len() as i64 * FRAME;
        let limit = if self.tracks.video {
            rate * SOUND_ALONE.0 / SOUND_ALONE.1
        } else {
            rate * FRAGMENT / 90000
        };
        if pending >= limit {
            self.flush_mp4(None, out);
        }
    }

    /// One fragment of the complete pictures and the sound before `cut` (90 kHz).
    fn flush_mp4(&mut self, cut: Option<i64>, out: &mut Vec<Item>) {
        let Some(tracks) = self.mp4.tracks.clone() else {
            return;
        };
        let rate = self.aac.sample_rate;
        let video = std::mem::take(&mut self.mp4.video);
        let split = match cut {
            Some(cut) => (self.mp4.sound.iter())
                .position(|(p, _)| samples_to_90k(*p, rate) >= cut)
                .unwrap_or(self.mp4.sound.len()),
            None => self.mp4.sound.len(),
        };
        let sound: Vec<_> = self.mp4.sound.drain(..split).collect();
        let mut runs = Vec::new();
        if let (Some(id), Some(first)) = (tracks.video_id(), video.first()) {
            runs.push(Run {
                track_id: id,
                base: first.dts as u64,
                samples: (video.iter())
                    .map(|p| Sample {
                        data: p.data.clone(),
                        duration: p.duration as u32,
                        key: p.key,
                    })
                    .collect(),
            });
        }
        if let Some(id) = tracks.audio_id() {
            let mut expected = None;
            for (position, data) in &sound {
                let sample = Sample {
                    data: data.clone(),
                    duration: FRAME as u32,
                    key: true,
                };
                match runs.last_mut() {
                    Some(run) if expected == Some(*position) && run.track_id == id => {
                        run.samples.push(sample);
                    }
                    _ => runs.push(Run {
                        track_id: id,
                        base: *position as u64,
                        samples: vec![sample],
                    }),
                }
                expected = Some(position + FRAME);
            }
        }
        if runs.is_empty() {
            return;
        }
        let (start, time, end) = match (video.first(), video.last(), sound.first(), sound.last()) {
            (Some(first), Some(last), _, _) => (
                first.key,
                first.dts as f64 / 90000.0,
                (last.dts + last.duration) as f64 / 90000.0,
            ),
            (_, _, Some(first), Some(last)) => (
                tracks.video.is_none(),
                first.0 as f64 / f64::from(rate),
                (last.0 + FRAME) as f64 / f64::from(rate),
            ),
            _ => return,
        };
        self.mp4.sequence = self.mp4.sequence.wrapping_add(1);
        out.push(Item::Packet(Packet {
            data: fmp4::fragment(self.mp4.sequence, &runs),
            start,
            time,
            end,
        }));
    }
}
