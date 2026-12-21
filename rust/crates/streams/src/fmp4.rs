//! Fragmented MP4 writer: an init segment (`ftyp` + `moov`) and fragments (`moof` + `mdat`).
//! Video has a 90 kHz timescale, sound its sample rate.

use crate::aac::AacConfig;
use crate::h264;
use bytes::{BufMut, Bytes, BytesMut};
use farscreen_core::H264Config;

/// Timescale of the picture track.
pub const VIDEO_TIMESCALE: u32 = 90000;

const MATRIX: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];
/// Sample flags: depends on nothing, a sync sample.
const SYNC: u32 = 0x0200_0000;
/// Sample flags: depends on others, not a sync sample.
const NOT_SYNC: u32 = 0x0101_0000;

/// What the init segment describes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mp4Tracks {
    /// The picture track, if any.
    pub video: Option<H264Config>,
    /// The sound track, if any.
    pub audio: Option<AacConfig>,
}

impl Mp4Tracks {
    /// Track id of the picture; 1 when there is one.
    pub fn video_id(&self) -> Option<u32> {
        self.video.as_ref().map(|_| 1)
    }

    /// Track id of the sound: after the picture.
    pub fn audio_id(&self) -> Option<u32> {
        self.audio.map(|_| if self.video.is_some() { 2 } else { 1 })
    }

    /// RFC 6381 names in track order.
    pub fn codecs(&self) -> Vec<String> {
        let video = self.video.as_ref().map(|c| h264::codec_string(&c.sps));
        let audio = self
            .audio
            .map(|_| format!("mp4a.40.{}", AacConfig::OBJECT_TYPE));
        video.into_iter().chain(audio).collect()
    }
}

/// One sample of a run.
#[derive(Debug, Clone)]
pub struct Sample {
    /// Length-prefixed NAL units or one AAC frame.
    pub data: Bytes,
    /// In the track's timescale.
    pub duration: u32,
    /// A sync sample.
    pub key: bool,
}

/// Samples of one track that follow each other without a gap.
#[derive(Debug, Clone)]
pub struct Run {
    /// Track of every sample.
    pub track_id: u32,
    /// Decode time of the first sample in the track's timescale.
    pub base: u64,
    /// In decode order.
    pub samples: Vec<Sample>,
}

struct BoxWriter {
    out: BytesMut,
    open: Vec<usize>,
}

impl BoxWriter {
    fn new() -> Self {
        Self {
            out: BytesMut::new(),
            open: Vec::new(),
        }
    }

    fn begin(&mut self, kind: &[u8; 4]) {
        self.open.push(self.out.len());
        self.out.put_u32(0);
        self.out.put_slice(kind);
    }

    /// A full box: version and flags follow the type.
    fn begin_full(&mut self, kind: &[u8; 4], version: u8, flags: u32) {
        self.begin(kind);
        self.out
            .put_u32((u32::from(version) << 24) | (flags & 0x00ff_ffff));
    }

    fn end(&mut self) {
        if let Some(at) = self.open.pop() {
            let size = (self.out.len() - at) as u32;
            self.out[at..at + 4].copy_from_slice(&size.to_be_bytes());
        }
    }

    fn u8(&mut self, v: u8) {
        self.out.put_u8(v);
    }
    fn u16(&mut self, v: u16) {
        self.out.put_u16(v);
    }
    fn u32(&mut self, v: u32) {
        self.out.put_u32(v);
    }
    fn u64(&mut self, v: u64) {
        self.out.put_u64(v);
    }
    fn zeros(&mut self, count: usize) {
        self.out.put_bytes(0, count);
    }
    fn bytes(&mut self, data: &[u8]) {
        self.out.put_slice(data);
    }
}

/// `ftyp` and `moov` for these tracks.
pub fn init_segment(tracks: &Mp4Tracks) -> Bytes {
    let mut w = BoxWriter::new();
    w.begin(b"ftyp");
    w.bytes(b"isom");
    w.u32(0x200);
    for brand in [b"isom", b"iso6", b"iso2", b"avc1", b"mp41"] {
        w.bytes(brand);
    }
    w.end();

    w.begin(b"moov");
    w.begin_full(b"mvhd", 0, 0);
    w.u32(0); // creation
    w.u32(0); // modification
    w.u32(1000); // timescale
    w.u32(0); // duration
    w.u32(0x0001_0000); // rate
    w.u16(0x0100); // volume
    w.zeros(10);
    MATRIX.iter().for_each(|&v| w.u32(v));
    w.zeros(24);
    w.u32(tracks.audio_id().or(tracks.video_id()).unwrap_or(0) + 1);
    w.end();
    if let (Some(config), Some(id)) = (&tracks.video, tracks.video_id()) {
        trak(&mut w, id, Some(config), None);
    }
    if let (Some(aac), Some(id)) = (tracks.audio, tracks.audio_id()) {
        trak(&mut w, id, None, Some(aac));
    }
    w.begin(b"mvex");
    for id in [tracks.video_id(), tracks.audio_id()].into_iter().flatten() {
        w.begin_full(b"trex", 0, 0);
        w.u32(id);
        w.u32(1); // sample description
        w.u32(0); // duration
        w.u32(0); // size
        w.u32(0); // flags
        w.end();
    }
    w.end();
    w.end();
    w.out.freeze()
}

fn trak(w: &mut BoxWriter, id: u32, video: Option<&H264Config>, audio: Option<AacConfig>) {
    let (width, height) = video.map_or((0, 0), |c| (c.width, c.height));
    w.begin(b"trak");
    w.begin_full(b"tkhd", 0, 3); // enabled, in movie
    w.u32(0);
    w.u32(0);
    w.u32(id);
    w.u32(0);
    w.u32(0); // duration
    w.zeros(8);
    w.u16(0); // layer
    w.u16(0); // alternate group
    w.u16(if audio.is_some() { 0x0100 } else { 0 });
    w.u16(0);
    MATRIX.iter().for_each(|&v| w.u32(v));
    w.u32(width << 16);
    w.u32(height << 16);
    w.end();

    w.begin(b"mdia");
    w.begin_full(b"mdhd", 0, 0);
    w.u32(0);
    w.u32(0);
    w.u32(audio.map_or(VIDEO_TIMESCALE, |a| a.sample_rate));
    w.u32(0);
    w.u16(0x55c4); // "und"
    w.u16(0);
    w.end();
    w.begin_full(b"hdlr", 0, 0);
    w.u32(0);
    w.bytes(if audio.is_some() { b"soun" } else { b"vide" });
    w.zeros(12);
    w.bytes(if audio.is_some() {
        b"Sound\0"
    } else {
        b"Video\0"
    });
    w.end();

    w.begin(b"minf");
    if audio.is_some() {
        w.begin_full(b"smhd", 0, 0);
        w.u32(0);
    } else {
        w.begin_full(b"vmhd", 0, 1);
        w.zeros(8);
    }
    w.end();
    w.begin(b"dinf");
    w.begin_full(b"dref", 0, 0);
    w.u32(1);
    w.begin_full(b"url ", 0, 1); // in this file
    w.end();
    w.end();
    w.end();

    w.begin(b"stbl");
    w.begin_full(b"stsd", 0, 0);
    w.u32(1);
    if let Some(config) = video {
        avc1(w, config);
    }
    if let Some(aac) = audio {
        mp4a(w, aac, id);
    }
    w.end();
    for kind in [b"stts", b"stsc", b"stco"] {
        w.begin_full(kind, 0, 0);
        w.u32(0);
        w.end();
    }
    w.begin_full(b"stsz", 0, 0);
    w.u32(0);
    w.u32(0);
    w.end();
    w.end(); // stbl
    w.end(); // minf
    w.end(); // mdia
    w.end(); // trak
}

fn avc1(w: &mut BoxWriter, config: &H264Config) {
    w.begin(b"avc1");
    w.zeros(6);
    w.u16(1); // data reference
    w.zeros(16);
    w.u16(config.width.min(0xffff) as u16);
    w.u16(config.height.min(0xffff) as u16);
    w.u32(0x0048_0000);
    w.u32(0x0048_0000);
    w.u32(0);
    w.u16(1); // frames per sample
    w.zeros(32); // compressor name
    w.u16(0x0018);
    w.u16(0xffff);
    w.begin(b"avcC");
    let sps = &config.sps;
    w.u8(1);
    w.u8(sps.get(1).copied().unwrap_or(0x42));
    w.u8(sps.get(2).copied().unwrap_or(0));
    w.u8(sps.get(3).copied().unwrap_or(0x1f));
    w.u8(0xff); // four-byte lengths
    w.u8(0xe1); // one SPS
    w.u16(sps.len() as u16);
    w.bytes(sps);
    w.u8(1);
    w.u16(config.pps.len() as u16);
    w.bytes(&config.pps);
    w.end();
    w.end();
}

fn mp4a(w: &mut BoxWriter, aac: AacConfig, id: u32) {
    w.begin(b"mp4a");
    w.zeros(6);
    w.u16(1);
    w.zeros(8);
    w.u16(u16::from(aac.channels));
    w.u16(16);
    w.u32(0);
    w.u32(aac.sample_rate.min(0xffff) << 16);
    w.begin_full(b"esds", 0, 0);
    let config = aac.specific_config();
    // ES descriptor, decoder config, decoder specific info, SL config: all lengths below 128.
    w.bytes(&[3, 25, (id >> 8) as u8, id as u8, 0]);
    w.bytes(&[4, 17, 0x40, 0x15]);
    w.zeros(11); // buffer size, bitrates
    w.bytes(&[5, 2, config[0], config[1]]);
    w.bytes(&[6, 1, 2]);
    w.end();
    w.end();
}

/// One `moof` and its `mdat`.
pub fn fragment(sequence: u32, runs: &[Run]) -> Bytes {
    let mut w = BoxWriter::new();
    w.begin(b"moof");
    w.begin_full(b"mfhd", 0, 0);
    w.u32(sequence);
    w.end();
    let mut offsets = Vec::new();
    for run in runs {
        w.begin(b"traf");
        w.begin_full(b"tfhd", 0, 0x02_0000); // base is the moof
        w.u32(run.track_id);
        w.end();
        w.begin_full(b"tfdt", 1, 0);
        w.u64(run.base);
        w.end();
        w.begin_full(b"trun", 0, 0x0001 | 0x0100 | 0x0200 | 0x0400);
        w.u32(run.samples.len() as u32);
        offsets.push(w.out.len());
        w.u32(0); // data offset, set below
        for sample in &run.samples {
            w.u32(sample.duration);
            w.u32(sample.data.len() as u32);
            w.u32(if sample.key { SYNC } else { NOT_SYNC });
        }
        w.end();
        w.end();
    }
    w.end();
    let moof = w.out.len();
    let mut data = moof + 8;
    for (run, at) in runs.iter().zip(offsets) {
        w.out[at..at + 4].copy_from_slice(&(data as u32).to_be_bytes());
        data += run.samples.iter().map(|s| s.data.len()).sum::<usize>();
    }
    w.begin(b"mdat");
    for sample in runs.iter().flat_map(|r| &r.samples) {
        w.bytes(&sample.data);
    }
    w.end();
    w.out.freeze()
}
