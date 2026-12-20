//! One WebRTC connection on a thread of its own.
//!
//! The thread owns the str0m state machine, the sockets and all timers. Everybody else talks to
//! it through a channel, and hears from it through the event callback, which runs on that thread.

use std::collections::VecDeque;
use std::fmt;
use std::net::{Ipv4Addr, SocketAddr};
use std::ops::RangeInclusive;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, TryRecvError, unbounded};
use parking_lot::Mutex;
use serde::Serialize;
use str0m::bwe::{Bitrate, BweKind};
use str0m::change::{SdpAnswer, SdpPendingOffer};
use str0m::format::Codec;
use str0m::media::{Direction, Frequency, KeyframeRequestKind, MediaKind, MediaTime, Mid, Pt};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event as Str0mEvent, IceConnectionState, Input, Output, Rtc};

use super::h264::{H264Framing, Preparer};
use super::net::{Socket, local_addresses};
use super::recovery::{Path, Recovery, RtcState, Step};
use super::signal::RtcSignal;
use crate::RtcError;
use crate::wait::{Event, Timer, wait};

const VIDEO_PT: u8 = 108;
const VIDEO_RTX_PT: u8 = 109;
/// Constrained Baseline 3.1. Browsers accept higher levels under it, and every one offers it.
const PROFILE_LEVEL_ID: u32 = 0x42e01f;
/// Packets of a large key frame must all fit while they wait for their turn.
const SEND_BUFFER: usize = 4096;

/// Media waiting for the thread. It is normally empty; a full one means the thread hangs.
const QUEUE: usize = 256;
/// Datagrams handled in a row before other work gets a turn.
const RECEIVE_BATCH: usize = 64;
/// The other side sends something at least every second (checks, reports), so this is an outage.
const SILENCE: Duration = Duration::from_secs(3);
const STATS_EVERY: Duration = Duration::from_secs(1);
/// Pictures waiting longer than this are stale. The rest is dropped until the next key frame.
const MAX_QUEUE_AGE: Duration = Duration::from_millis(500);
const QUEUE_RECOVERED: Duration = Duration::from_millis(100);
/// A picture still waiting after this long means that the next one should not be encoded yet.
const BACKLOG: Duration = Duration::from_millis(80);
const BACKLOG_CLEARED: Duration = Duration::from_millis(15);
/// Answers that do not fit before the connection counts as failed. Connecting resets the count.
const MAX_BAD_ANSWERS: u32 = 4;
/// Far more than any receiver has. They come from the network, so there has to be a limit.
const MAX_EARLY: usize = 64;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MediaKinds {
    pub video: bool,
    pub audio: bool,
}

#[derive(Debug, Clone)]
pub struct RtcOptions {
    pub media: MediaKinds,
    /// What the video encoder will produce at most.
    pub video_kbps: u32,
    pub audio_kbps: u32,
    /// Local ports to use, for tests and strict firewalls. None lets Windows choose.
    pub ports: Option<RangeInclusive<u16>>,
    /// Also offer 127.0.0.1, for a receiver page on this computer.
    pub loopback: bool,
    /// Offer the addresses of this computer in its networks. Tests turn this off, because Windows
    /// asks about the firewall for every new program that listens on one.
    pub network: bool,
    /// Lets the receiver delay the picture until it matches the sound. Off, both play as soon as
    /// possible, like the Electron version.
    pub lip_sync: bool,
    /// Holds pictures back until the first key frame. Only tests turn this off.
    pub start_with_key_frame: bool,
}

impl Default for RtcOptions {
    fn default() -> Self {
        Self {
            media: MediaKinds {
                video: true,
                audio: true,
            },
            video_kbps: 8000,
            audio_kbps: 128,
            ports: None,
            loopback: true,
            network: true,
            lip_sync: false,
            start_with_key_frame: true,
        }
    }
}

/// One encoded picture (access unit).
#[derive(Debug, Clone)]
pub struct VideoFrame {
    pub data: Vec<u8>,
    pub framing: H264Framing,
    /// The encoder says that decoding can start here. IDR pictures are recognized without it.
    pub key: bool,
    /// When the picture was captured. Must not go backwards.
    pub captured: Instant,
}

/// One Opus packet.
#[derive(Debug, Clone)]
pub struct AudioPacket {
    pub data: Vec<u8>,
    /// Index of its first sample at 48 kHz, counted without gaps.
    pub frame_index: u64,
    /// When that sample was played.
    pub captured: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum KeyFrameReason {
    /// Nothing can be shown before the first one.
    Start,
    /// The receiver lost the picture (PLI).
    Pli,
    /// The receiver asks for a full refresh (FIR).
    Fir,
    /// Pictures were dropped here because the network was too slow for them.
    Dropped,
}

#[derive(Debug, Clone, PartialEq)]
pub enum RtcEvent {
    /// To be passed to the receiver.
    Signal(RtcSignal),
    State(RtcState),
    /// The next picture should be a key frame. May repeat while one is being encoded.
    KeyFrame(KeyFrameReason),
    /// The network has not taken the last pictures yet (true), or has caught up (false). While
    /// true, the encoder should be given nothing: a picture skipped before it is encoded costs
    /// nothing, one dropped afterwards costs a key frame, which is the worst thing to send now.
    Backlog(bool),
    /// Estimated rate the network can take, for picture and sound together.
    Bandwidth {
        kbps: u32,
    },
    /// Once a second while connected.
    Stats(RtcStats),
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RtcStats {
    pub rtt_ms: Option<u32>,
    /// Media sent in the last second, retransmissions included.
    pub bitrate_kbps: u32,
    pub fps: u32,
    /// Share of packets lost on the way, 0 to 1.
    pub loss: Option<f32>,
    pub bandwidth_kbps: Option<u32>,
    // Totals since the connection was created.
    pub frames_sent: u64,
    pub frames_dropped: u64,
    pub audio_packets_sent: u64,
    pub key_frame_requests: u64,
}

enum Command {
    Signal(RtcSignal),
    Video(VideoFrame),
    Audio(AudioPacket),
    Media(MediaKinds),
    Rates { video_kbps: u32, audio_kbps: u32 },
    RestartIce,
    Outage(Duration),
    Close,
}

struct Link {
    commands: Sender<Command>,
    /// Media among the commands. Only that has a limit: a signal must neither be lost nor wait.
    waiting: AtomicUsize,
    wake: Arc<Event>,
    stats: Mutex<Option<RtcStats>>,
}

impl Link {
    fn control(&self, command: Command) {
        // An error only means that the thread has ended already.
        let _ = self.commands.send(command);
        self.wake.set();
    }

    fn media(&self, command: Command) -> bool {
        if self.waiting.fetch_add(1, Ordering::Relaxed) >= QUEUE {
            self.waiting.fetch_sub(1, Ordering::Relaxed);
            tracing::warn!("the connection thread is stuck, media was dropped");
            return false;
        }
        if self.commands.send(command).is_err() {
            self.waiting.fetch_sub(1, Ordering::Relaxed);
            return false; // the connection is over
        }
        self.wake.set();
        true
    }
}

/// Hands media to a connection, from any thread and without waiting.
#[derive(Clone)]
pub struct MediaSender(Arc<Link>);

impl MediaSender {
    /// False when the picture was not taken: the connection is over or does not keep up.
    pub fn video(&self, frame: VideoFrame) -> bool {
        self.0.media(Command::Video(frame))
    }

    pub fn audio(&self, packet: AudioPacket) -> bool {
        self.0.media(Command::Audio(packet))
    }
}

/// The sending end of one connection. Dropping it closes the connection.
pub struct RtcPeer {
    link: Arc<Link>,
    thread: Option<JoinHandle<()>>,
}

impl fmt::Debug for RtcPeer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RtcPeer").finish_non_exhaustive()
    }
}

impl RtcPeer {
    /// Starts connecting: the first event is the offer, or `Failed` when the connection could not
    /// be set up. The last state is always `Failed` or `Closed`. `on_event` runs on the
    /// connection's thread and must return quickly; it may use a [`MediaSender`] but not wait for
    /// this object.
    pub fn start(
        options: RtcOptions,
        on_event: impl FnMut(RtcEvent) + Send + 'static,
    ) -> Result<Self, RtcError> {
        Self::start_with(options, on_event, new_rtc)
    }

    fn start_with(
        options: RtcOptions,
        on_event: impl FnMut(RtcEvent) + Send + 'static,
        build: impl FnOnce(&RtcOptions, Instant) -> Rtc + Send + 'static,
    ) -> Result<Self, RtcError> {
        if !options.media.video && !options.media.audio {
            return Err(RtcError::NoMedia);
        }
        let wake = Arc::new(Event::new()?);
        let timer = Timer::new()?;
        let sockets = bind_sockets(&options, &[], &wake);
        if sockets.is_empty() {
            return Err(RtcError::NoAddress);
        }
        let (commands, inbox) = unbounded();
        let link = Arc::new(Link {
            commands,
            waiting: AtomicUsize::new(0),
            wake,
            stats: Mutex::new(None),
        });
        let parts = Parts {
            options,
            sockets,
            link: link.clone(),
            inbox,
            timer,
            on_event: Box::new(on_event),
        };
        let thread = thread::Builder::new()
            .name("farscreen-rtc".into())
            .spawn(move || parts.run(build))?;
        Ok(Self {
            link,
            thread: Some(thread),
        })
    }

    pub fn media(&self) -> MediaSender {
        MediaSender(self.link.clone())
    }

    /// Handles a signal from the receiver.
    pub fn signal(&self, signal: RtcSignal) {
        self.link.control(Command::Signal(signal));
    }

    /// Adds picture or sound to the running connection. Nothing is ever removed: what is not
    /// wanted any more is simply no longer sent.
    pub fn add_media(&self, media: MediaKinds) {
        self.link.control(Command::Media(media));
    }

    /// Tells the bandwidth estimation about new encoder settings.
    pub fn set_rates(&self, video_kbps: u32, audio_kbps: u32) {
        self.link.control(Command::Rates {
            video_kbps,
            audio_kbps,
        });
    }

    /// Looks for a new network path, for example after the computer changed networks. Waits for
    /// the answer when an offer is on its way.
    pub fn restart_ice(&self) {
        self.link.control(Command::RestartIce);
    }

    /// The latest statistics, None while not connected.
    pub fn stats(&self) -> Option<RtcStats> {
        self.link.stats.lock().clone()
    }

    pub fn close(self) {}

    /// Drops everything that is sent or received for a while, to test the recovery.
    #[doc(hidden)]
    pub fn simulate_outage(&self, duration: Duration) {
        self.link.control(Command::Outage(duration));
    }
}

impl Drop for RtcPeer {
    fn drop(&mut self) {
        self.link.control(Command::Close);
        if let Some(thread) = self.thread.take() {
            // Dropped inside its own event callback, the thread cannot wait for itself.
            if thread.thread().id() != thread::current().id() {
                let _ = thread.join();
            }
        }
    }
}

/// The addresses to use now. An error only concerns those of the networks.
fn usable_addresses(options: &RtcOptions) -> std::io::Result<Vec<Ipv4Addr>> {
    let mut addresses = Vec::new();
    if options.network {
        addresses.extend(local_addresses()?.into_iter().map(|a| a.ip));
    }
    if options.loopback {
        addresses.push(Ipv4Addr::LOCALHOST);
    }
    Ok(addresses)
}

fn bind_sockets(options: &RtcOptions, existing: &[Socket], wake: &Arc<Event>) -> Vec<Socket> {
    let mut addresses = usable_addresses(options).unwrap_or_else(|err| {
        tracing::warn!(%err, "network addresses cannot be listed");
        options
            .loopback
            .then_some(Ipv4Addr::LOCALHOST)
            .into_iter()
            .collect()
    });
    addresses.retain(|ip| existing.iter().all(|s| s.address.ip() != *ip));
    let bind = |ip: Ipv4Addr| {
        Socket::bind(ip, options.ports.as_ref(), wake)
            .inspect_err(|err| tracing::debug!(%err, "a network address cannot be used"))
            .ok()
    };
    addresses.into_iter().filter_map(bind).collect()
}

/// Initial bandwidth guess, the same rule as in the Electron version.
fn start_kbps(video_kbps: u32) -> u32 {
    (video_kbps / 10 * 6).clamp(300, 6000)
}

struct Track {
    mid: Mid,
    pt: Pt,
}

/// An offer the other side has not answered yet.
struct PendingOffer {
    change: SdpPendingOffer,
    sdp: String,
    video: Option<Mid>,
    audio: Option<Mid>,
    restart: bool,
}

/// Media tracks that exist in the session, sending or not.
#[derive(Default)]
struct Mids {
    video: Option<Mid>,
    audio: Option<Mid>,
}

/// The parts of an SDP answer that tell which offer it belongs to.
#[derive(Debug, PartialEq, Eq)]
struct Outline<'a> {
    mids: Vec<&'a str>,
    ufrag: Option<&'a str>,
}

impl<'a> Outline<'a> {
    fn of(sdp: &'a str) -> Self {
        let values = |name: &'static str| {
            sdp.lines()
                .filter_map(move |line| line.strip_prefix(name))
                .map(str::trim)
        };
        Self {
            mids: values("a=mid:").collect(),
            ufrag: values("a=ice-ufrag:").next(),
        }
    }
}

/// What the thread starts with.
struct Parts {
    options: RtcOptions,
    sockets: Vec<Socket>,
    link: Arc<Link>,
    inbox: Receiver<Command>,
    timer: Timer,
    on_event: Box<dyn FnMut(RtcEvent) + Send>,
}

impl Parts {
    /// Builds and runs the connection. str0m has assertions, from the creation of its certificate
    /// on, and a panic here would end the thread in silence. The owner would wait for ever.
    fn run(mut self, build: impl FnOnce(&RtcOptions, Instant) -> Rtc) {
        let epoch = Instant::now();
        let built = catch_unwind(AssertUnwindSafe(|| build(&self.options, epoch)));
        let Ok(rtc) = built else {
            tracing::error!("the connection could not be set up");
            (self.on_event)(RtcEvent::State(RtcState::Failed));
            return;
        };
        let mut worker = Worker::new(self, rtc, epoch);
        if catch_unwind(AssertUnwindSafe(|| worker.run())).is_err() {
            worker.crashed();
        }
    }
}

struct Worker {
    options: RtcOptions,
    link: Arc<Link>,
    inbox: Receiver<Command>,
    timer: Timer,
    on_event: Box<dyn FnMut(RtcEvent) + Send>,

    rtc: Rtc,
    sockets: Vec<Socket>,
    recovery: Recovery,
    ice: IceConnectionState,
    mids: Mids,
    /// The same in the order of the SDP.
    lines: Vec<Mid>,
    video: Option<Track>,
    audio: Option<Track>,
    pending: Option<PendingOffer>,
    /// What to do once the pending offer is answered.
    offer_again: bool,
    restart_again: bool,
    /// ICE user name in the last accepted answer. A new one shows that the other side restarted.
    remote_ufrag: Option<String>,
    bad_answers: u32,
    /// Candidates that came before the answer they belong to.
    early: Vec<Candidate>,
    /// Zero of all media times.
    epoch: Instant,
    last_received: Option<Instant>,
    outage_until: Option<Instant>,
    events: VecDeque<Str0mEvent>,

    h264: Preparer,
    need_key: bool,
    /// Pictures are dropped until the queue has drained.
    congested: bool,
    /// What the last `RtcEvent::Backlog` said.
    backlog: bool,
    stats: RtcStats,
    frames_last_second: u32,
    last_bytes: Option<(u64, Instant)>,
    loss: Option<f32>,
}

impl Worker {
    fn new(parts: Parts, rtc: Rtc, epoch: Instant) -> Self {
        let Parts {
            options,
            sockets,
            link,
            inbox,
            timer,
            on_event,
        } = parts;
        let need_key = options.start_with_key_frame;
        Self {
            rtc,
            options,
            link,
            inbox,
            timer,
            on_event,
            sockets,
            recovery: Recovery::new(),
            ice: IceConnectionState::New,
            mids: Mids::default(),
            lines: Vec::new(),
            video: None,
            audio: None,
            pending: None,
            offer_again: false,
            restart_again: false,
            remote_ufrag: None,
            bad_answers: 0,
            early: Vec::new(),
            epoch,
            last_received: None,
            outage_until: None,
            events: VecDeque::new(),
            h264: Preparer::default(),
            need_key,
            congested: false,
            backlog: false,
            stats: RtcStats::default(),
            frames_last_second: 0,
            last_bytes: None,
            loss: None,
        }
    }

    fn run(&mut self) {
        self.offer(false);
        let mut ready = true;
        // str0m wants to be emptied completely after every single change.
        while let Some(timeout) = self.drain() {
            if self.backlog {
                self.watch_backlog();
            }
            match self.inbox.try_recv() {
                Ok(Command::Close) | Err(TryRecvError::Disconnected) => {
                    if self.rtc.close().is_ok() {
                        self.drain();
                    }
                    break;
                }
                Ok(command) => {
                    self.command(command);
                    continue;
                }
                Err(TryRecvError::Empty) => {}
            }
            if ready {
                ready = self.receive();
                continue;
            }
            let now = Instant::now();
            if let Some(step) = self.watch_path(now).or_else(|| self.recovery.tick(now)) {
                self.step(step);
                continue;
            }
            if now >= timeout {
                if let Err(err) = self.rtc.handle_input(Input::Timeout(now)) {
                    self.broken(&err);
                }
                continue;
            }
            let deadlines = [
                Some(timeout),
                self.recovery.deadline(),
                self.silence_deadline(),
            ];
            ready = wait(
                &self.link.wake,
                &self.timer,
                deadlines.into_iter().flatten().min(),
            );
        }
        let last = self.recovery.finish(RtcState::Closed);
        *self.link.stats.lock() = None;
        if let Some(step) = last {
            self.step(step);
        }
    }

    /// After a panic nothing of str0m may be used again.
    fn crashed(&mut self) {
        tracing::error!("the connection crashed");
        *self.link.stats.lock() = None;
        if self.recovery.finish(RtcState::Failed).is_some() {
            // The callback may be what panicked.
            let _ = catch_unwind(AssertUnwindSafe(|| {
                (self.on_event)(RtcEvent::State(RtcState::Failed));
            }));
        }
    }

    // ---- network ------------------------------------------------------------------------------

    /// Sends and handles everything str0m has to say. None when the connection is over.
    fn drain(&mut self) -> Option<Instant> {
        loop {
            match self.rtc.poll_output() {
                Ok(Output::Timeout(at)) => match self.events.pop_front() {
                    Some(event) => self.event(event),
                    None if self.rtc.is_alive() => return Some(at),
                    None => return None,
                },
                Ok(Output::Transmit(packet)) => {
                    if self.in_outage() {
                        continue;
                    }
                    let Some(socket) = self.sockets.iter().find(|s| s.address == packet.source)
                    else {
                        continue;
                    };
                    if let Err(err) = socket.send(&packet.contents, packet.destination) {
                        // Lost like any other packet. Typical while a network is going away.
                        tracing::trace!(%err, "a packet was not sent");
                    }
                }
                // Handled once str0m is empty, because the handlers change its state again.
                Ok(Output::Event(event)) => self.events.push_back(event),
                Err(err) => {
                    self.broken(&err);
                    return None;
                }
            }
        }
    }

    fn broken(&mut self, err: &str0m::RtcError) {
        tracing::warn!(%err, "the connection broke");
        self.rtc.disconnect();
        if let Some(step) = self.recovery.finish(RtcState::Failed) {
            self.step(step);
        }
    }

    /// Reads a batch from every socket. False when all of them are empty.
    fn receive(&mut self) -> bool {
        let mut buffer = [0; 2048];
        let mut more = false;
        for i in 0..self.sockets.len() {
            for n in 0.. {
                if n == RECEIVE_BATCH {
                    more = true;
                    break;
                }
                let Some((length, source)) = self.sockets[i].receive(&mut buffer) else {
                    break;
                };
                if self.in_outage() {
                    continue;
                }
                let destination = self.sockets[i].address;
                self.datagram(&buffer[..length], source, destination);
                if self.drain().is_none() {
                    return false;
                }
            }
        }
        more
    }

    fn datagram(&mut self, data: &[u8], source: SocketAddr, destination: SocketAddr) {
        let Ok(contents) = data.try_into() else {
            return;
        }; // not WebRTC
        let now = Instant::now();
        let input = Input::Receive(
            now,
            Receive {
                proto: Protocol::Udp,
                source,
                destination,
                contents,
            },
        );
        if !self.rtc.accepts(&input) {
            return; // a stranger, or left over from before an ICE restart
        }
        self.last_received = Some(now);
        if let Err(err) = self.rtc.handle_input(input) {
            // Anybody can send us garbage, so one bad packet is no reason to give up.
            tracing::debug!(%err, "a packet was refused");
        }
    }

    fn in_outage(&self) -> bool {
        self.outage_until
            .is_some_and(|until| Instant::now() < until)
    }

    // ---- state --------------------------------------------------------------------------------

    fn silence_deadline(&self) -> Option<Instant> {
        // Once the path counts as down, only an arriving packet changes that.
        self.last_received
            .filter(|_| self.recovery.state() == RtcState::Connected)
            .map(|at| at + SILENCE)
    }

    /// ICE alone would notice a vanished receiver only after 15 seconds.
    fn watch_path(&mut self, now: Instant) -> Option<Step> {
        let path = if self.rtc.is_connected() {
            let heard = self.last_received.is_some_and(|at| now < at + SILENCE);
            if heard { Path::Up } else { Path::Down }
        } else {
            match self.ice {
                IceConnectionState::Disconnected => Path::Down,
                _ => Path::Checking,
            }
        };
        self.recovery.path(path, now)
    }

    fn step(&mut self, step: Step) {
        match step {
            Step::RestartIce => self.repair(),
            Step::Report(state) => {
                if state == RtcState::Connected {
                    self.bad_answers = 0;
                    self.apply_rates();
                } else {
                    *self.link.stats.lock() = None;
                    self.last_bytes = None;
                }
                (self.on_event)(RtcEvent::State(state));
                if state == RtcState::Connected
                    && self.video.is_some()
                    && self.options.start_with_key_frame
                {
                    // Whatever the decoder had before is of no use after a gap.
                    self.need_key = true;
                    (self.on_event)(RtcEvent::KeyFrame(KeyFrameReason::Start));
                }
            }
        }
    }

    fn event(&mut self, event: Str0mEvent) {
        match event {
            Str0mEvent::IceConnectionStateChange(state) => self.ice = state,
            Str0mEvent::KeyframeRequest(request) => {
                self.stats.key_frame_requests += 1;
                let reason = match request.kind {
                    KeyframeRequestKind::Pli => KeyFrameReason::Pli,
                    KeyframeRequestKind::Fir => KeyFrameReason::Fir,
                };
                (self.on_event)(RtcEvent::KeyFrame(reason));
            }
            Str0mEvent::EgressBitrateEstimate(
                BweKind::Twcc { estimate, .. } | BweKind::Remb { estimate, .. },
            ) => {
                let kbps = u32::try_from(estimate.as_u64() / 1000).unwrap_or(u32::MAX);
                if self.stats.bandwidth_kbps.replace(kbps) != Some(kbps) {
                    (self.on_event)(RtcEvent::Bandwidth { kbps });
                }
            }
            Str0mEvent::MediaEgressStats(stats) => {
                if self.video.as_ref().is_some_and(|v| v.mid == stats.mid) && stats.loss.is_some() {
                    self.loss = stats.loss;
                }
            }
            Str0mEvent::PeerStats(stats) => self.publish_stats(&stats),
            Str0mEvent::Closed => {
                if let Some(step) = self.recovery.finish(RtcState::Closed) {
                    self.step(step);
                }
            }
            _ => {}
        }
    }

    fn publish_stats(&mut self, peer: &str0m::stats::PeerStats) {
        let last = self.last_bytes.replace((peer.bytes_tx, peer.timestamp));
        let frames = std::mem::take(&mut self.frames_last_second);
        if self.recovery.state() != RtcState::Connected {
            self.last_bytes = None;
            return;
        }
        let Some((bytes, since)) = last else { return };
        let seconds = peer
            .timestamp
            .saturating_duration_since(since)
            .as_secs_f64()
            .max(0.001);
        let rtt = peer
            .selected_candidate_pair
            .as_ref()
            .and_then(|p| p.current_round_trip_time)
            .or(peer.rtt);
        self.stats.rtt_ms = rtt.map(|rtt| (rtt.as_secs_f64() * 1000.0).round() as u32);
        self.stats.bitrate_kbps =
            (peer.bytes_tx.saturating_sub(bytes) as f64 * 8.0 / 1000.0 / seconds).round() as u32;
        self.stats.fps = (f64::from(frames) / seconds).round() as u32;
        self.stats.loss = self.loss;
        *self.link.stats.lock() = Some(self.stats.clone());
        (self.on_event)(RtcEvent::Stats(self.stats.clone()));
    }

    fn command(&mut self, command: Command) {
        if matches!(command, Command::Video(_) | Command::Audio(_)) {
            self.link.waiting.fetch_sub(1, Ordering::Relaxed);
        }
        if self.recovery.over() {
            return; // only waits to be closed
        }
        match command {
            Command::Video(frame) => self.send_video(&frame),
            Command::Audio(packet) => self.send_audio(packet),
            Command::Signal(RtcSignal::Answer { sdp }) => self.answer(&sdp),
            Command::Signal(RtcSignal::Candidate { candidate, .. }) => {
                self.remote_candidate(&candidate)
            }
            Command::Signal(RtcSignal::Offer { .. }) => {
                tracing::warn!("ignoring an offer from the receiver")
            }
            Command::Signal(RtcSignal::EndOfCandidates) => {}
            Command::Media(kinds) => {
                self.options.media.video |= kinds.video;
                self.options.media.audio |= kinds.audio;
                self.offer(false);
            }
            Command::Rates {
                video_kbps,
                audio_kbps,
            } => {
                self.options.video_kbps = video_kbps;
                self.options.audio_kbps = audio_kbps;
                self.apply_rates();
            }
            Command::RestartIce => self.offer(true),
            Command::Outage(duration) => self.outage_until = Some(Instant::now() + duration),
            Command::Close => unreachable!("handled by the loop"),
        }
    }

    fn apply_rates(&mut self) {
        let wanted = u64::from(self.options.video_kbps + self.options.audio_kbps);
        // str0m sends only 10 % faster than its estimate, so a key frame would take long. Looking
        // for twice the rate leaves room for them.
        self.rtc
            .bwe()
            .set_bitrate(Bitrate::ZERO, Bitrate::kbps(wanted * 2));
    }

    // ---- negotiation --------------------------------------------------------------------------

    /// The path is lost. An offer without an answer by now may be lost as well.
    fn repair(&mut self) {
        match &self.pending {
            None => self.offer(true),
            Some(pending) => {
                if !pending.restart {
                    (self.offer_again, self.restart_again) = (true, true);
                }
                self.follow_network_changes();
                self.repeat_offer();
            }
        }
    }

    /// Offers what is missing, with or without an ICE restart.
    ///
    /// While an offer is unanswered, this waits for the answer. Nothing may replace an offer: the
    /// other side could have seen it, str0m names the media differently in every offer, and a
    /// browser accepts no new name in an old place. Such an offer ends the connection there.
    fn offer(&mut self, restart: bool) {
        if self.pending.is_some() {
            self.offer_again = true;
            self.restart_again |= restart;
            return;
        }
        self.offer_again = false;
        let restart = std::mem::take(&mut self.restart_again) || restart;
        // Before the first answer there is nothing to restart.
        let first = self.recovery.state() == RtcState::New;
        let restart = restart && !first;
        if restart {
            tracing::info!("restarting ICE");
            self.follow_network_changes();
        }
        let streams = if self.options.lip_sync {
            ["farscreen"; 2]
        } else {
            ["farscreen-video", "farscreen-audio"]
        };
        let mut api = self.rtc.sdp_api();
        let mut add = |kind, wanted: bool, mid: Option<Mid>, stream: &str, track: &str| {
            let new = wanted && mid.is_none();
            new.then(|| {
                api.add_media(
                    kind,
                    Direction::SendOnly,
                    Some(stream.into()),
                    Some(track.into()),
                    None,
                )
            })
        };
        let video = add(
            MediaKind::Video,
            self.options.media.video,
            self.mids.video,
            streams[0],
            "video",
        );
        let audio = add(
            MediaKind::Audio,
            self.options.media.audio,
            self.mids.audio,
            streams[1],
            "audio",
        );
        if restart {
            api.ice_restart(true);
        }
        let Some((offer, change)) = api.apply() else {
            return;
        };
        let sdp = offer.to_sdp_string();
        self.pending = Some(PendingOffer {
            change,
            sdp: sdp.clone(),
            video,
            audio,
            restart,
        });
        (self.on_event)(RtcEvent::Signal(RtcSignal::Offer { sdp }));
        if first {
            for socket in 0..self.sockets.len() {
                self.add_local_candidate(self.sockets[socket].address);
            }
            self.signal_candidates();
        } else {
            // Later offers contain all candidates already.
            (self.on_event)(RtcEvent::Signal(RtcSignal::EndOfCandidates));
        }
    }

    /// Sends the pending offer once more, word for word, so that either copy can be answered.
    fn repeat_offer(&mut self) {
        let Some(sdp) = self.pending.as_ref().map(|p| p.sdp.clone()) else {
            return;
        };
        (self.on_event)(RtcEvent::Signal(RtcSignal::Offer { sdp }));
        // The first offer has none, and new addresses may have come since the later ones.
        self.signal_candidates();
    }

    fn signal_candidates(&mut self) {
        let pending = self.pending.as_ref();
        let first = self
            .lines
            .first()
            .copied()
            .or_else(|| pending.and_then(|p| p.video.or(p.audio)))
            .map(|mid| mid.to_string());
        for i in 0..self.sockets.len() {
            // Without an ICE user name they count for the offer they follow.
            let Ok(candidate) = Candidate::host(self.sockets[i].address, Protocol::Udp) else {
                continue;
            };
            (self.on_event)(RtcEvent::Signal(RtcSignal::Candidate {
                candidate: candidate.to_sdp_string(),
                sdp_mid: first.clone(),
                sdp_mline_index: Some(0),
            }));
        }
        (self.on_event)(RtcEvent::Signal(RtcSignal::EndOfCandidates));
    }

    fn add_local_candidate(&mut self, address: SocketAddr) {
        match Candidate::host(address, Protocol::Udp) {
            Ok(candidate) => {
                self.rtc.add_local_candidate(candidate);
                self.drain();
            }
            Err(err) => tracing::debug!(%err, "a local address is of no use"),
        }
    }

    /// Opens sockets on addresses that are new and closes those on addresses that are gone.
    fn follow_network_changes(&mut self) {
        let Ok(current) = usable_addresses(&self.options) else {
            return;
        };
        let (kept, gone): (Vec<_>, Vec<_>) = std::mem::take(&mut self.sockets)
            .into_iter()
            .partition(|s| current.iter().any(|ip| s.address.ip() == *ip));
        self.sockets = kept;
        for socket in gone {
            if let Ok(candidate) = Candidate::host(socket.address, Protocol::Udp) {
                self.rtc.direct_api().invalidate_candidate(&candidate);
                self.drain();
            }
        }
        for socket in bind_sockets(&self.options, &self.sockets, &self.link.wake) {
            let address = socket.address;
            self.sockets.push(socket);
            self.add_local_candidate(address);
        }
    }

    /// Why this answer is not one to the pending offer. str0m finds out only after it has taken
    /// over half of the answer, which cannot be undone.
    fn misfit(&self, pending: &PendingOffer, answer: &Outline) -> Option<&'static str> {
        let added = [pending.video, pending.audio].into_iter().flatten();
        let expected = self.lines.iter().copied().chain(added);
        if !expected
            .map(|mid| mid.to_string())
            .eq(answer.mids.iter().copied())
        {
            return Some("it is about other media");
        }
        let Some(ufrag) = answer.ufrag else {
            return Some("it has no ICE user name");
        };
        let restarted = self.remote_ufrag.as_ref().is_some_and(|old| old != ufrag);
        match (self.remote_ufrag.is_some(), pending.restart) {
            (true, true) if !restarted => Some("it is older than the restart"),
            (true, false) if restarted => Some("it has a restart nobody asked for"),
            _ => None,
        }
    }

    fn answer(&mut self, sdp: &str) {
        let outline = Outline::of(sdp);
        let Some(pending) = &self.pending else {
            return self.extra_answer(&outline);
        };
        let parsed = match self.misfit(pending, &outline) {
            Some(reason) => Err(reason.to_owned()),
            None => SdpAnswer::from_sdp_string(sdp).map_err(|err| err.to_string()),
        };
        let answer = match parsed {
            Ok(answer) => answer,
            Err(reason) => {
                tracing::warn!(reason, "an answer does not fit the offer, repeating it");
                if self.bad_answer() {
                    self.repeat_offer();
                }
                return;
            }
        };
        self.remote_ufrag = outline.ufrag.map(str::to_owned);
        let Some(pending) = self.pending.take() else {
            return;
        };
        if let Err(err) = self.rtc.sdp_api().accept_answer(pending.change, answer) {
            // It fits, so another offer would only get the same answer.
            tracing::warn!(%err, "the receiver's answer was refused");
            return self.give_up();
        }
        self.lines
            .extend([pending.video, pending.audio].into_iter().flatten());
        self.mids.video = self.mids.video.or(pending.video);
        self.mids.audio = self.mids.audio.or(pending.audio);
        if self.drain().is_none() {
            return;
        }
        if let Some(mid) = pending.video {
            self.video = self.track(mid, Codec::H264);
        }
        if let Some(mid) = pending.audio {
            self.audio = self.track(mid, Codec::Opus);
        }
        let refused = (pending.video.is_some() && self.video.is_none())
            || (pending.audio.is_some() && self.audio.is_none());
        if refused && self.video.is_none() && self.audio.is_none() {
            tracing::warn!("the receiver supports neither H.264 nor Opus");
            return self.give_up();
        }
        if let Some(step) = self.recovery.answered(Instant::now()) {
            self.step(step);
        }
        for candidate in std::mem::take(&mut self.early) {
            self.rtc.add_remote_candidate(candidate);
            if self.drain().is_none() {
                return;
            }
        }
        if pending.video.is_some() && self.recovery.state() == RtcState::Connected {
            self.need_key = true;
            (self.on_event)(RtcEvent::KeyFrame(KeyFrameReason::Start));
        }
        if pending.restart {
            tracing::debug!("the ICE restart was answered");
        }
        if self.offer_again {
            self.offer(false);
        }
    }

    /// An answer although no offer is open. After a repeated offer that is the second copy.
    fn extra_answer(&mut self, answer: &Outline) {
        if answer.ufrag == self.remote_ufrag.as_deref()
            || !matches!(
                self.recovery.state(),
                RtcState::Connecting | RtcState::Disconnected
            )
        {
            return;
        }
        // The other side restarted ICE without being asked, so the two ends do not agree.
        tracing::debug!("an answer too many, offering again");
        if self.bad_answer() {
            self.offer(true);
        }
    }

    /// Counts an answer that does not fit. False when it was the last one.
    fn bad_answer(&mut self) -> bool {
        self.bad_answers += 1;
        if self.bad_answers > MAX_BAD_ANSWERS {
            tracing::warn!("the receiver's answers never fit the offers");
            self.give_up();
            return false;
        }
        true
    }

    fn give_up(&mut self) {
        if let Some(step) = self.recovery.finish(RtcState::Failed) {
            self.step(step);
        }
    }

    fn track(&mut self, mid: Mid, codec: Codec) -> Option<Track> {
        let writer = self.rtc.writer(mid)?;
        let pt = writer
            .payload_params()
            .find(|p| p.spec().codec == codec)?
            .pt();
        Some(Track { mid, pt })
    }

    fn remote_candidate(&mut self, line: &str) {
        // Browsers hide their addresses behind .local names. Those cannot be used here, and need
        // not be: the browser's own checks reach us and show the address.
        let Ok(candidate) = Candidate::from_sdp_string(line) else {
            tracing::debug!("a remote candidate cannot be used");
            return;
        };
        // Browsers say which answer a candidate belongs to.
        let known =
            candidate.ufrag().is_some() && candidate.ufrag() == self.remote_ufrag.as_deref();
        if self.pending.is_some() && !known {
            if self.early.len() < MAX_EARLY {
                self.early.push(candidate);
            }
        } else {
            self.rtc.add_remote_candidate(candidate);
        }
    }

    // ---- media --------------------------------------------------------------------------------

    fn send_video(&mut self, frame: &VideoFrame) {
        // Before anything else, because it keeps the parameter sets.
        let Some(picture) = self.h264.prepare(&frame.data, frame.framing) else {
            return;
        };
        let Some(Track { mid, pt }) = self.video else {
            return;
        };
        if self.recovery.state() != RtcState::Connected {
            self.need_key |= self.options.start_with_key_frame;
            return;
        }
        self.watch_queue(mid);
        if self.congested || (self.need_key && !frame.key && !picture.key) {
            self.stats.frames_dropped += 1;
            return;
        }
        let time = frame.captured.saturating_duration_since(self.epoch);
        let time = MediaTime::from_90khz((time.as_nanos() * 9 / 100_000) as u64);
        if self.write(mid, pt, frame.captured, time, picture.data) {
            self.need_key = false;
            self.stats.frames_sent += 1;
            self.frames_last_second += 1;
            self.watch_backlog();
        }
    }

    fn send_audio(&mut self, packet: AudioPacket) {
        let Some(Track { mid, pt }) = self.audio else {
            return;
        };
        if self.recovery.state() != RtcState::Connected {
            return;
        }
        let time = MediaTime::new(packet.frame_index, Frequency::FORTY_EIGHT_KHZ);
        if self.write(mid, pt, packet.captured, time, packet.data.into()) {
            self.stats.audio_packets_sent += 1;
        }
    }

    fn write(
        &mut self,
        mid: Mid,
        pt: Pt,
        captured: Instant,
        time: MediaTime,
        data: Arc<[u8]>,
    ) -> bool {
        let Some(writer) = self.rtc.writer(mid) else {
            return false;
        };
        writer
            .write(pt, captured, time, data)
            .inspect_err(|err| tracing::warn!(%err, "media was not accepted"))
            .is_ok()
    }

    /// How long the oldest packet has been waiting for its turn.
    fn queue_age(&mut self, mid: Mid) -> Duration {
        let mut api = self.rtc.direct_api();
        let oldest = api
            .stream_tx_by_mid(mid, None)
            .and_then(|s| s.queue_info())
            .and_then(|q| q.first_unsent());
        oldest.map_or(Duration::ZERO, |at| at.elapsed())
    }

    fn watch_backlog(&mut self) {
        let Some(mid) = self.video.as_ref().map(|v| v.mid) else {
            return;
        };
        let age = self.queue_age(mid);
        let backlog = match self.backlog {
            true => age > BACKLOG_CLEARED,
            false => age > BACKLOG,
        };
        if backlog != self.backlog {
            self.backlog = backlog;
            (self.on_event)(RtcEvent::Backlog(backlog));
        }
    }

    /// The last resort for callers that ignore `RtcEvent::Backlog`, and for outages. Stops
    /// feeding a network that cannot keep up: old pictures would only arrive later and later.
    fn watch_queue(&mut self, mid: Mid) {
        let age = self.queue_age(mid);
        if !self.congested && age > MAX_QUEUE_AGE {
            tracing::debug!(?age, "the network is too slow, dropping pictures");
            self.congested = true;
            self.need_key = true;
        } else if self.congested && age < QUEUE_RECOVERED {
            self.congested = false;
            (self.on_event)(RtcEvent::KeyFrame(KeyFrameReason::Dropped));
        }
    }
}

fn new_rtc(options: &RtcOptions, now: Instant) -> Rtc {
    let mut config = Rtc::builder()
        .clear_codecs()
        .enable_opus(true, false)
        .enable_bwe(Some(Bitrate::kbps(start_kbps(options.video_kbps).into())))
        // The encoder should hear about a slower network at once, not averaged over 3 seconds.
        .set_bwe_smoothing(false)
        .set_stats_interval(Some(STATS_EVERY))
        .set_send_buffer_video(SEND_BUFFER);
    config.codec_config().add_h264(
        VIDEO_PT.into(),
        Some(VIDEO_RTX_PT.into()),
        true,
        PROFILE_LEVEL_ID,
    );
    // Checks every second, so that silence means an outage (see SILENCE).
    config.set_max_stun_rto(Duration::from_secs(1));
    config.build(now)
}

#[cfg(test)]
mod tests {
    use super::super::testing::{Page, Sender, options};
    use super::*;

    const UP: [RtcState; 2] = [RtcState::Connecting, RtcState::Connected];

    fn ufrag(sdp: &str) -> String {
        Outline::of(sdp).ufrag.unwrap().to_owned()
    }

    fn answer_sdp(signal: RtcSignal) -> String {
        match signal {
            RtcSignal::Answer { sdp } => sdp,
            other => panic!("{other:?}"),
        }
    }

    /// The worker without its thread. Whatever it says is in the channel.
    fn worker() -> (Worker, Receiver<RtcEvent>) {
        let (tell, events) = unbounded();
        let wake = Arc::new(Event::new().unwrap());
        let (commands, inbox) = unbounded();
        let options = options();
        let epoch = Instant::now();
        let rtc = new_rtc(&options, epoch);
        let parts = Parts {
            sockets: bind_sockets(&options, &[], &wake),
            options,
            link: Arc::new(Link {
                commands,
                waiting: AtomicUsize::new(0),
                wake,
                stats: Mutex::new(None),
            }),
            inbox,
            timer: Timer::new().unwrap(),
            on_event: Box::new(move |event| {
                let _ = tell.send(event);
            }),
        };
        (Worker::new(parts, rtc, epoch), events)
    }

    fn offers(events: &Receiver<RtcEvent>) -> Vec<String> {
        events
            .try_iter()
            .filter_map(|event| match event {
                RtcEvent::Signal(RtcSignal::Offer { sdp }) => Some(sdp),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_restart_before_the_first_answer_waits_for_it() {
        let (mut sender, mut page) = (Sender::new(options()), Page::new());
        let first = sender.offer().unwrap();
        sender.peer.restart_ice();
        sender.peer.restart_ice();
        thread::sleep(Duration::from_millis(100));
        assert!(
            !sender
                .events
                .try_iter()
                .any(|e| matches!(e, RtcEvent::Signal(RtcSignal::Offer { .. }))),
            "nothing may replace an offer that the page could have seen"
        );
        let answer = page.answer(&first).unwrap();
        sender.peer.signal(answer);
        let second = sender.offer().unwrap();
        assert_ne!(ufrag(&first), ufrag(&second), "the restart was forgotten");
        assert_eq!(Outline::of(&first).mids, Outline::of(&second).mids);
        let answer = page.answer(&second).unwrap();
        sender.peer.signal(answer);
        assert!(sender.connects(&mut page), "{:?}", sender.states);
        assert_eq!(sender.states, UP);
    }

    #[test]
    fn media_and_a_restart_wait_for_the_first_answer_together() {
        let mut only_video = options();
        only_video.media.audio = false;
        let (mut sender, mut page) = (Sender::new(only_video), Page::new());
        let first = sender.offer().unwrap();
        sender.peer.add_media(MediaKinds {
            video: false,
            audio: true,
        });
        sender.peer.restart_ice();
        let answer = page.answer(&first).unwrap();
        sender.peer.signal(answer);
        let second = sender.offer().unwrap();
        assert_ne!(ufrag(&first), ufrag(&second));
        assert_eq!(Outline::of(&second).mids.len(), 2);
        let answer = page.answer(&second).unwrap();
        sender.peer.signal(answer);
        assert!(sender.connects(&mut page), "{:?}", sender.states);
    }

    #[test]
    fn a_running_connection_survives_restarts_in_a_row() {
        let (mut sender, mut page) = (Sender::new(options()), Page::new());
        assert!(sender.connects(&mut page), "{:?}", sender.states);
        for _ in 0..3 {
            sender.peer.restart_ice();
        }
        let media = sender.peer.media();
        let mut sent = 0;
        let done = sender.until(&mut page, |_, page| {
            if sent < 200 {
                sent += 1;
                media.audio(AudioPacket {
                    data: vec![0xfc, 0, 0],
                    frame_index: sent * 960,
                    captured: Instant::now(),
                });
            }
            page.audio.len() > 150
        });
        assert!(done, "{:?}, {} packets", sender.states, page.audio.len());
        assert_eq!(sender.states, UP);
    }

    #[test]
    fn pictures_wait_for_a_key_frame_and_the_page_can_ask_for_one() {
        let (mut sender, mut page) = (Sender::new(options()), Page::new());
        assert!(sender.connects(&mut page), "{:?}", sender.states);
        let picture = |kind: u8| VideoFrame {
            data: vec![0, 0, 0, 1, kind, 5, 6, 7],
            framing: H264Framing::AnnexB,
            key: false,
            captured: Instant::now(),
        };
        let media = sender.peer.media();
        let (delta, key) = (0x41, 0x65);
        assert!(media.video(picture(delta)) && media.video(picture(key)));
        assert!(sender.until(&mut page, |_, page| !page.video.is_empty()));
        // Annex B again, so the kind of picture is in the fifth byte.
        assert_eq!(page.video[0].1[4], key);
        while sender.events.try_recv().is_ok() {}
        page.ask_for_key_frame();
        let end = Instant::now() + Duration::from_secs(5);
        let asked = RtcEvent::KeyFrame(KeyFrameReason::Pli);
        while sender.events.try_iter().all(|event| event != asked) {
            assert!(Instant::now() < end, "the request got lost");
            page.turn();
        }
    }

    #[test]
    fn an_answer_to_something_else_brings_the_offer_again() {
        let (mut sender, mut page) = (Sender::new(options()), Page::new());
        let first = sender.offer().unwrap();
        let other = Sender::new(options()).offer().unwrap();
        let wrong = Page::new().answer(&other).unwrap();
        sender.peer.signal(wrong);
        assert_eq!(sender.offer().as_ref(), Some(&first));
        sender.peer.signal(RtcSignal::Answer {
            sdp: "nonsense".into(),
        });
        assert_eq!(sender.offer().as_ref(), Some(&first));
        let answer = page.answer(&first).unwrap();
        // The page answers every copy of an offer. The second answer changes nothing.
        sender.peer.signal(answer.clone());
        sender.peer.signal(answer);
        assert!(sender.connects(&mut page), "{:?}", sender.states);
        assert_eq!(sender.states, UP);
    }

    #[test]
    fn answers_that_never_fit_end_the_connection() {
        let mut sender = Sender::new(options());
        let first = sender.offer().unwrap();
        let mut repeated = 0;
        loop {
            sender.peer.signal(RtcSignal::Answer {
                sdp: "v=0\r\na=mid:zzz\r\na=ice-ufrag:abcd\r\n".into(),
            });
            match sender.offer() {
                Some(sdp) => assert_eq!(sdp, first),
                None => break,
            }
            repeated += 1;
        }
        assert_eq!(repeated, MAX_BAD_ANSWERS);
        assert_eq!(sender.states, [RtcState::Failed]);
    }

    #[test]
    fn an_old_answer_does_not_pass_for_the_answer_to_a_restart() {
        let (mut worker, events) = worker();
        let mut page = Page::new();
        worker.offer(false);
        let first = offers(&events).remove(0);
        let old = answer_sdp(page.answer(&first).unwrap());
        worker.answer(&old);
        worker.offer(true);
        let restart = offers(&events).remove(0);
        worker.answer(&old);
        assert_eq!(offers(&events).as_slice(), std::slice::from_ref(&restart));
        let new = answer_sdp(page.answer(&restart).unwrap());
        worker.answer(&new);
        assert!(worker.pending.is_none());
        assert_eq!(worker.remote_ufrag, Some(ufrag(&new)));
        assert!(offers(&events).is_empty());
    }

    /// Otherwise a lost offer would leave every later attempt waiting for its answer.
    #[test]
    fn a_repair_repeats_an_offer_that_may_be_lost() {
        let (mut worker, events) = worker();
        let mut page = Page::new();
        worker.offer(false);
        let first = offers(&events).remove(0);
        worker.answer(&answer_sdp(page.answer(&first).unwrap()));
        worker.repair();
        worker.repair();
        worker.repair();
        let restarts = offers(&events);
        assert_eq!(restarts.len(), 3);
        assert!(restarts.iter().all(|sdp| *sdp == restarts[0]));
        assert_ne!(ufrag(&restarts[0]), ufrag(&first));
        worker.answer(&answer_sdp(page.answer(&restarts[0]).unwrap()));
        assert!(worker.pending.is_none() && !worker.offer_again);
    }

    /// Reports only the end, and does not keep the owner waiting when it is closed.
    fn fails(
        build: impl FnOnce(&RtcOptions, Instant) -> Rtc + Send + 'static,
        mut on_event: impl FnMut(&RtcEvent) + Send + 'static,
    ) {
        let (tell, events) = unbounded();
        let peer = RtcPeer::start_with(
            options(),
            move |event| {
                let _ = tell.send(event.clone());
                on_event(&event);
            },
            build,
        )
        .unwrap();
        let end = Instant::now() + Duration::from_secs(5);
        let states: Vec<_> = std::iter::from_fn(|| events.recv_deadline(end).ok())
            .filter(|event| matches!(event, RtcEvent::State(_)))
            .collect();
        assert!(Instant::now() < end, "the thread is still there");
        assert_eq!(states, [RtcEvent::State(RtcState::Failed)]);
        let media = peer.media();
        peer.restart_ice();
        drop(peer);
        for _ in 0..QUEUE * 2 {
            assert!(!media.audio(AudioPacket {
                data: Vec::new(),
                frame_index: 0,
                captured: end,
            }));
        }
    }

    #[test]
    fn a_panic_while_building_is_reported() {
        fails(|_, _| panic!("no certificate, on purpose"), |_| {});
    }

    #[test]
    fn a_panic_while_running_is_reported() {
        fails(new_rtc, |event| {
            assert!(
                !matches!(event, RtcEvent::Signal(RtcSignal::Offer { .. })),
                "on purpose"
            );
        });
    }

    #[test]
    fn closing_is_reported_before_and_after_connecting() {
        for connect in [false, true] {
            let (mut sender, mut page) = (Sender::new(options()), Page::new());
            assert!(!connect || sender.connects(&mut page));
            let Sender { peer, events, .. } = sender;
            drop(peer);
            let last = events.try_iter().last();
            assert_eq!(last, Some(RtcEvent::State(RtcState::Closed)));
        }
    }
}
