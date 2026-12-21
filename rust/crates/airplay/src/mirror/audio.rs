// SPDX-License-Identifier: GPL-3.0-or-later
//! Sound of screen mirroring: the real-time audio stream (type 96) of a session. Protocol
//! knowledge from doubletake (LGPL-3.0-or-later), audio.go (AudioStream, audioChaChaAAD,
//! nextAudioChaChaNonce, sendSyncPacketAt, handleAudioControlPacket, encodeALACVerbatim).
//!
//! Wire format (UDP):
//!  - data, to the receiver's dataPort from a socket of its own: RTP header (0x80, PT 0x60, seq,
//!    time in samples, SSRC 0), payload one ALAC frame of 352 stereo samples (verbatim, with the
//!    sample count). CoreUtils receivers: ChaCha20-Poly1305 with the 32-byte shk of the audio
//!    descriptor, nonce 4 zero bytes and a 64-bit little-endian counter, header bytes 4..12 as
//!    additional data; the packet is header, cipher text, tag and the 8 nonce bytes. FairPlay
//!    receivers: AES-128-CBC with the FairPlay key and eiv, restarted for every packet, the tail
//!    that fills no block in the clear.
//!  - sync, to the receiver's controlPort from the socket named in SETUP: before the first packet
//!    (0x90) and every second (0x80). NTP: 0xd4, playhead, NTP time, current RTP time (20 bytes).
//!    PTP: 0xd7, playhead, nanoseconds on the receiver's time line, playhead, time line (28
//!    bytes). Playhead = current RTP time - latency: a sample captured now sounds `latency`
//!    later, as a picture shows VIDEO_LEAD_MS after its capture.
//!  - retransmissions: the receiver asks on the control socket (0x80 0xd5 id first count); the
//!    answer is 0x80 0xd6 id and the original datagram.

use super::MediaState;
use super::clock::Timing;
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use farscreen_core::{PcmBlock, PcmTarget, PcmWriter};
use farscreen_crypto::aes::AesCbc;
use farscreen_crypto::{CryptoError, chacha};
use farscreen_net::timer::raise_thread_priority;
use farscreen_raop::packets::{
    Backlog, FRAMES_PER_PACKET, PT_RESEND_REQ, PT_RESEND_RSP, SAMPLE_RATE, alac_verbatim_frame,
    audio_header,
};
use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};

const PT_SYNC_NTP: u8 = 0xd4;
const PT_SYNC_PTP: u8 = 0xd7;
const HISTORY: usize = 512;
const SYNC_EVERY: Duration = Duration::from_secs(1);
/// A jump of the capture's sample count beyond this starts a new time line.
const MAX_GAP_FRAMES: i64 = SAMPLE_RATE as i64;
/// Blocks that may wait for the thread (2 s).
const QUEUE_BLOCKS: usize = 256;
/// How often the thread looks at the control socket when no sound comes.
const POLL: Duration = Duration::from_millis(5);
const SPF: usize = FRAMES_PER_PACKET as usize;

/// How the sound is encrypted.
#[derive(Clone)]
pub(crate) enum Security {
    None,
    /// AES-128-CBC with the FairPlay stream key and eiv.
    Aes {
        key: [u8; 16],
        iv: [u8; 16],
    },
    /// ChaCha20-Poly1305 with the shk of the audio descriptor.
    Chacha([u8; 32]),
}

impl Security {
    /// As the debug log names it.
    pub(crate) fn name(&self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Aes { .. } => "aes",
            Self::Chacha(_) => "chacha",
        }
    }
}

enum Cipher {
    None,
    Aes(AesCbc),
    Chacha { key: [u8; 32], counter: u64 },
}

impl Cipher {
    fn new(security: &Security) -> Result<Self, CryptoError> {
        Ok(match security {
            Security::None => Self::None,
            Security::Aes { key, iv } => Self::Aes(AesCbc::new(key, *iv)?),
            Security::Chacha(key) => Self::Chacha {
                key: *key,
                counter: 0,
            },
        })
    }
}

/// One RTP sound datagram, encrypted as the cipher says.
fn audio_packet(
    payload: &[u8],
    seq: u16,
    rtp: u32,
    cipher: &mut Cipher,
) -> Result<Vec<u8>, CryptoError> {
    let header = audio_header(false, seq, rtp, 0);
    let mut packet = Vec::with_capacity(12 + payload.len() + 24);
    packet.extend_from_slice(&header);
    match cipher {
        Cipher::None => packet.extend_from_slice(payload),
        Cipher::Aes(aes) => {
            packet.extend_from_slice(payload);
            aes.encrypt(&mut packet[12..])?;
        }
        Cipher::Chacha { key, counter } => {
            let tail = counter.to_le_bytes();
            let nonce = chacha::counter_nonce(*counter);
            *counter += 1;
            packet.extend(chacha::seal(key, nonce, payload, &header[4..12])?);
            packet.extend_from_slice(&tail);
        }
    }
    Ok(packet)
}

/// A sync packet. `network`: NTP time since 1900 or nanoseconds on the receiver's time line.
fn sync_packet(
    timing: Timing,
    first: bool,
    playhead: u32,
    rtp_now: u32,
    network: u64,
    timeline: u64,
) -> Vec<u8> {
    let ptp = timing == Timing::Ptp;
    let mut p = vec![0u8; if ptp { 28 } else { 20 }];
    p[0] = if first { 0x90 } else { 0x80 };
    p[1] = if ptp { PT_SYNC_PTP } else { PT_SYNC_NTP };
    // Mirroring sessions put 4 here (classic AirPlay sound uses 7).
    p[2..4].copy_from_slice(&4u16.to_be_bytes());
    p[4..8].copy_from_slice(&playhead.to_be_bytes());
    p[8..16].copy_from_slice(&network.to_be_bytes());
    if ptp {
        p[16..20].copy_from_slice(&playhead.to_be_bytes());
        p[20..28].copy_from_slice(&timeline.to_be_bytes());
    } else {
        p[16..20].copy_from_slice(&rtp_now.to_be_bytes());
    }
    p
}

/// What the sound thread needs.
pub(crate) struct AudioSetup {
    /// Its own socket for the sound.
    pub data: UdpSocket,
    /// The socket whose port went into SETUP: sync packets and retransmissions.
    pub control: UdpSocket,
    pub data_to: SocketAddr,
    pub control_to: SocketAddr,
    pub security: Security,
    pub latency_frames: u32,
}

enum Message {
    Block(PcmBlock, Instant),
    Flush,
}

/// The writer the engine gets: never blocks, hands blocks to the thread.
struct Writer {
    state: Arc<MediaState>,
    to: Sender<Message>,
}

impl PcmWriter for Writer {
    fn write(&mut self, block: PcmBlock) {
        // Receivers start the sound with the picture: nothing goes before it.
        if !self.state.is_ended() && self.state.picture_sent.load(Relaxed) {
            let _ = self.to.try_send(Message::Block(block, Instant::now()));
        }
    }

    fn flush(&mut self) {
        let _ = self.to.try_send(Message::Flush);
    }
}

/// Starts the sound thread; it sends nothing before the first picture went out.
pub(crate) fn start(setup: AudioSetup, state: Arc<MediaState>) -> io::Result<PcmTarget> {
    let cipher = Cipher::new(&setup.security).map_err(io::Error::other)?;
    setup.control.set_nonblocking(true)?;
    let (to, from) = crossbeam_channel::bounded(QUEUE_BLOCKS);
    let writer = Writer {
        state: state.clone(),
        to,
    };
    let mut sound = Sound {
        state,
        setup,
        cipher,
        seq: 1,
        rtp: FRAMES_PER_PACKET,
        backlog: Backlog::new(HISTORY),
        anchor: None,
        lateness: f64::INFINITY,
        next_index: None,
        next_sync: None,
    };
    std::thread::Builder::new()
        .name("farscreen-mirror-sound".into())
        .spawn(move || {
            let _ = raise_thread_priority();
            sound.run(&from);
        })?;
    Ok(PcmTarget {
        sample_rate: SAMPLE_RATE,
        block_frames: FRAMES_PER_PACKET,
        writer: Box::new(writer),
    })
}

/// The sender half of the stream. Blocks come from the capture in real time; the sample clock is
/// mapped to local time from their arrival (never later than a block could have been captured),
/// then to the receiver's clock by the session's clock.
struct Sound {
    state: Arc<MediaState>,
    setup: AudioSetup,
    cipher: Cipher,
    seq: u16,
    /// RTP time of the next packet.
    rtp: u32,
    backlog: Backlog,
    /// Local ms at which the sample with this RTP time was captured.
    anchor: Option<(f64, u32)>,
    /// Smallest lateness of a block against the anchor since the last sync (ms).
    lateness: f64,
    next_index: Option<u64>,
    /// Set once the first picture went out.
    next_sync: Option<Instant>,
}

impl Sound {
    fn run(&mut self, from: &Receiver<Message>) {
        let mut open = true;
        while !self.state.is_stopped() {
            if self.next_sync.is_none() && self.state.picture_sent.load(Relaxed) {
                self.next_sync = Some(Instant::now() + SYNC_EVERY);
            }
            let message = if open {
                match from.recv_timeout(POLL) {
                    Ok(message) => Some(message),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => {
                        open = false;
                        None
                    }
                }
            } else {
                std::thread::sleep(POLL);
                None
            };
            match message {
                Some(Message::Block(block, arrived)) => self.write(&block, arrived),
                Some(Message::Flush) => self.flush(),
                None => {}
            }
            self.read_control();
            if let Some(at) = self.next_sync
                && Instant::now() >= at
            {
                self.sync(false);
                self.next_sync = Some(at + SYNC_EVERY);
            }
        }
    }

    fn running(&self) -> bool {
        self.next_sync.is_some()
    }

    /// Interleaved stereo at 44.1 kHz.
    fn write(&mut self, block: &PcmBlock, arrived: Instant) {
        if !self.running() || self.state.is_ended() {
            return;
        }
        let frames = block.samples.len() / 2;
        let whole = frames / SPF * SPF;
        if whole == 0 {
            return;
        }
        let now = self.state.clock.local(arrived);
        // A gap in the capture (samples lost, pipeline restarted): a short one stays silent on the
        // receiver, anything else starts a new time line.
        if let Some(next) = self.next_index
            && block.first_frame != next
        {
            let gap = block.first_frame as i64 - next as i64;
            if gap > 0 && gap < MAX_GAP_FRAMES {
                self.rtp = self.rtp.wrapping_add(gap as u32);
            } else {
                self.anchor = None;
            }
        }
        self.next_index = Some(block.first_frame + frames as u64);
        // The first sample of this block was captured no later than this.
        let captured = now - whole as f64 * 1000.0 / f64::from(SAMPLE_RATE);
        match &mut self.anchor {
            None => {
                self.anchor = Some((captured, self.rtp));
                self.lateness = f64::INFINITY;
                self.sync(true);
            }
            Some((ms, rtp)) => {
                let elapsed = self.rtp.wrapping_sub(*rtp) as i32;
                let expected = *ms + f64::from(elapsed) * 1000.0 / f64::from(SAMPLE_RATE);
                let late = captured - expected;
                // Earlier than the mapping allows: the mapping was too late (a delay at the start).
                if late < 0.0 {
                    *ms += late;
                }
                self.lateness = self.lateness.min(late.max(0.0));
            }
        }
        for frame in block.samples[..whole * 2].as_chunks::<{ SPF * 2 }>().0 {
            match alac_verbatim_frame(frame, FRAMES_PER_PACKET, true) {
                Ok(payload) => self.send(&payload),
                Err(_) => return,
            }
        }
    }

    /// After a pause or a change of the input: the next block starts a new time line.
    fn flush(&mut self) {
        self.anchor = None;
        self.next_index = None;
    }

    fn send(&mut self, payload: &[u8]) {
        let seq = self.seq;
        match audio_packet(payload, seq, self.rtp, &mut self.cipher) {
            Ok(packet) => {
                let _ = self.setup.data.send_to(&packet, self.setup.data_to);
                self.backlog.put(seq, packet);
            }
            Err(e) => tracing::debug!("sound packet: {e}"),
        }
        self.seq = seq.wrapping_add(1);
        self.rtp = self.rtp.wrapping_add(FRAMES_PER_PACKET);
    }

    /// Maps "now" on the sample clock to the receiver's clock.
    fn sync(&mut self, first: bool) {
        let Some((anchor_ms, anchor_rtp)) = self.anchor else {
            return;
        };
        let (at, rtp_now) = if first {
            (anchor_ms, anchor_rtp)
        } else {
            // Blocks that kept arriving late mean the sound card runs slower than this computer's
            // clock: follow it slowly, at most a millisecond per second.
            let mut ms = anchor_ms;
            if self.lateness.is_finite() && self.lateness > 2.0 {
                ms += self.lateness.min(1.0);
                self.anchor = Some((ms, anchor_rtp));
            }
            self.lateness = f64::INFINITY;
            let at = self.state.clock.now();
            let frames = ((at - ms) * f64::from(SAMPLE_RATE) / 1000.0).round() as i64;
            (at, anchor_rtp.wrapping_add(frames as u32))
        };
        let Some((network, timeline)) = self.state.clock.sound(at) else {
            return;
        };
        let playhead = rtp_now.wrapping_sub(self.setup.latency_frames);
        let timing = self.state.clock.timing;
        let packet = sync_packet(timing, first, playhead, rtp_now, network, timeline);
        let _ = self.setup.control.send_to(&packet, self.setup.control_to);
    }

    fn read_control(&mut self) {
        let mut buf = [0u8; 64];
        loop {
            match self.setup.control.recv_from(&mut buf) {
                Ok((n, from)) => self.on_control(&buf[..n], from),
                // Windows reports an ICMP answer to an earlier packet here; the socket works on.
                Err(e) if e.kind() == io::ErrorKind::ConnectionReset => {}
                Err(_) => return,
            }
        }
    }

    /// Answers a request for retransmission. Only the receiver is answered: one request may ask
    /// for 513 packets, which would make us an amplifier for a forged sender address.
    fn on_control(&mut self, msg: &[u8], from: SocketAddr) {
        if self.state.is_ended()
            || from.ip() != self.setup.control_to.ip()
            || msg.len() != 8
            || msg[0] != 0x80
            || msg[1] != 0x80 | PT_RESEND_REQ
        {
            return;
        }
        let id = [msg[2], msg[3]];
        let first = u16::from_be_bytes([msg[4], msg[5]]);
        let count = u16::from_be_bytes([msg[6], msg[7]]).min(HISTORY as u16 + 1);
        let head = [0x80, 0x80 | PT_RESEND_RSP, id[0], id[1]];
        for i in 0..count {
            let seq = first.wrapping_add(i);
            let mut out = head.to_vec();
            match self.backlog.get(seq) {
                Some(packet) => out.extend_from_slice(packet),
                None => {
                    // Gone: tell the receiver to stop asking for it.
                    out.extend_from_slice(&seq.to_be_bytes());
                    out.extend_from_slice(&[0, 0]);
                    let _ = self.setup.control.send_to(&out, from);
                    return;
                }
            }
            let _ = self.setup.control.send_to(&out, from);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_packets_of_both_timings() {
        let ntp = sync_packet(Timing::Ntp, true, 100, 6715, 0x0102_0304_0506_0708, 0);
        assert_eq!(ntp.len(), 20);
        assert_eq!(ntp[..4], [0x90, 0xd4, 0, 4]);
        assert_eq!(ntp[4..8], 100u32.to_be_bytes());
        assert_eq!(ntp[8..16], 0x0102_0304_0506_0708u64.to_be_bytes());
        assert_eq!(ntp[16..20], 6715u32.to_be_bytes());
        let ptp = sync_packet(Timing::Ptp, false, 100, 6715, 5, 0x99);
        assert_eq!(ptp.len(), 28);
        assert_eq!(ptp[..2], [0x80, 0xd7]);
        assert_eq!(ptp[16..20], 100u32.to_be_bytes());
        assert_eq!(ptp[20..28], 0x99u64.to_be_bytes());
    }

    #[test]
    fn sound_packets_of_each_security() {
        let payload: Vec<u8> = (0..40u8).collect();
        let plain = audio_packet(&payload, 3, 352, &mut Cipher::None).expect("plain");
        assert_eq!(plain[..12], [0x80, 0x60, 0, 3, 0, 0, 1, 0x60, 0, 0, 0, 0]);
        assert_eq!(plain[12..], payload[..]);
        // AES-CBC: whole blocks encrypted, the 8 bytes of the tail in the clear.
        let security = Security::Aes {
            key: [1; 16],
            iv: [2; 16],
        };
        let mut aes = Cipher::new(&security).expect("aes");
        let sealed = audio_packet(&payload, 3, 352, &mut aes).expect("aes");
        assert_eq!(sealed.len(), 52);
        assert_ne!(sealed[12..44], payload[..32]);
        assert_eq!(sealed[44..], payload[32..]);
        // ChaCha: the header's time and SSRC as additional data, the counter at the end.
        let mut c = Cipher::new(&Security::Chacha([5; 32])).expect("chacha");
        let first = audio_packet(&payload, 3, 352, &mut c).expect("chacha");
        let second = audio_packet(&payload, 4, 704, &mut c).expect("chacha");
        assert_eq!(first.len(), 12 + 40 + 16 + 8);
        assert_eq!(first[first.len() - 8..], 0u64.to_le_bytes());
        assert_eq!(second[second.len() - 8..], 1u64.to_le_bytes());
        let body = &first[12..first.len() - 8];
        let opened = chacha::open(&[5; 32], chacha::counter_nonce(0), body, &first[4..12]);
        assert_eq!(opened.expect("open"), payload);
    }

    /// What arrives at `socket` within 300 ms (non-blocking polls: read timeouts lose loopback
    /// datagrams on Windows).
    fn received(socket: &UdpSocket) -> Option<Vec<u8>> {
        let end = Instant::now() + Duration::from_millis(300);
        let mut buf = [0u8; 2048];
        while Instant::now() < end {
            if let Ok((n, _)) = socket.recv_from(&mut buf) {
                return Some(buf[..n].to_vec());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        None
    }

    // Not in mirror.test.ts. One 8-byte request asks for up to 513 kept packets: answering
    // whoever sent it would make the sender an amplifier for forged requests.
    #[test]
    fn retransmissions_go_only_to_the_receiver() {
        let bind = || UdpSocket::bind("127.0.0.1:0").expect("bind");
        let asker = bind();
        asker.set_nonblocking(true).expect("nonblocking");
        let from = asker.local_addr().expect("addr");
        // A receiver elsewhere; nothing is bound there.
        let receiver = SocketAddr::from(([127, 0, 0, 2], 9));
        let setup = AudioSetup {
            data: bind(),
            control: bind(),
            data_to: receiver,
            control_to: receiver,
            security: Security::None,
            latency_frames: 0,
        };
        let clock = super::super::clock::Clock::new(Timing::Ntp);
        let mut sound = Sound {
            state: Arc::new(MediaState::new(clock)),
            setup,
            cipher: Cipher::None,
            seq: 2,
            rtp: FRAMES_PER_PACKET,
            backlog: Backlog::new(HISTORY),
            anchor: None,
            lateness: f64::INFINITY,
            next_index: None,
            next_sync: None,
        };
        sound.backlog.put(1, vec![0x80, 0x60, 0, 1]);
        let request = [0x80, 0xd5, 0, 7, 0, 1, 0, 1];
        sound.on_control(&request, from);
        assert_eq!(received(&asker), None, "a stranger got a retransmission");
        // The same request from the receiver's address is answered.
        sound.setup.control_to = from;
        sound.on_control(&request, from);
        assert_eq!(
            received(&asker),
            Some(vec![0x80, 0xd6, 0, 7, 0x80, 0x60, 0, 1])
        );
    }
}
