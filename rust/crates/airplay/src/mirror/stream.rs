// SPDX-License-Identifier: GPL-3.0-or-later
//! The screen mirroring data stream (stream type 110): 128-byte packet headers, the H.264 codec
//! packet, the two ways receivers expect pictures to be encrypted, and the thread that writes
//! them to the TCP connection. Protocol knowledge from doubletake (LGPL-3.0-or-later), mirror.go
//! (sendCodecFrame, sendFrame, buildAVCCConfig, deriveVideoKeys, deriveChaChaKey,
//! dataHeartbeatLoop) and client.go (mirrorCipher).
//!
//! Header (little endian):
//!   [0:4]   payload size (ChaCha: including the 16-byte tag)
//!   [4]     payload type: 0 video, 1 codec configuration, 2 heartbeat
//!   [5]     0x10 for an IDR picture
//!   [6:8]   option: codec packet 0x16 0x01 (H.264), heartbeat 0x1e 0x00
//!   [8:16]  presentation time (compact NTP)
//!   [16:24] codec packet: width, height (float32)
//!   [40:48] video packet: PTP time line id; codec packet: width, height (float32)
//!   [56:64] codec packet: width, height (float32)

use super::{MediaState, VIDEO_LEAD_MS};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TrySendError};
use farscreen_core::{EncodedPicture, H264Config, MirrorFormat, VideoWriter};
use farscreen_crypto::aes::AesCtr;
use farscreen_crypto::hash::sha512;
use farscreen_crypto::{CryptoError, chacha};
use farscreen_net::timer::{PreciseTimer, raise_thread_priority};
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};

const HEADER_SIZE: usize = 128;
const PACKET_VIDEO: u8 = 0;
const PACKET_CODEC: u8 = 1;
const PACKET_HEARTBEAT: u8 = 2;
/// Bytes waiting for the data connection before pictures are dropped (a second at 8 Mbit/s).
const MAX_QUEUED_BYTES: usize = 1024 * 1024;
const MAX_QUEUED_PICTURES: usize = 128;
const HEARTBEAT: Duration = Duration::from_secs(1);
/// How often the thread looks at the socket when no picture comes.
const POLL: Duration = Duration::from_millis(8);
/// A write that makes no progress this long breaks the stream.
const WRITE_LIMIT: Duration = Duration::from_secs(5);
const REPORT_MS: f64 = 10_000.0;

/// The decoder configuration (avcC) as receivers expect it: one SPS, one PPS, a 4-byte trailer.
/// `None` when the parameter sets cannot be one.
pub(crate) fn codec_payload(sps: &[u8], pps: &[u8]) -> Option<Vec<u8>> {
    let profile = sps.get(1..4)?;
    let sps_len = u16::try_from(sps.len()).ok()?;
    let pps_len = u16::try_from(pps.len()).ok()?;
    if pps.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(15 + sps.len() + pps.len());
    out.push(1);
    out.extend_from_slice(profile);
    out.extend_from_slice(&[0xff, 0xe1]);
    out.extend_from_slice(&sps_len.to_be_bytes());
    out.extend_from_slice(sps);
    out.push(1);
    out.extend_from_slice(&pps_len.to_be_bytes());
    out.extend_from_slice(pps);
    out.extend_from_slice(&[2, 0, 0, 0]);
    Some(out)
}

/// The NAL units of an Annex B stream, without start codes and trailing zero bytes.
pub(crate) fn nal_units(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let ends: Vec<usize> = starts
        .iter()
        .skip(1)
        .map(|s| s - 3)
        .chain(std::iter::once(data.len()))
        .collect();
    starts.into_iter().zip(ends).filter_map(|(start, end)| {
        let unit = data.get(start..end)?;
        let size = unit.iter().rposition(|b| *b != 0).map_or(0, |i| i + 1);
        (size > 0).then(|| &unit[..size])
    })
}

/// The payload of a picture: its NAL units with 4-byte lengths, without parameter sets, access
/// unit delimiters and filler (the codec packet carries the parameter sets). `None` when empty.
pub(crate) fn picture_payload(annex_b: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(annex_b.len() + 16);
    for nal in nal_units(annex_b) {
        if matches!(nal[0] & 0x1f, 7 | 8 | 9 | 12) {
            continue;
        }
        let size = u32::try_from(nal.len()).ok()?;
        out.extend_from_slice(&size.to_be_bytes());
        out.extend_from_slice(nal);
    }
    (!out.is_empty()).then_some(out)
}

fn header(size: usize, kind: u8, timestamp: u64) -> [u8; HEADER_SIZE] {
    let mut h = [0; HEADER_SIZE];
    h[..4].copy_from_slice(&(size as u32).to_le_bytes());
    h[4] = kind;
    h[8..16].copy_from_slice(&timestamp.to_le_bytes());
    h
}

/// Header of the codec packet: the picture size three times.
pub(crate) fn codec_header(size: usize, timestamp: u64, width: u32, height: u32) -> [u8; 128] {
    let mut h = header(size, PACKET_CODEC, timestamp);
    h[6..8].copy_from_slice(&[0x16, 0x01]);
    for at in [16, 40, 56] {
        h[at..at + 4].copy_from_slice(&(width as f32).to_le_bytes());
        h[at + 4..at + 8].copy_from_slice(&(height as f32).to_le_bytes());
    }
    h
}

/// Header of a picture.
pub(crate) fn video_header(size: usize, key: bool, timestamp: u64, timeline: u64) -> [u8; 128] {
    let mut h = header(size, PACKET_VIDEO, timestamp);
    h[5] = if key { 0x10 } else { 0 };
    h[40..48].copy_from_slice(&timeline.to_le_bytes());
    h
}

/// The heartbeat, a header without payload.
pub(crate) fn heartbeat_header() -> [u8; 128] {
    let mut h = header(0, PACKET_HEARTBEAT, 0);
    h[6] = 0x1e;
    h
}

/// Encrypts the pictures of one stream, in order.
pub(crate) enum PictureCipher {
    /// AES-128-CTR over the pictures one after the other: receivers keep one key stream for the
    /// whole stream (a picture that ends inside a block goes on in the next one).
    Aes(AesCtr),
    /// ChaCha20-Poly1305 per picture: nonce of 4 zero bytes and a 64-bit counter, the header as
    /// additional data.
    Chacha { key: [u8; 32], counter: u64 },
}

impl PictureCipher {
    /// AES-CTR keyed from the stream key and the stream id (FairPlay and plain receivers).
    pub(crate) fn aes(stream_key: &[u8; 16], stream_id: u64) -> Result<Self, CryptoError> {
        let derive = |label: &str| {
            let hash = sha512(&[format!("{label}{stream_id}").as_bytes(), stream_key]);
            let mut out = [0; 16];
            out.copy_from_slice(&hash[..16]);
            out
        };
        let cipher = AesCtr::new(&derive("AirPlayStreamKey"), &derive("AirPlayStreamIV"))?;
        Ok(Self::Aes(cipher))
    }

    /// ChaCha20-Poly1305 keyed from the pairing secret and the stream id (CoreUtils receivers).
    pub(crate) fn chacha(secret: &[u8], stream_id: u64) -> Result<Self, CryptoError> {
        let salt = format!("DataStream-Salt{stream_id}");
        let key = chacha::hkdf(secret, &salt, "DataStream-Output-Encryption-Key")?;
        Ok(Self::Chacha { key, counter: 0 })
    }

    fn overhead(&self) -> usize {
        match self {
            Self::Aes(_) => 0,
            Self::Chacha { .. } => chacha::TAG,
        }
    }

    fn encrypt(&mut self, data: &[u8], header: &[u8]) -> Result<Vec<u8>, CryptoError> {
        match self {
            Self::Aes(aes) => aes.encrypt(data),
            Self::Chacha { key, counter } => {
                let nonce = chacha::counter_nonce(*counter);
                *counter += 1;
                chacha::seal(key, nonce, data, header)
            }
        }
    }
}

/// The data connection ended. `by_receiver`: the receiver closed it in order.
pub(crate) struct Lost {
    pub(crate) by_receiver: bool,
    pub(crate) detail: io::Error,
}

impl From<io::Error> for Lost {
    fn from(detail: io::Error) -> Self {
        Self {
            by_receiver: false,
            detail,
        }
    }
}

/// The writer the engine gets: never blocks, hands pictures to the thread.
struct Writer {
    state: Arc<MediaState>,
    queued: Arc<AtomicUsize>,
    to: Sender<EncodedPicture>,
    key_frames: mpsc::Sender<()>,
    wait_key: bool,
}

impl VideoWriter for Writer {
    fn write(&mut self, picture: EncodedPicture) {
        if self.state.is_ended() {
            return;
        }
        let arrived = Instant::now();
        self.state.clock.observe(picture.encoded, arrived);
        let size = picture.annex_b.len();
        let queued = self.queued.load(Relaxed);
        if self.wait_key && !picture.key {
            self.drop_picture();
            return;
        }
        if queued > 0 && queued.saturating_add(size) > MAX_QUEUED_BYTES {
            // The network is behind: drop until the next key frame rather than queue up delay.
            self.drop_picture();
            return;
        }
        self.queued.fetch_add(size, Relaxed);
        match self.to.try_send(picture) {
            Ok(()) => self.wait_key = false,
            Err(error) => {
                self.queued.fetch_sub(size, Relaxed);
                if matches!(error, TrySendError::Full(_)) {
                    self.drop_picture();
                }
            }
        }
    }
}

impl Writer {
    fn drop_picture(&mut self) {
        self.wait_key = true;
        self.state.dropped.fetch_add(1, Relaxed);
        let _ = self.key_frames.try_send(());
    }
}

/// Starts the picture thread on a connected socket and returns the engine's writer. Losing the
/// connection is reported on `lost`, unless the session ended first.
pub(crate) fn start(
    socket: TcpStream,
    cipher: PictureCipher,
    format: MirrorFormat,
    state: Arc<MediaState>,
    key_frames: mpsc::Sender<()>,
    lost: oneshot::Sender<Lost>,
) -> io::Result<Box<dyn VideoWriter>> {
    socket.set_nonblocking(true)?;
    let _ = socket.set_nodelay(true);
    let (to, from) = crossbeam_channel::bounded(MAX_QUEUED_PICTURES);
    let queued = Arc::new(AtomicUsize::new(0));
    let writer = Writer {
        state: state.clone(),
        queued: queued.clone(),
        to,
        key_frames: key_frames.clone(),
        wait_key: true,
    };
    let mut sender = Pictures {
        socket,
        cipher,
        format,
        state,
        queued,
        key_frames,
        config: None,
        last_timestamp: 0,
        wait_key: true,
        next_heartbeat: None,
        report: Report::default(),
    };
    std::thread::Builder::new()
        .name("farscreen-mirror-video".into())
        .spawn(move || {
            // Only to wait a millisecond while the socket is full; nothing here is paced.
            let timer = PreciseTimer::new();
            if timer.is_ok() {
                let _ = raise_thread_priority();
            }
            let result = timer
                .map_err(Lost::from)
                .and_then(|t| sender.run(&from, &t));
            if let Err(error) = result
                && !sender.state.is_ended()
            {
                let _ = lost.send(error);
            }
            let _ = sender.socket.shutdown(Shutdown::Both);
        })?;
    Ok(Box::new(writer))
}

struct Pictures {
    socket: TcpStream,
    cipher: PictureCipher,
    format: MirrorFormat,
    state: Arc<MediaState>,
    queued: Arc<AtomicUsize>,
    key_frames: mpsc::Sender<()>,
    /// The decoder configuration the receiver has.
    config: Option<Arc<H264Config>>,
    last_timestamp: u64,
    wait_key: bool,
    next_heartbeat: Option<Instant>,
    report: Report,
}

impl Pictures {
    fn run(&mut self, from: &Receiver<EncodedPicture>, timer: &PreciseTimer) -> Result<(), Lost> {
        let mut open = true;
        while !self.state.is_stopped() {
            self.read_socket()?;
            let now = Instant::now();
            if self.next_heartbeat.is_some_and(|at| now >= at) {
                self.send(&heartbeat_header(), timer)?;
                self.next_heartbeat = Some(now + HEARTBEAT);
            }
            if !open {
                timer.sleep(POLL);
                continue;
            }
            match from.recv_timeout(POLL) {
                Ok(picture) => {
                    let size = picture.annex_b.len();
                    let result = self.picture(picture, timer);
                    self.queued.fetch_sub(size, Relaxed);
                    result?;
                }
                Err(RecvTimeoutError::Disconnected) => open = false,
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
        Ok(())
    }

    /// Sees whether the receiver closed the connection; what it sends is ignored.
    fn read_socket(&mut self) -> Result<(), Lost> {
        let mut buf = [0; 256];
        loop {
            match self.socket.read(&mut buf) {
                Ok(0) => {
                    return Err(Lost {
                        by_receiver: true,
                        detail: io::ErrorKind::UnexpectedEof.into(),
                    });
                }
                Ok(_) => continue,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(e) => return Err(e.into()),
            }
        }
    }

    fn send(&mut self, mut bytes: &[u8], timer: &PreciseTimer) -> Result<(), Lost> {
        let since = Instant::now();
        while !bytes.is_empty() && !self.state.is_stopped() {
            match self.socket.write(bytes) {
                Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero).into()),
                Ok(n) => bytes = &bytes[n..],
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if since.elapsed() >= WRITE_LIMIT {
                        return Err(io::Error::from(io::ErrorKind::TimedOut).into());
                    }
                    self.read_socket()?;
                    timer.sleep(Duration::from_millis(1));
                }
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    fn drop_picture(&mut self) {
        self.wait_key = true;
        self.state.dropped.fetch_add(1, Relaxed);
        let _ = self.key_frames.try_send(());
    }

    fn picture(&mut self, picture: EncodedPicture, timer: &PreciseTimer) -> Result<(), Lost> {
        let changed = self.config.as_deref() != Some(&*picture.config);
        if !picture.key && (self.wait_key || changed) {
            self.drop_picture();
            return Ok(());
        }
        let Some(payload) = picture_payload(&picture.annex_b) else {
            tracing::warn!("dropped a malformed picture");
            return Ok(());
        };
        let now = self.state.clock.now();
        let captured = self.state.clock.media_ms(picture.captured, now);
        // PTP: nothing can be placed before the receiver's clock is known.
        let Some((at, timeline)) = self.state.clock.picture(captured + VIDEO_LEAD_MS) else {
            return Ok(());
        };
        // Strictly increasing: the receiver decodes in timestamp order.
        let timestamp = at.max(self.last_timestamp.saturating_add(1));
        if changed {
            let config = &picture.config;
            let Some(codec) = codec_payload(&config.sps, &config.pps) else {
                tracing::warn!("the encoder produced an unusable decoder configuration");
                self.drop_picture();
                return Ok(());
            };
            let width = if config.width > 0 {
                config.width
            } else {
                self.format.width
            };
            let height = if config.height > 0 {
                config.height
            } else {
                self.format.height
            };
            self.send(&codec_header(codec.len(), timestamp, width, height), timer)?;
            self.send(&codec, timer)?;
            self.config = Some(config.clone());
        }
        let size = payload.len() + self.cipher.overhead();
        let head = video_header(size, picture.key, timestamp, timeline);
        let body = self
            .cipher
            .encrypt(&payload, &head)
            .map_err(io::Error::other)?;
        self.send(&head, timer)?;
        self.send(&body, timer)?;
        self.last_timestamp = timestamp;
        self.wait_key = false;
        self.state.sent.fetch_add(1, Relaxed);
        let sent = Instant::now();
        if self.next_heartbeat.is_none() {
            // Receivers start the sound with the picture.
            self.state.picture_sent.store(true, Relaxed);
            self.next_heartbeat = Some(sent + HEARTBEAT);
        }
        let now = self.state.clock.local(sent);
        let sample = Sample {
            encode: (self.state.clock.media_ms(picture.encoded, now) - captured).max(0.0),
            deliver: now - self.state.clock.media_ms(picture.encoded, now),
            late: now - captured > VIDEO_LEAD_MS,
            bytes: body.len(),
        };
        let totals = Totals {
            dropped: self.state.dropped.load(Relaxed),
            queued: self
                .queued
                .load(Relaxed)
                .saturating_sub(picture.annex_b.len()),
            clock_requests: self.state.timing_requests.load(Relaxed),
            sound: self.state.sound.load(Relaxed),
            answers_time: self.state.answers_time,
        };
        if let Some(out) = self.report.add(sample, now, totals) {
            if out.first {
                tracing::info!("{}", out.line);
            } else {
                tracing::debug!("{}", out.line);
            }
            if out.no_clock_requests {
                tracing::warn!(
                    "the receiver has not asked this PC for the time, so it may hold the first picture"
                );
            }
        }
        Ok(())
    }
}

/// One picture as the report counts it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Sample {
    /// Capture to encoded, ms.
    pub encode: f64,
    /// Encoded to sent, ms.
    pub deliver: f64,
    /// Sent later than VIDEO_LEAD_MS after its capture: a receiver may skip it.
    pub late: bool,
    pub bytes: usize,
}

/// Figures of the whole session at the time of a report.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Totals {
    pub dropped: u64,
    pub queued: usize,
    pub clock_requests: u64,
    pub sound: bool,
    /// NTP: we answer the receiver's timing requests.
    pub answers_time: bool,
}

/// A report that is due.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReportLine {
    pub line: String,
    /// The first report goes to the normal log, so a report from a classroom shows how the
    /// stream started; later ones are debug.
    pub first: bool,
    /// Only NTP receivers ask us for the time; without it they cannot place later pictures.
    pub no_clock_requests: bool,
}

/// Where the time goes and what is sent, every 10 s.
#[derive(Debug, Default)]
pub(crate) struct Report {
    start: Option<f64>,
    pictures: u64,
    bytes: usize,
    encode: f64,
    encode_max: f64,
    deliver: f64,
    deliver_max: f64,
    late: u64,
    reported: bool,
}

impl Report {
    /// Counts a picture sent at `now` (ms) and returns the report when 10 s are over.
    pub(crate) fn add(&mut self, s: Sample, now: f64, totals: Totals) -> Option<ReportLine> {
        self.pictures += 1;
        self.bytes += s.bytes;
        self.encode += s.encode;
        self.encode_max = self.encode_max.max(s.encode);
        self.deliver += s.deliver;
        self.deliver_max = self.deliver_max.max(s.deliver);
        self.late += u64::from(s.late);
        let start = *self.start.get_or_insert(now);
        if now - start < REPORT_MS {
            return None;
        }
        let secs = (now - start) / 1000.0;
        let n = self.pictures as f64;
        let line = format!(
            "mirroring: {:.1} fps, {:.0} kbit/s, capture->encoded {:.1} ms (max {:.0}), \
             encoded->sent {:.1} ms (max {:.0}), late {}, dropped {}, queued {} B, \
             clock requests {}, sound {}",
            n / secs,
            self.bytes as f64 * 8.0 / secs / 1000.0,
            self.encode / n,
            self.encode_max,
            self.deliver / n,
            self.deliver_max,
            self.late,
            totals.dropped,
            totals.queued,
            totals.clock_requests,
            if totals.sound { "on" } else { "off" },
        );
        let out = ReportLine {
            line,
            first: !self.reported,
            no_clock_requests: totals.answers_time && totals.clock_requests == 0,
        };
        *self = Self {
            start: Some(now),
            reported: true,
            ..Self::default()
        };
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPS: &[u8] = &[
        0x67, 0x64, 0x00, 0x2a, 0xac, 0xd9, 0x40, 0x78, 0x02, 0x27, 0xe5, 0xc0, 0x5a, 0x80, 0x80,
        0x80, 0xa0, 0x00, 0x00, 0x03, 0x00, 0x20, 0x00, 0x00, 0x07, 0x81, 0xe3, 0x06, 0x32, 0xc0,
    ];
    const PPS: &[u8] = &[0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0];

    // From "codec packet, avcC parsing and NAL length rewriting" of mirror.test.ts. The engine
    // hands over Annex B with the parameter sets apart, so the avcC parsing of WebCodecs has no
    // counterpart and the rewriting starts from start codes.
    #[test]
    fn codec_packet_and_nal_rewriting() {
        let p = codec_payload(SPS, PPS).expect("codec");
        assert_eq!(p[..6], [1, 0x64, 0x00, 0x2a, 0xff, 0xe1]);
        assert_eq!(p[p.len() - 4..], [2, 0, 0, 0]);
        assert_eq!(u16::from_be_bytes([p[6], p[7]]) as usize, SPS.len());
        assert_eq!(p[8..8 + SPS.len()], *SPS);
        assert!(codec_payload(&[0x67, 1], PPS).is_none());
        assert!(codec_payload(SPS, &[]).is_none());
        // 3- and 4-byte start codes become 4-byte lengths; parameter sets, delimiters and
        // filler are left out, SEI stays.
        let annex_b = [
            0, 0, 0, 1, 0x09, 0xf0, 0, 0, 0, 1, 0x67, 0x64, 0, 0, 1, 0x68, 0xee, 0, 0, 1, 0x06,
            0x05, 0, 0, 0, 1, 0x65, 0xaa, 0xbb, 0, 0, 1, 0x0c, 0xff,
        ];
        assert_eq!(
            picture_payload(&annex_b).expect("payload"),
            [0, 0, 0, 2, 0x06, 0x05, 0, 0, 0, 3, 0x65, 0xaa, 0xbb]
        );
        assert_eq!(
            picture_payload(&[0, 0, 1, 0x41, 0xaa, 0, 0, 1, 0x06]).expect("payload"),
            [0, 0, 0, 2, 0x41, 0xaa, 0, 0, 0, 1, 0x06]
        );
        assert!(picture_payload(&[0, 9, 1]).is_none());
        assert!(picture_payload(&[0, 0, 1, 0x67, 0x64]).is_none());
    }

    #[test]
    fn packet_headers() {
        let c = codec_header(40, 0x0102, 1280, 720);
        assert_eq!(c[..8], [40, 0, 0, 0, 1, 0, 0x16, 0x01]);
        assert_eq!(c[8..10], [2, 1]);
        for at in [16, 40, 56] {
            assert_eq!(c[at..at + 4], 1280f32.to_le_bytes());
            assert_eq!(c[at + 4..at + 8], 720f32.to_le_bytes());
        }
        let v = video_header(500, true, 7, 0x99);
        assert_eq!(v[..6], [0xf4, 1, 0, 0, 0, 0x10]);
        assert_eq!(v[40], 0x99);
        assert_eq!(video_header(1, false, 7, 0)[5], 0);
        let h = heartbeat_header();
        assert_eq!(h[..8], [0, 0, 0, 0, 2, 0, 0x1e, 0]);
    }

    #[test]
    fn ciphers_follow_the_receivers_derivation() {
        // AES-CTR: one key stream across pictures, so two halves equal one whole.
        let key = [7u8; 16];
        let data: Vec<u8> = (0..100u8).collect();
        let mut a = PictureCipher::aes(&key, 42).expect("aes");
        let mut b = PictureCipher::aes(&key, 42).expect("aes");
        let whole = a.encrypt(&data, &[]).expect("whole");
        let mut halves = b.encrypt(&data[..37], &[]).expect("first");
        halves.extend(b.encrypt(&data[37..], &[]).expect("second"));
        assert_eq!(whole, halves);
        let derive = |label: &str| sha512(&[format!("{label}42").as_bytes(), &key])[..16].to_vec();
        let mut check = AesCtr::new(
            &derive("AirPlayStreamKey").try_into().expect("16"),
            &derive("AirPlayStreamIV").try_into().expect("16"),
        )
        .expect("ctr");
        assert_eq!(check.encrypt(&data).expect("ctr"), whole);
        // ChaCha: the header is authenticated and the counter counts pictures.
        let secret = [3u8; 32];
        let mut c = PictureCipher::chacha(&secret, 42).expect("chacha");
        assert_eq!(c.overhead(), 16);
        let head = video_header(116, true, 1, 2);
        let sealed = c.encrypt(&data, &head).expect("seal");
        let second = c.encrypt(&data, &head).expect("seal");
        let k = chacha::hkdf(
            &secret,
            "DataStream-Salt42",
            "DataStream-Output-Encryption-Key",
        )
        .expect("key");
        assert_eq!(
            chacha::open(&k, chacha::counter_nonce(0), &sealed, &head).expect("open"),
            data
        );
        assert_eq!(
            chacha::open(&k, chacha::counter_nonce(1), &second, &head).expect("open"),
            data
        );
        assert!(chacha::open(&k, chacha::counter_nonce(0), &sealed, &[0; 128]).is_err());
    }

    fn totals(clock_requests: u64, answers_time: bool) -> Totals {
        Totals {
            dropped: 3,
            queued: 512,
            clock_requests,
            sound: true,
            answers_time,
        }
    }

    // The diagnostics of main c24dde9: late pictures against VIDEO_LEAD_MS, clock requests, the
    // first report at info level, the warning about a receiver that never asked for the time.
    #[test]
    fn the_report_counts_late_pictures_and_clock_requests() {
        let mut r = Report::default();
        let on_time = Sample {
            encode: 10.0,
            deliver: 5.0,
            late: false,
            bytes: 1000,
        };
        let late = Sample {
            late: true,
            deliver: 300.0,
            ..on_time
        };
        assert!(r.add(on_time, 0.0, totals(0, true)).is_none());
        assert!(r.add(late, 5000.0, totals(0, true)).is_none());
        let first = r.add(on_time, 10_000.0, totals(0, true)).expect("a report");
        assert!(first.first);
        assert!(first.no_clock_requests);
        assert!(first.line.contains("0.3 fps"), "{}", first.line);
        assert!(first.line.contains("encoded->sent 103.3 ms (max 300)"));
        for part in [
            "late 1,",
            "dropped 3,",
            "queued 512 B,",
            "clock requests 0,",
            "sound on",
        ] {
            assert!(first.line.contains(part), "{part} in {}", first.line);
        }
        assert!(r.add(on_time, 15_000.0, totals(4, true)).is_none());
        let second = r.add(on_time, 20_000.0, totals(4, true)).expect("a report");
        assert!(!second.first, "later reports are debug");
        assert!(!second.no_clock_requests);
        assert!(second.line.contains("late 0,"));
        assert!(second.line.contains("clock requests 4,"));
        // PTP receivers never ask: no warning.
        let mut ptp = Report::default();
        assert!(ptp.add(on_time, 0.0, totals(0, false)).is_none());
        let line = ptp
            .add(on_time, 10_000.0, totals(0, false))
            .expect("report");
        assert!(!line.no_clock_requests);
    }
}
