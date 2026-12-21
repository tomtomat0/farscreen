//! The UDP half of a session: a thread that sends one packet of 352 pairs every 7.98 ms from a
//! jitter buffer (silence when it runs dry), a sync packet every second and retransmissions from
//! a backlog. The decisions are pure ([`Timeline`], [`step`], [`Packetizer`]); the thread around
//! them only sends and sleeps.

use crate::jitter::JitterBuffer;
use crate::packets::{
    Backlog, FRAMES_PER_PACKET, ResendRequest, SAMPLES_PER_PACKET, SessionClock,
    alac_verbatim_frame, audio_header, l16_payload, packet_offset, packets_in,
    parse_resend_request, resend_packet, sync_packet,
};
use crate::plan::Codec;
use crossbeam_channel::{Receiver, Sender, TryRecvError, TrySendError};
use farscreen_core::{PcmBlock, PcmWriter};
use farscreen_crypto::raop::AudioCipher;
use std::collections::VecDeque;
use std::io;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// At most this many packets in one go when catching up (128 ms of sound).
pub const MAX_BURST: u64 = 16;
/// Further behind than this (0.5 s: standby, a stalled thread) starts the timeline again.
pub const RESYNC_LAG_PACKETS: u64 = 63;
/// Packets the backlog keeps for retransmission (8 s).
const BACKLOG: usize = 1024;
/// Blocks of sound that may wait between the writer and the thread (2 s).
const INPUT_BLOCKS: usize = 256;
/// How often a suspended pacer looks for news.
const IDLE_WAKE: Duration = Duration::from_millis(5);
/// Datagrams read from the control port in one wake. Anybody can send them (a source address is
/// easy to fake on a LAN), so more wait in the socket, which drops what does not fit.
const RESEND_READS_PER_WAKE: usize = 16;
/// Packets sent again in one wake; the rest of a request goes out at the next wakes.
pub const RESENDS_PER_WAKE: usize = 32;
/// Requests for retransmission that may wait; more are ignored.
const RESEND_QUEUE: usize = 16;

/// When packets are due: packet `start_index` at `start`, then one every 352 pairs.
#[derive(Debug, Clone, Copy)]
pub struct Timeline {
    start: Instant,
    start_index: u64,
}

impl Timeline {
    /// Packet `index` is due at `now`.
    pub fn new(now: Instant, index: u64) -> Self {
        Self {
            start: now,
            start_index: index,
        }
    }

    /// The index after the last packet due at `now`.
    pub fn due(&self, now: Instant) -> u64 {
        self.start_index + packets_in(now.saturating_duration_since(self.start)) + 1
    }

    /// When packet `index` is due.
    pub fn at(&self, index: u64) -> Instant {
        self.start + packet_offset(index.saturating_sub(self.start_index))
    }
}

/// What the pacer does on waking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Send this many packets now.
    Send(u64),
    /// Too far behind: flush and start the timeline again.
    Resync,
}

/// The decision for `due` packets when `next` is the next one to send.
pub fn step(due: u64, next: u64) -> Step {
    let behind = due.saturating_sub(next);
    if behind > RESYNC_LAG_PACKETS {
        Step::Resync
    } else {
        Step::Send(behind.min(MAX_BURST))
    }
}

/// Where sending goes on, for `RTP-Info`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Position {
    /// Packets since the stream started.
    pub index: u64,
    /// RTP sequence number of the next packet.
    pub seq: u16,
    /// RTP timestamp of the next packet.
    pub ts: u32,
}

/// The datagrams of one packet.
pub struct Outgoing {
    /// For the control port, before the sound.
    pub sync: Option<[u8; 20]>,
    /// For the audio port.
    pub audio: Vec<u8>,
}

/// Turns packets of samples into datagrams and keeps them for retransmission.
pub struct Packetizer {
    codec: Codec,
    cipher: Option<AudioCipher>,
    ssrc: u32,
    rtp_start: u32,
    seq: u16,
    index: u64,
    first: bool,
    last_sync: Option<u64>,
    sync_every: u64,
    sync_latency: u32,
    backlog: Backlog,
    silence: Vec<u8>,
}

/// Fixed values of one stream.
pub struct StreamSetup {
    /// How the sound is framed.
    pub codec: Codec,
    /// AES for `et=1` receivers, none for clear ones.
    pub cipher: Option<AudioCipher>,
    /// RTP source id.
    pub ssrc: u32,
    /// Sequence number of the first packet.
    pub seq_start: u16,
    /// RTP timestamp of the first packet.
    pub rtp_start: u32,
    /// Packets between sync packets.
    pub sync_every: u64,
    /// Latency written in sync packets, in frames.
    pub sync_latency: u32,
}

impl Packetizer {
    /// Starts at index 0 with the marker bit and a first sync packet.
    pub fn new(setup: StreamSetup) -> Self {
        let zero = [0i16; SAMPLES_PER_PACKET];
        let silence = match setup.codec {
            Codec::Alac => alac_verbatim_frame(&zero, FRAMES_PER_PACKET, false).unwrap_or_default(),
            Codec::L16 => l16_payload(&zero),
        };
        Self {
            codec: setup.codec,
            cipher: setup.cipher,
            ssrc: setup.ssrc,
            rtp_start: setup.rtp_start,
            seq: setup.seq_start,
            index: 0,
            first: true,
            last_sync: None,
            sync_every: setup.sync_every.max(1),
            sync_latency: setup.sync_latency,
            backlog: Backlog::new(BACKLOG),
            silence,
        }
    }

    /// Index of the next packet.
    pub fn index(&self) -> u64 {
        self.index
    }

    fn ts_of(&self, index: u64) -> u32 {
        self.rtp_start
            .wrapping_add(index.wrapping_mul(u64::from(FRAMES_PER_PACKET)) as u32)
    }

    /// The next packet to be sent.
    pub fn position(&self) -> Position {
        Position {
            index: self.index,
            seq: self.seq,
            ts: self.ts_of(self.index),
        }
    }

    /// Before a FLUSH: skips to packet `due` without sending what lies between, so the timeline
    /// stays linear, and forgets the backlog (the receiver drops everything older).
    pub fn suspend(&mut self, due: Option<u64>) -> Position {
        if let Some(due) = due {
            self.index = self.index.max(due);
        }
        self.backlog.clear();
        self.position()
    }

    /// After a FLUSH: the next packet has the marker bit and a first sync packet goes before it.
    pub fn restart(&mut self) {
        self.first = true;
        self.last_sync = None;
    }

    /// Datagrams of the next packet. `pcm` is one packet of samples, `None` for silence;
    /// `reference` is the time since 1970 at which it is due.
    pub fn next(&mut self, pcm: Option<&[i16]>, reference: Duration) -> Outgoing {
        let index = self.index;
        let ts = self.ts_of(index);
        let first = self.first;
        let sync = (first
            || self
                .last_sync
                .is_none_or(|last| index - last >= self.sync_every))
        .then(|| {
            self.last_sync = Some(index);
            sync_packet(first, ts, self.sync_latency, reference)
        });
        let mut audio = audio_header(first, self.seq, ts, self.ssrc).to_vec();
        let start = audio.len();
        match (pcm, self.codec) {
            (Some(pcm), Codec::Alac) => match alac_verbatim_frame(pcm, FRAMES_PER_PACKET, false) {
                Ok(frame) => audio.extend_from_slice(&frame),
                Err(_) => audio.extend_from_slice(&self.silence),
            },
            (Some(pcm), Codec::L16) => audio.extend_from_slice(&l16_payload(pcm)),
            (None, _) => audio.extend_from_slice(&self.silence),
        }
        if let Some(cipher) = &self.cipher
            && cipher.encrypt(&mut audio[start..]).is_err()
        {
            // Unreadable sound is worse than a gap; aws-lc does not fail on whole blocks.
            audio.truncate(start);
            audio.extend_from_slice(&self.silence);
            let _ = cipher.encrypt(&mut audio[start..]);
        }
        self.backlog.put(self.seq, audio.clone());
        self.first = false;
        self.seq = self.seq.wrapping_add(1);
        self.index += 1;
        Outgoing { sync, audio }
    }

    /// The retransmission of packet `seq`, if the backlog still has it.
    pub fn kept(&self, seq: u16) -> Option<Vec<u8>> {
        self.backlog.get(seq).map(resend_packet)
    }

    /// Retransmissions for a request on the control port, oldest first.
    pub fn resend(&self, message: &[u8]) -> Vec<Vec<u8>> {
        let Some(request) = parse_resend_request(message) else {
            return Vec::new();
        };
        let count = usize::from(request.count).min(self.backlog.size());
        (0..count)
            .filter_map(|i| {
                let seq = request.first.wrapping_add(i as u16);
                self.backlog.get(seq).map(resend_packet)
            })
            .collect()
    }
}

/// Requests for retransmission that wait, served a few packets per wake so that no flood of them
/// holds up the sound.
#[derive(Debug, Default)]
pub struct ResendQueue {
    waiting: VecDeque<ResendRequest>,
}

impl ResendQueue {
    /// Queues a request, at most as many packets as the backlog keeps. False when too many wait.
    pub fn push(&mut self, request: ResendRequest) -> bool {
        if self.waiting.len() >= RESEND_QUEUE {
            return false;
        }
        let count = request.count.min(BACKLOG as u16);
        if count > 0 {
            self.waiting.push_back(ResendRequest { count, ..request });
        }
        true
    }

    /// Up to `budget` sequence numbers, oldest request first.
    pub fn take(&mut self, budget: usize) -> Vec<u16> {
        let mut out = Vec::new();
        while out.len() < budget {
            let Some(front) = self.waiting.front_mut() else {
                break;
            };
            let n = usize::from(front.count).min(budget - out.len());
            out.extend((0..n).map(|i| front.first.wrapping_add(i as u16)));
            front.first = front.first.wrapping_add(n as u16);
            front.count -= n as u16;
            if front.count == 0 {
                self.waiting.pop_front();
            }
        }
        out
    }

    /// Forgets every request.
    pub fn clear(&mut self) {
        self.waiting.clear();
    }
}

/// Counters of one stream, for the log and tests.
#[derive(Debug, Default)]
pub struct Counters {
    sent: AtomicU64,
    resent: AtomicU64,
    underruns: AtomicU64,
    /// Dropped by the jitter buffer.
    dropped: AtomicU64,
    /// Blocks the writer could not pass on.
    refused: AtomicU64,
}

/// A copy of the counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StreamStats {
    /// Sound packets sent on time.
    pub sent: u64,
    /// Packets sent again on request.
    pub resent: u64,
    /// Times the input ran dry and silence went out.
    pub underruns: u64,
    /// Packets dropped because too many waited, and blocks the writer could not pass on.
    pub dropped: u64,
}

impl Counters {
    /// The values now.
    pub fn read(&self) -> StreamStats {
        StreamStats {
            sent: self.sent.load(Ordering::Relaxed),
            resent: self.resent.load(Ordering::Relaxed),
            underruns: self.underruns.load(Ordering::Relaxed),
            dropped: self.dropped.load(Ordering::Relaxed) + self.refused.load(Ordering::Relaxed),
        }
    }
}

/// A block and the most recent flush at the time it was written.
struct Input {
    samples: Arc<[i16]>,
    generation: u64,
}

/// From the session to the pacer.
pub(crate) enum Command {
    Resume,
    /// Test seam: the thread sleeps as if the computer had stalled.
    Stall(Duration),
}

/// The pacer asks the session to send FLUSH with this position, then to resume it.
pub(crate) type FlushAt = Position;

/// The writer that the pipeline gets. Never blocks: a full queue drops the block.
pub(crate) struct RaopWriter {
    input: Sender<Input>,
    generation: Arc<AtomicU64>,
    counters: Arc<Counters>,
}

impl PcmWriter for RaopWriter {
    fn write(&mut self, block: PcmBlock) {
        if block.samples.is_empty() || !block.samples.len().is_multiple_of(2) {
            tracing::debug!("dropped a PCM block of {} samples", block.samples.len());
            return;
        }
        let input = Input {
            samples: block.samples,
            generation: self.generation.load(Ordering::Relaxed),
        };
        if let Err(TrySendError::Full(_)) = self.input.try_send(input) {
            self.counters.refused.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn flush(&mut self) {
        // A flush still takes effect if the PCM queue is full or no more blocks arrive.
        self.generation.fetch_add(1, Ordering::Release);
    }
}

/// What the session keeps of the pacer. Dropping it stops the thread without waiting.
pub(crate) struct PacerHandle {
    commands: Sender<Command>,
    stop: Arc<AtomicBool>,
    done: Option<tokio::sync::oneshot::Receiver<()>>,
    pub(crate) counters: Arc<Counters>,
}

impl PacerHandle {
    pub(crate) fn resume(&self) {
        let _ = self.commands.try_send(Command::Resume);
    }

    /// Another sender of commands, for the test seam of the session.
    pub(crate) fn commands(&self) -> Sender<Command> {
        self.commands.clone()
    }

    /// Stops the thread; returns once it sends nothing more, or after `limit`.
    pub(crate) async fn stop(&mut self, limit: Duration) {
        self.stop.store(true, Ordering::Release);
        if let Some(done) = self.done.take() {
            let _ = tokio::time::timeout(limit, done).await;
        }
    }
}

impl Drop for PacerHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

/// Everything the thread needs, made before RECORD.
pub(crate) struct PacerSetup {
    pub audio: UdpSocket,
    pub control: UdpSocket,
    pub receiver: SocketAddr,
    pub audio_port: u16,
    pub control_port: u16,
    pub stream: StreamSetup,
    pub clock: SessionClock,
    pub jitter_target: usize,
    pub jitter_high: usize,
    pub to_session: tokio::sync::mpsc::Sender<FlushAt>,
}

/// The writer for the pipeline and the input end for [`start`].
pub(crate) fn writer() -> (RaopWriter, PacerInput) {
    let (input, receiver) = crossbeam_channel::bounded(INPUT_BLOCKS);
    let generation = Arc::new(AtomicU64::new(0));
    let counters = Arc::new(Counters::default());
    let writer = RaopWriter {
        input,
        generation: generation.clone(),
        counters: counters.clone(),
    };
    (
        writer,
        PacerInput {
            receiver,
            generation,
            counters,
        },
    )
}

/// The pacer's end of the writer.
pub(crate) struct PacerInput {
    receiver: Receiver<Input>,
    generation: Arc<AtomicU64>,
    counters: Arc<Counters>,
}

/// Starts sending now: packet 0 is due at once.
pub(crate) fn start(setup: PacerSetup, input: PacerInput) -> io::Result<PacerHandle> {
    setup.audio.set_nonblocking(true)?;
    setup.control.set_nonblocking(true)?;
    let (commands, command_receiver) = crossbeam_channel::bounded(16);
    let stop = Arc::new(AtomicBool::new(false));
    let (done_sender, done) = tokio::sync::oneshot::channel();
    let counters = input.counters.clone();
    let mut pacer = Pacer::new(setup, input, command_receiver, stop.clone());
    std::thread::Builder::new()
        .name("farscreen-raop-pacer".into())
        .spawn(move || {
            pacer.run();
            drop(done_sender);
        })?;
    Ok(PacerHandle {
        commands,
        stop,
        done: Some(done),
        counters,
    })
}

struct Pacer {
    audio: UdpSocket,
    control: UdpSocket,
    audio_to: SocketAddr,
    control_to: SocketAddr,
    receiver: IpAddr,
    packets: Packetizer,
    resends: ResendQueue,
    jitter: JitterBuffer,
    /// `None` while a FLUSH is under way.
    timeline: Option<Timeline>,
    flushing: bool,
    clock: SessionClock,
    input: Receiver<Input>,
    writer_generation: Arc<AtomicU64>,
    generation: u64,
    commands: Receiver<Command>,
    stop: Arc<AtomicBool>,
    to_session: tokio::sync::mpsc::Sender<FlushAt>,
    counters: Arc<Counters>,
}

impl Pacer {
    fn new(
        setup: PacerSetup,
        input: PacerInput,
        commands: Receiver<Command>,
        stop: Arc<AtomicBool>,
    ) -> Self {
        Self {
            audio_to: crate::rtsp::media_address(setup.receiver, setup.audio_port),
            control_to: crate::rtsp::media_address(setup.receiver, setup.control_port),
            audio: setup.audio,
            control: setup.control,
            receiver: setup.receiver.ip(),
            packets: Packetizer::new(setup.stream),
            resends: ResendQueue::default(),
            jitter: JitterBuffer::new(setup.jitter_target, setup.jitter_high),
            timeline: None,
            flushing: false,
            clock: setup.clock,
            input: input.receiver,
            writer_generation: input.generation,
            generation: 0,
            commands,
            stop,
            to_session: setup.to_session,
            counters: input.counters,
        }
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    fn run(&mut self) {
        if let Err(error) = farscreen_net::timer::raise_thread_priority() {
            tracing::debug!("pacer keeps normal priority: {error}");
        }
        let timer = match farscreen_net::PreciseTimer::new() {
            Ok(timer) => Some(timer),
            Err(error) => {
                tracing::warn!("no precise timer, sound may stutter: {error}");
                None
            }
        };
        self.timeline = Some(Timeline::new(Instant::now(), 0));
        while !self.stopped() {
            if !self.commands() {
                return;
            }
            self.take_input();
            self.answer_resends();
            let wake = self.send_due();
            if self.stopped() {
                return;
            }
            match &timer {
                Some(timer) => timer.sleep_until(wake),
                None => std::thread::sleep(wake.saturating_duration_since(Instant::now())),
            }
        }
    }

    /// False when the session is gone.
    fn commands(&mut self) -> bool {
        loop {
            match self.commands.try_recv() {
                Ok(Command::Resume) => {
                    if self.flushing {
                        self.flushing = false;
                        self.packets.restart();
                        self.timeline = Some(Timeline::new(Instant::now(), self.packets.index()));
                    }
                }
                Ok(Command::Stall(time)) => std::thread::sleep(time),
                Err(TryRecvError::Empty) => return true,
                Err(TryRecvError::Disconnected) => return false,
            }
        }
    }

    fn take_input(&mut self) {
        self.advance_input(self.writer_generation.load(Ordering::Acquire));
        for _ in 0..INPUT_BLOCKS {
            let Ok(input) = self.input.try_recv() else {
                break;
            };
            self.advance_input(input.generation);
            if input.generation == self.generation {
                self.jitter.push(&input.samples);
            }
        }
        self.advance_input(self.writer_generation.load(Ordering::Acquire));
        self.counters
            .underruns
            .store(self.jitter.underruns, Ordering::Relaxed);
    }

    fn advance_input(&mut self, generation: u64) {
        if generation > self.generation {
            self.generation = generation;
            self.jitter.clear();
            self.request_flush();
        }
    }

    /// Stops sending and asks the session for a FLUSH, unless one is under way.
    fn request_flush(&mut self) {
        if self.flushing {
            return;
        }
        let due = self.timeline.map(|t| t.due(Instant::now()));
        let at = self.packets.suspend(due);
        self.resends.clear();
        self.timeline = None;
        self.flushing = true;
        if self.to_session.try_send(at).is_err() {
            tracing::debug!("nobody takes the flush any more");
        }
    }

    fn answer_resends(&mut self) {
        let mut buffer = [0u8; 64];
        for _ in 0..RESEND_READS_PER_WAKE {
            match self.control.recv_from(&mut buffer) {
                Ok((size, from)) => {
                    if from.ip().to_canonical() != self.receiver {
                        continue;
                    }
                    if let Some(request) = parse_resend_request(&buffer[..size])
                        && !self.resends.push(request)
                    {
                        tracing::trace!("too many requests for retransmission wait");
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                // Windows reports an ICMP answer to an earlier send here; the socket still works.
                Err(error) if error.kind() == io::ErrorKind::ConnectionReset => {}
                Err(error) => {
                    tracing::debug!("control socket: {error}");
                    break;
                }
            }
        }
        for seq in self.resends.take(RESENDS_PER_WAKE) {
            if let Some(packet) = self.packets.kept(seq) {
                self.counters.resent.fetch_add(1, Ordering::Relaxed);
                let _ = self.control.send_to(&packet, self.control_to);
            }
        }
    }

    /// Sends what is due; returns when to wake next.
    fn send_due(&mut self) -> Instant {
        let now = Instant::now();
        let Some(timeline) = self.timeline else {
            return now + IDLE_WAKE;
        };
        match step(timeline.due(now), self.packets.index()) {
            Step::Resync => {
                let behind = timeline.due(now) - self.packets.index();
                tracing::warn!(
                    "fell {} ms behind, restarting the audio timeline",
                    packet_offset(behind).as_millis()
                );
                self.request_flush();
                now + IDLE_WAKE
            }
            Step::Send(count) => {
                for _ in 0..count {
                    if self.stopped() {
                        break;
                    }
                    self.send_one(&timeline);
                }
                timeline.at(self.packets.index())
            }
        }
    }

    fn send_one(&mut self, timeline: &Timeline) {
        let reference = self.clock.wall_at(timeline.at(self.packets.index()));
        let pcm = self.jitter.read();
        let out = self.packets.next(pcm.as_deref(), reference);
        if let Some(sync) = out.sync {
            let _ = self.control.send_to(&sync, self.control_to);
        }
        if let Err(error) = self.audio.send_to(&out.audio, self.audio_to) {
            tracing::trace!("audio send: {error}");
        }
        self.counters.sent.fetch_add(1, Ordering::Relaxed);
        self.counters
            .dropped
            .store(self.jitter.dropped, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packets::PT_AUDIO;

    #[cfg(windows)]
    #[test]
    fn audio_socket_does_not_block_the_pacer() {
        let local = || UdpSocket::bind("127.0.0.1:0").unwrap();
        let (audio, control, peer) = (local(), local(), local());
        let probe = audio.try_clone().unwrap();
        probe
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let port = peer.local_addr().unwrap().port();
        let (to_session, _flushes) = tokio::sync::mpsc::channel(1);
        let (_writer, input) = writer();
        let _handle = start(
            PacerSetup {
                audio,
                control,
                receiver: SocketAddr::from(([127, 0, 0, 1], 0)),
                audio_port: port,
                control_port: port,
                stream: StreamSetup {
                    codec: Codec::L16,
                    cipher: None,
                    ssrc: 0,
                    seq_start: 0,
                    rtp_start: 0,
                    sync_every: 125,
                    sync_latency: 11_025,
                },
                clock: SessionClock::new(),
                jitter_target: 1,
                jitter_high: 4,
                to_session,
            },
            input,
        )
        .unwrap();
        assert_eq!(
            probe.recv_from(&mut [0; 1]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn a_flush_with_a_full_input_queue_preserves_pcm_written_after_it() {
        let (mut writer, input) = writer();
        let pcm = |value| PcmBlock {
            samples: Arc::from([value; SAMPLES_PER_PACKET]),
            first_frame: 0,
            silent: false,
            captured: farscreen_core::MediaTime(0),
        };
        for _ in 0..INPUT_BLOCKS {
            writer.write(pcm(1));
        }
        writer.flush();
        // The sender frees one slot while the capture thread produces the first new block.
        assert!(input.receiver.try_recv().is_ok());
        writer.write(pcm(2));

        let local = || UdpSocket::bind("127.0.0.1:0").unwrap();
        let (to_session, mut flushes) = tokio::sync::mpsc::channel(1);
        let (_, commands) = crossbeam_channel::bounded(1);
        let mut pacer = Pacer::new(
            PacerSetup {
                audio: local(),
                control: local(),
                receiver: SocketAddr::from(([127, 0, 0, 1], 0)),
                audio_port: 4810,
                control_port: 4811,
                stream: StreamSetup {
                    codec: Codec::L16,
                    cipher: None,
                    ssrc: 0,
                    seq_start: 0,
                    rtp_start: 0,
                    sync_every: 125,
                    sync_latency: 11_025,
                },
                clock: SessionClock::new(),
                jitter_target: 1,
                jitter_high: 4,
                to_session,
            },
            input,
            commands,
            Arc::default(),
        );
        pacer.take_input();
        assert!(flushes.try_recv().is_ok());
        assert_eq!(
            pacer.jitter.read().as_deref(),
            Some(&[2; SAMPLES_PER_PACKET][..])
        );
        assert!(pacer.jitter.read().is_none());
    }

    #[test]
    fn a_stall_of_300_ms_is_sent_in_bursts_and_one_of_700_ms_starts_again() {
        let start = Instant::now();
        let timeline = Timeline::new(start, 0);
        assert_eq!(timeline.due(start), 1, "packet 0 is due at once");
        let mut next = timeline.due(start);
        let late = start + Duration::from_millis(300);
        let mut bursts = Vec::new();
        loop {
            match step(timeline.due(late), next) {
                Step::Send(0) => break,
                Step::Send(count) => {
                    bursts.push(count);
                    next += count;
                }
                Step::Resync => panic!("300 ms must not start again"),
            }
        }
        assert_eq!(bursts, [16, 16, 5]);
        assert_eq!(next, 38);
        assert_eq!(
            step(timeline.due(late + Duration::from_millis(700)), next),
            Step::Resync
        );
        assert_eq!(step(63, 0), Step::Send(16));
        assert_eq!(step(64, 1), Step::Send(16));
        assert_eq!(step(64, 0), Step::Resync);
    }

    #[test]
    fn the_timeline_goes_on_after_a_resume() {
        let start = Instant::now();
        let later = Timeline::new(start, 1000);
        assert_eq!(later.due(start), 1001);
        assert_eq!(later.at(1000), start);
        assert_eq!(later.at(1441), start + packet_offset(441));
    }

    fn setup(codec: Codec) -> Packetizer {
        Packetizer::new(StreamSetup {
            codec,
            cipher: None,
            ssrc: 7,
            seq_start: 65_534,
            rtp_start: u32::MAX - 100,
            sync_every: 4,
            sync_latency: 11_025,
        })
    }

    #[test]
    fn packets_carry_marker_sync_and_wrap_around() {
        let mut p = setup(Codec::Alac);
        let first = p.next(None, Duration::ZERO);
        assert_eq!(first.audio[1], 0x80 | PT_AUDIO);
        assert_eq!(first.audio[2..4], [0xff, 0xfe]);
        assert_eq!(first.audio.len(), 12 + 1412);
        assert_eq!(first.sync.expect("first sync")[0], 0x90);
        let syncs: Vec<bool> = (1..9)
            .map(|_| p.next(None, Duration::ZERO).sync.is_some())
            .collect();
        assert_eq!(
            syncs,
            [false, false, false, true, false, false, false, true]
        );
        let at = p.position();
        assert_eq!(at.index, 9);
        assert_eq!(at.seq, 7);
        assert_eq!(at.ts, (u32::MAX - 100).wrapping_add(9 * 352));

        let resent = p.resend(&[0x80, 0xd5, 0, 1, 0xff, 0xff, 0, 3]);
        assert_eq!(resent.len(), 3);
        assert_eq!(resent[0][..4], [0x80, 0xd6, 0xff, 0xff]);
        assert_eq!(resent[2][6..8], [0, 1], "wraps to seq 1");

        let at = p.suspend(Some(20));
        assert_eq!(
            (at.index, at.seq),
            (20, 7),
            "the timeline skips, seq does not"
        );
        assert!(p.resend(&[0x80, 0xd5, 0, 1, 0, 1, 0, 1]).is_empty());
        p.restart();
        let again = p.next(Some(&[1; SAMPLES_PER_PACKET]), Duration::ZERO);
        assert_eq!(again.audio[1], 0x80 | PT_AUDIO);
        assert_eq!(again.sync.expect("first sync again")[0], 0x90);
        let ts = u32::from_be_bytes([
            again.audio[4],
            again.audio[5],
            again.audio[6],
            again.audio[7],
        ]);
        assert_eq!(ts, at.ts);
    }

    #[test]
    fn resend_requests_are_served_a_few_packets_per_wake() {
        let mut q = ResendQueue::default();
        let request = |first, count| ResendRequest { first, count };
        assert!(q.push(request(65_534, 3)));
        assert!(
            q.push(request(10, 0)),
            "an empty request is accepted and ignored"
        );
        assert!(q.push(request(100, u16::MAX)));
        assert_eq!(q.take(4), [65_534, 65_535, 0, 100]);
        let mut rest = 0;
        loop {
            let batch = q.take(RESENDS_PER_WAKE);
            if batch.is_empty() {
                break;
            }
            assert!(batch.len() <= RESENDS_PER_WAKE);
            rest += batch.len();
        }
        assert_eq!(rest, BACKLOG - 1, "no more than the backlog keeps");
        for i in 0..RESEND_QUEUE {
            assert!(q.push(request(i as u16, 1)));
        }
        assert!(!q.push(request(0, 1)), "a full queue refuses");
        q.clear();
        assert!(q.take(8).is_empty());
    }

    /// Requests for retransmission come from the network (a source address is easy to fake on a
    /// LAN) and each may ask for 1024 packets: a flood of them must not stop the sound.
    #[test]
    fn a_flood_of_resend_requests_does_not_stall_the_sound() {
        let local = |_| UdpSocket::bind("127.0.0.1:0").expect("bind");
        let (audio, control, rx_audio, rx_control) = (local(0), local(1), local(2), local(3));
        let port = |s: &UdpSocket| s.local_addr().expect("address").port();
        let pacer_control = port(&control);
        let (to_session, mut flushes) = tokio::sync::mpsc::channel(4);
        let (_writer, input) = writer();
        let handle = start(
            PacerSetup {
                audio,
                control,
                receiver: SocketAddr::from(([127, 0, 0, 1], 0)),
                audio_port: port(&rx_audio),
                control_port: port(&rx_control),
                stream: StreamSetup {
                    codec: Codec::Alac,
                    cipher: None,
                    ssrc: 1,
                    seq_start: 0,
                    rtp_start: 0,
                    sync_every: 125,
                    sync_latency: 11_025,
                },
                clock: SessionClock::new(),
                jitter_target: 5,
                jitter_high: 32,
                to_session,
            },
            input,
        )
        .expect("pacer");
        rx_audio
            .set_read_timeout(Some(Duration::from_millis(200)))
            .expect("timeout");
        let count_for = |time: Duration| {
            let mut buffer = [0u8; 2048];
            let end = Instant::now() + time;
            let mut count = 0;
            while Instant::now() < end {
                if rx_audio.recv_from(&mut buffer).is_ok() {
                    count += 1;
                }
            }
            count
        };
        // Fill the backlog a little, then flood for a second.
        let _ = count_for(Duration::from_millis(600));
        let stop = Arc::new(AtomicBool::new(false));
        let flood = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                let request = [0x80, 0xd5, 0, 1, 0, 0, 0x04, 0x00];
                while !stop.load(Ordering::Relaxed) {
                    let _ = rx_control.send_to(&request, ("127.0.0.1", pacer_control));
                }
            })
        };
        let during = count_for(Duration::from_secs(1));
        stop.store(true, Ordering::Relaxed);
        let _ = flood.join();
        drop(handle);
        let expected = 1000.0 / (352.0 * 1000.0 / 44_100.0);
        assert!(
            f64::from(during) > expected * 0.8,
            "{during} sound packets in a second of flooding, expected about {expected}"
        );
        assert!(flushes.try_recv().is_err(), "no restart of the timeline");
    }

    #[test]
    fn l16_packets_are_big_endian() {
        let mut p = setup(Codec::L16);
        let mut pcm = vec![0i16; SAMPLES_PER_PACKET];
        pcm[0] = 0x0102;
        let out = p.next(Some(&pcm), Duration::ZERO);
        assert_eq!(out.audio.len(), 12 + SAMPLES_PER_PACKET * 2);
        assert_eq!(out.audio[12..14], [1, 2]);
    }
}
