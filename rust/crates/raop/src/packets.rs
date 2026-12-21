//! Wire formats of AirPlay 1 sound: ALAC frames without compression, RTP packets for sound, sync,
//! timing and retransmission, NTP time and volume. Pure functions, no I/O. The sound of mirroring
//! (airplay) uses them too.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Sample pairs per second.
pub const SAMPLE_RATE: u32 = 44_100;
/// Sample pairs in every packet.
pub const FRAMES_PER_PACKET: u32 = 352;
/// Interleaved stereo samples in every packet.
pub const SAMPLES_PER_PACKET: usize = FRAMES_PER_PACKET as usize * 2;
/// Seconds from 1900, where NTP counts from, to 1970.
pub const NTP_UNIX_OFFSET: u64 = 2_208_988_800;
/// Latency that receivers add on top of the one in sync packets (shairport-sync, Apple devices).
pub const RECEIVER_LATENCY_FRAMES: u32 = 11_025;

/// Payload type of sound.
pub const PT_AUDIO: u8 = 0x60;
/// Payload type of a timing request.
pub const PT_TIMING_REQ: u8 = 0x52;
/// Payload type of a timing answer.
pub const PT_TIMING_RSP: u8 = 0x53;
/// Payload type of a sync packet.
pub const PT_SYNC: u8 = 0x54;
/// Payload type of a request for retransmission.
pub const PT_RESEND_REQ: u8 = 0x55;
/// Payload type of a retransmission.
pub const PT_RESEND_RSP: u8 = 0x56;

/// Time from the start of a stream to packet `index`, rounded up to whole nanoseconds so that
/// [`packets_in`] of it is `index`. Computed from the index each time: no drift by rounding.
pub fn packet_offset(index: u64) -> Duration {
    let nanos = (u128::from(index) * u128::from(FRAMES_PER_PACKET) * 1_000_000_000)
        .div_ceil(u128::from(SAMPLE_RATE));
    Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
}

/// Whole packets that fit into `elapsed`.
pub fn packets_in(elapsed: Duration) -> u64 {
    let packets = elapsed.as_nanos() * u128::from(SAMPLE_RATE)
        / (u128::from(FRAMES_PER_PACKET) * 1_000_000_000);
    u64::try_from(packets).unwrap_or(u64::MAX)
}

/// The wall clock of one session, read through the monotonic clock so that a change of the
/// computer's time does not jump.
#[derive(Debug, Clone, Copy)]
pub struct SessionClock {
    wall: Duration,
    mono: Instant,
}

impl SessionClock {
    /// Anchors the wall clock now.
    pub fn new() -> Self {
        let wall = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        Self {
            wall,
            mono: Instant::now(),
        }
    }

    /// Time since 1970 at the moment `at`.
    pub fn wall_at(&self, at: Instant) -> Duration {
        match at.checked_duration_since(self.mono) {
            Some(later) => self.wall + later,
            None => self.wall.saturating_sub(self.mono - at),
        }
    }

    /// Time since 1970 now.
    pub fn now(&self) -> Duration {
        self.wall_at(Instant::now())
    }
}

impl Default for SessionClock {
    fn default() -> Self {
        Self::new()
    }
}

/// Seconds since 1900 and the 32-bit fraction of a time since 1970.
pub fn ntp_time(since_1970: Duration) -> (u32, u32) {
    let seconds = since_1970.as_secs().wrapping_add(NTP_UNIX_OFFSET) as u32;
    let fraction = (u64::from(since_1970.subsec_nanos()) << 32) / 1_000_000_000;
    (seconds, fraction as u32)
}

/// Fewer samples than the frame needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("not enough PCM for one ALAC frame")]
pub struct NotEnoughPcm;

/// Writes bits from the most significant one on.
struct Bits {
    out: Vec<u8>,
    used: usize,
}

impl Bits {
    fn with_capacity(bytes: usize) -> Self {
        Self {
            out: Vec::with_capacity(bytes),
            used: 0,
        }
    }

    fn push(&mut self, value: u32, count: u32) {
        for bit in (0..count).rev() {
            if self.used.is_multiple_of(8) {
                self.out.push(0);
            }
            if (value >> bit) & 1 == 1 {
                let last = self.out.len() - 1;
                self.out[last] |= 0x80 >> (self.used % 8);
            }
            self.used += 1;
        }
    }
}

/// ALAC "escape" frame (no compression) of one stereo pair element with 16-bit samples. `pcm` is
/// interleaved left and right, at least `frames * 2` samples. Without the explicit size a frame of
/// 352 pairs is 1412 bytes (as owntone sends), with it 1416 bytes (libraop, mirroring).
pub fn alac_verbatim_frame(
    pcm: &[i16],
    frames: u32,
    explicit_size: bool,
) -> Result<Vec<u8>, NotEnoughPcm> {
    let samples = frames as usize * 2;
    let pcm = pcm.get(..samples).ok_or(NotEnoughPcm)?;
    let mut bits = Bits::with_capacity(samples * 2 + 8);
    // Element: channel pair, tag 0, 12 unused bits.
    bits.push(1, 3);
    bits.push(0, 4);
    bits.push(0, 12);
    bits.push(u32::from(explicit_size), 1);
    // No shift, escape (uncompressed).
    bits.push(0, 2);
    bits.push(1, 1);
    if explicit_size {
        bits.push(frames, 32);
    }
    for &sample in pcm {
        bits.push(u32::from(sample as u16), 16);
    }
    // End tag.
    bits.push(7, 3);
    Ok(bits.out)
}

/// Samples in network order, the payload of L16.
pub fn l16_payload(pcm: &[i16]) -> Vec<u8> {
    pcm.iter().flat_map(|sample| sample.to_be_bytes()).collect()
}

/// RTP header of a sound packet. `marker` on the first packet after RECORD or FLUSH.
pub fn audio_header(marker: bool, seq: u16, ts: u32, ssrc: u32) -> [u8; 12] {
    let mut header = [0; 12];
    header[0] = 0x80;
    header[1] = if marker { 0x80 | PT_AUDIO } else { PT_AUDIO };
    header[2..4].copy_from_slice(&seq.to_be_bytes());
    header[4..8].copy_from_slice(&ts.to_be_bytes());
    header[8..12].copy_from_slice(&ssrc.to_be_bytes());
    header
}

/// Sync packet: `head_ts`, the timestamp of the next sound packet, is due at `reference` (time
/// since 1970) at the sender, and the receiver plays it `sync_latency` frames (plus its own 11025)
/// later.
pub fn sync_packet(first: bool, head_ts: u32, sync_latency: u32, reference: Duration) -> [u8; 20] {
    let mut packet = [0; 20];
    packet[0] = if first { 0x90 } else { 0x80 };
    packet[1] = 0x80 | PT_SYNC;
    packet[2..4].copy_from_slice(&7u16.to_be_bytes());
    packet[4..8].copy_from_slice(&head_ts.wrapping_sub(sync_latency).to_be_bytes());
    let (seconds, fraction) = ntp_time(reference);
    packet[8..12].copy_from_slice(&seconds.to_be_bytes());
    packet[12..16].copy_from_slice(&fraction.to_be_bytes());
    packet[16..20].copy_from_slice(&head_ts.to_be_bytes());
    packet
}

/// Answer to a timing request, or `None` when `request` is not one. `now` is the time since 1970.
pub fn timing_reply(request: &[u8], now: Duration) -> Option<[u8; 32]> {
    if request.len() < 32 || request[1] & 0x7f != PT_TIMING_REQ {
        return None;
    }
    let mut out = [0; 32];
    out[0] = 0x80;
    out[1] = 0x80 | PT_TIMING_RSP;
    out[2..4].copy_from_slice(&7u16.to_be_bytes());
    // The sender's own time comes back as the origin.
    out[8..16].copy_from_slice(&request[24..32]);
    let (seconds, fraction) = ntp_time(now);
    for at in [16, 24] {
        out[at..at + 4].copy_from_slice(&seconds.to_be_bytes());
        out[at + 4..at + 8].copy_from_slice(&fraction.to_be_bytes());
    }
    Some(out)
}

/// A receiver asks for `count` packets from sequence number `first` on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResendRequest {
    /// First sequence number asked for.
    pub first: u16,
    /// How many packets from there.
    pub count: u16,
}

/// Reads a request for retransmission (0xD5).
pub fn parse_resend_request(message: &[u8]) -> Option<ResendRequest> {
    if message.len() < 8 || message[1] & 0x7f != PT_RESEND_REQ {
        return None;
    }
    Some(ResendRequest {
        first: u16::from_be_bytes([message[4], message[5]]),
        count: u16::from_be_bytes([message[6], message[7]]),
    })
}

/// Wraps a sound datagram, exactly as first sent, as a retransmission (0xD6).
pub fn resend_packet(packet: &[u8]) -> Vec<u8> {
    let seq = packet.get(2..4).unwrap_or(&[0, 0]);
    let mut out = Vec::with_capacity(packet.len() + 4);
    out.extend_from_slice(&[0x80, 0x80 | PT_RESEND_RSP, seq[0], seq[1]]);
    out.extend_from_slice(packet);
    out
}

/// Ring of the last datagrams sent, by sequence number.
pub struct Backlog {
    slots: Vec<Option<(u16, Vec<u8>)>>,
    mask: usize,
}

impl Backlog {
    /// `size` is rounded up to a power of two.
    pub fn new(size: usize) -> Self {
        let size = size.max(1).next_power_of_two();
        Self {
            slots: vec![None; size],
            mask: size - 1,
        }
    }

    /// How many packets it keeps.
    pub fn size(&self) -> usize {
        self.slots.len()
    }

    /// Keeps a packet, in place of the one that had its slot.
    pub fn put(&mut self, seq: u16, packet: Vec<u8>) {
        self.slots[usize::from(seq) & self.mask] = Some((seq, packet));
    }

    /// The packet with this number, if it is still kept.
    pub fn get(&self, seq: u16) -> Option<&[u8]> {
        match &self.slots[usize::from(seq) & self.mask] {
            Some((kept, packet)) if *kept == seq => Some(packet),
            _ => None,
        }
    }

    /// Forgets everything.
    pub fn clear(&mut self) {
        self.slots.iter_mut().for_each(|slot| *slot = None);
    }
}

/// Level from 0 to 1 as RAOP attenuation in dB: -30 to 0, and -144 for silence.
pub fn volume_db(level: f64) -> f64 {
    if !level.is_finite() || level <= 0.0 {
        return -144.0;
    }
    -30.0 + 30.0 * level.min(1.0)
}

/// The body of `SET_PARAMETER` for a volume.
pub fn volume_body(level: f64) -> String {
    let db = volume_db(level);
    // At six places the binary midpoints are odd multiples of 1/128. toFixed rounds them away from zero.
    let db = if (db * 128.0).abs() % 2.0 == 1.0 {
        db.next_down()
    } else {
        db
    };
    format!("volume: {db:.6}\r\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_lc_rs::digest::{SHA256, digest};

    #[test]
    fn volume_body_rounds_exact_midpoints_like_the_reference() {
        assert_eq!(volume_body(1.0 - 1.0 / 3840.0), "volume: -0.007813\r\n");
    }

    fn sha(bytes: &[u8]) -> String {
        digest(&SHA256, bytes)
            .as_ref()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    fn le_bytes(pcm: &[i16]) -> Vec<u8> {
        pcm.iter().flat_map(|s| s.to_le_bytes()).collect()
    }

    /// Reads a frame back, as the mock receiver does.
    fn decode(frame: &[u8]) -> Vec<i16> {
        let mut pos = 0usize;
        let mut get = |n: u32| {
            let mut v = 0u32;
            for _ in 0..n {
                v = (v << 1) | u32::from((frame[pos >> 3] >> (7 - (pos & 7))) & 1);
                pos += 1;
            }
            v
        };
        assert_eq!(get(3), 1);
        get(4);
        assert_eq!(get(12), 0);
        let has_size = get(1);
        assert_eq!(get(2), 0);
        assert_eq!(get(1), 1);
        let frames = if has_size == 1 { get(32) } else { 352 };
        let pcm = (0..frames * 2).map(|_| get(16) as u16 as i16).collect();
        assert_eq!(get(3), 7);
        pcm
    }

    #[test]
    fn alac_verbatim_frames_match_the_reference_vectors_and_decode_back() {
        let mut ramp = vec![0i16; 704];
        for i in 0..352 {
            ramp[i * 2] = (i as i16) * 64 - 11264;
            ramp[i * 2 + 1] = -((i as i16) * 64 - 11264) - 1;
        }
        assert_eq!(
            sha(&le_bytes(&ramp)),
            "e198f754846435528ba6478cce4413a7e9e63a273a8aadd96258657f910d2f90"
        );
        let f0 = alac_verbatim_frame(&ramp, 352, false).expect("enough");
        assert_eq!(f0.len(), 1412);
        let head: String = f0[..12].iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(head, "200003a80057ffa880577fa9");
        assert_eq!(
            sha(&f0),
            "7201b5e0648dcc2d934d7bafbcef34c0f79967b740f47c7c2e90558796180aa9"
        );
        let f1 = alac_verbatim_frame(&ramp, 352, true).expect("enough");
        assert_eq!(f1.len(), 1416);
        assert_eq!(
            sha(&f1),
            "a64fe1c463ecf7d8fcfff9a0152ab87ba94229b8577a237dcfe7d3a8d103265f"
        );
        let zero = [0i16; 704];
        assert_eq!(
            sha(&alac_verbatim_frame(&zero, 352, false).expect("enough")),
            "aa325f59b937af2b039bb6d807bcf4cbc5faca82f9b3b67954078bf98f7baed8"
        );
        assert_eq!(
            sha(&alac_verbatim_frame(&zero, 352, true).expect("enough")),
            "5fdafd44490bae2f665582add14e18f65512921363f640699cd08d2589e7d3cf"
        );
        let mut bytes = [0u8; 1408];
        aws_lc_rs::rand::fill(&mut bytes).expect("random");
        let random: Vec<i16> = bytes
            .chunks(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]))
            .collect();
        assert_eq!(
            decode(&alac_verbatim_frame(&random, 352, false).expect("enough")),
            random
        );
        assert_eq!(
            decode(&alac_verbatim_frame(&random, 352, true).expect("enough")),
            random
        );
        assert_eq!(alac_verbatim_frame(&[0; 50], 352, false), Err(NotEnoughPcm));
    }

    #[test]
    fn volume_and_packets() {
        assert_eq!(volume_body(0.0), "volume: -144.000000\r\n");
        assert_eq!(volume_body(0.01), "volume: -29.700000\r\n");
        assert_eq!(volume_body(0.5), "volume: -15.000000\r\n");
        assert_eq!(volume_body(1.0), "volume: 0.000000\r\n");
        assert_eq!(volume_body(7.0), "volume: 0.000000\r\n");
        assert_eq!(volume_body(f64::NAN), "volume: -144.000000\r\n");

        let mut request = [0u8; 32];
        request[0] = 0x80;
        request[1] = 0xd2;
        request[24..].fill(0xab);
        // 2026-01-01 00:00:00 UTC.
        let new_year = Duration::from_secs(1_767_225_600);
        let reply = timing_reply(&request, new_year).expect("a request");
        assert_eq!(reply[..4], [0x80, 0xd3, 0x00, 0x07]);
        assert_eq!(reply[8..16], [0xab; 8]);
        assert_eq!(
            u32::from_be_bytes([reply[16], reply[17], reply[18], reply[19]]),
            (1_767_225_600 + NTP_UNIX_OFFSET) as u32
        );
        assert_eq!(timing_reply(&request[..31], Duration::ZERO), None);

        let sync = sync_packet(true, 100, 11025, Duration::ZERO);
        assert_eq!(sync[..4], [0x90, 0xd4, 0x00, 0x07]);
        let word =
            |at: usize| u32::from_be_bytes([sync[at], sync[at + 1], sync[at + 2], sync[at + 3]]);
        assert_eq!(word(16).wrapping_sub(word(4)), 11025);

        assert_eq!(
            parse_resend_request(&[0x80, 0xd5, 0, 1, 0, 7, 0, 3]),
            Some(ResendRequest { first: 7, count: 3 })
        );
        assert_eq!(parse_resend_request(&[0x80, 0xd5, 0, 1]), None);
        let packet = [0x80, 0x60, 0xab, 0xcd, 0, 0, 0, 1, 0, 0, 0, 2, 0xff, 0xff];
        let mut expected = vec![0x80, 0xd6, 0xab, 0xcd];
        expected.extend_from_slice(&packet);
        assert_eq!(resend_packet(&packet), expected);

        let mut backlog = Backlog::new(8);
        backlog.put(3, packet.to_vec());
        assert_eq!(backlog.get(3), Some(&packet[..]));
        backlog.put(11, packet.to_vec());
        assert_eq!(backlog.get(3), None);
        assert_eq!(Backlog::new(1000).size(), 1024);
    }

    #[test]
    fn the_timeline_is_exact() {
        assert_eq!(packet_offset(0), Duration::ZERO);
        assert_eq!(packet_offset(44_100), Duration::from_secs(352));
        assert_eq!(packets_in(Duration::from_secs(352)), 44_100);
        assert_eq!(packets_in(packet_offset(1000)), 1000);
        assert_eq!(
            packets_in(packet_offset(1000) - Duration::from_nanos(1)),
            999
        );
        let (seconds, fraction) = ntp_time(Duration::from_millis(1500));
        assert_eq!(u64::from(seconds), 1 + NTP_UNIX_OFFSET);
        assert_eq!(fraction, 1 << 31);
    }
}
