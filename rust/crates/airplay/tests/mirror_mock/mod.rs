//! Mock AirPlay screen mirroring receiver on 127.0.0.1, ported from `test/airplay/mirror-mock.ts`.
//!
//! It does what a receiver does with the sender's stream, independently of the sender code:
//! completes the FairPlay SAP handshake with the receiver half (`FairPlayReceiver`) and unwraps the
//! stream key from the ekey, answers the SETUP sequence (control-first, or media-first when told to
//! refuse the control-only SETUP), runs the event channel and the NTP timing probe, accepts the
//! mirroring data connection, derives the picture keys itself (SHA-512 for AES-CTR, HKDF for
//! ChaCha20-Poly1305), decrypts and parses every packet (128-byte header, avcC, NAL lengths) and
//! records heartbeats, /feedback and TEARDOWN. The sound stream (type 96) is received the same
//! way: RTP packets decrypted (AES-128-CBC with the FairPlay key and eiv, or ChaCha20-Poly1305
//! with the descriptor's shk), ALAC decoded back to PCM, sync packets recorded.
//!
//! With `out` it writes the pictures as an Annex B stream, with `pcm` the decoded sound as raw
//! s16le 44.1 kHz stereo. Everything runs on threads of its own.

#![allow(dead_code)]

use aws_lc_rs::cipher::{AES_128, DecryptingKey, DecryptionContext, UnboundCipherKey};
use aws_lc_rs::iv::FixedLength;
use farscreen_airplay::plist::{self, Dict, Value};
use farscreen_crypto::aes::AesCtr;
use farscreen_crypto::chacha::{HapCipher, counter_nonce, hkdf, open};
use farscreen_crypto::hash::sha512;
use farscreen_crypto::system_random;
use farscreen_fairplay::FairPlayReceiver;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Video, photo, HLS, screen mirroring and FairPlay, no AirPlay 2 bits.
const FEATURES_PLAIN: u64 = 0x5a7f_fef7;
const FEATURES_COREUTILS: u64 =
    0x1_c340_405f_ca00 | (1 << 38) | (1 << 48) | (1 << 7) | (1 << 14) | 1;
const START: [u8; 4] = [0, 0, 0, 1];
const NTP_EPOCH_MS: f64 = 2_208_988_800_000.0;

#[derive(Debug, Clone, Default)]
pub struct MockOptions {
    /// Pairing secret: control and event channels are HomeKit-encrypted (CoreUtils receiver).
    pub secret: Option<Vec<u8>>,
    /// Do not advertise FairPlay SAP and answer /fp-setup with 404.
    pub no_fair_play: bool,
    /// Refuse the control-only SETUP with this status (media-first receivers).
    pub refuse_control_setup: Option<u16>,
    /// Answer SETUP with a PTP clock (timingPeerInfo.ClockID and timing headers).
    pub ptp: bool,
    /// widthPixels, heightPixels, maxFPS; 1920x1080@60 when not given.
    pub display: Option<(u32, u32, u32)>,
    /// supportedFormats.screenStream of /info (sound formats for mirroring).
    pub screen_formats: Option<u64>,
    /// Write the pictures here (Annex B).
    pub out: Option<PathBuf>,
    /// Write the decoded sound here (s16le stereo).
    pub pcm: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct Picture {
    pub key: bool,
    pub timestamp: u64,
    pub timeline: u64,
    /// NAL unit types in the picture.
    pub nal_types: Vec<u8>,
    pub bytes: usize,
    /// Unix ms when it was decrypted.
    pub at: f64,
}

#[derive(Debug, Clone)]
pub struct Codec {
    pub sps: Vec<u8>,
    pub pps: Vec<u8>,
    pub width: f32,
    pub height: f32,
}

#[derive(Debug, Clone)]
pub struct Sound {
    pub seq: u16,
    pub rtp: u32,
    /// Decoded s16le stereo.
    pub pcm: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct Sync {
    pub first: bool,
    pub kind: u8,
    pub playhead: u32,
    /// NTP: compact NTP time (1900 epoch); PTP: nanoseconds.
    pub network_time: u64,
    pub rtp_now: u32,
    pub timeline: u64,
}

#[derive(Debug, Clone)]
pub struct Request {
    pub method: String,
    pub uri: String,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

/// What the receiver saw. Tests read it through [`MirrorMock::state`].
#[derive(Default)]
pub struct State {
    pub requests: Vec<Request>,
    pub setups: Vec<(String, Dict)>,
    pub pictures: Vec<Picture>,
    pub codecs: Vec<Codec>,
    pub errors: Vec<String>,
    pub heartbeats: u32,
    pub feedbacks: u32,
    pub teardowns: u32,
    /// The sender's answers to our NTP timing request.
    pub timing_replies: Vec<Vec<u8>>,
    /// The raw stream key the FairPlay ekey carried.
    pub fair_play_key: Option<[u8; 16]>,
    pub eiv: Option<[u8; 16]>,
    pub audio: Vec<Sound>,
    pub syncs: Vec<Sync>,
    /// Answers to our requests for retransmission (original datagrams), and "gone" answers.
    pub resent: Vec<Vec<u8>>,
    pub resend_gone: Vec<u16>,
    pub audio_setup: Option<Dict>,
    video_stream: Option<(u64, Option<Vec<u8>>)>,
    sender_control: Option<SocketAddr>,
    fair_play: Option<FairPlayReceiver>,
    probed: bool,
}

struct Shared {
    o: MockOptions,
    features: u64,
    clock_id: u64,
    started: Instant,
    state: Mutex<State>,
    stopped: AtomicBool,
    /// Refuses the control-only SETUP with this status when not 0.
    refuse: AtomicU16,
    /// Data connections are ended (FIN) or broken (RST) by their own threads.
    end_data: AtomicBool,
    break_data: AtomicBool,
    events: Mutex<Option<(TcpStream, Option<HapCipher>)>>,
    event_port: u16,
    data_port: u16,
    audio_data: UdpSocket,
    audio_control: UdpSocket,
    timing: UdpSocket,
    out: Mutex<Option<File>>,
    pcm: Mutex<Option<File>>,
}

/// A started mock receiver. Dropping it stops it.
pub struct MirrorMock {
    pub port: u16,
    shared: Arc<Shared>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn unix_ms() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
        * 1000.0
}

/// Compact NTP time to ms of its epoch.
pub fn timestamp_ms(ts: u64) -> f64 {
    (ts >> 32) as f64 * 1000.0 + f64::from(ts as u32) / 4_294_967_296.0 * 1000.0
}

fn listener() -> TcpListener {
    let l = TcpListener::bind("127.0.0.1:0").expect("bind");
    l.set_nonblocking(true).expect("nonblocking");
    l
}

/// Non-blocking: on Windows a receive that times out leaves the socket in an undefined state,
/// and datagrams arriving at that moment were seen to get lost.
fn udp() -> UdpSocket {
    let s = UdpSocket::bind("127.0.0.1:0").expect("bind");
    s.set_nonblocking(true).expect("nonblocking");
    s
}

/// Writes everything to a non-blocking stream.
fn send_all(stream: &mut TcpStream, mut bytes: &[u8]) -> std::io::Result<()> {
    while !bytes.is_empty() {
        match stream.write(bytes) {
            Ok(0) => return Err(ErrorKind::WriteZero.into()),
            Ok(n) => bytes = &bytes[n..],
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn port(l: &TcpListener) -> u16 {
    l.local_addr().expect("address").port()
}

impl MirrorMock {
    pub fn start(o: MockOptions) -> Self {
        let control = listener();
        let events = listener();
        let data = listener();
        let mut features = if o.secret.is_some() {
            FEATURES_COREUTILS
        } else {
            FEATURES_PLAIN
        };
        if o.no_fair_play {
            features &= !(1 << 14);
        }
        let out = o.out.as_ref().map(|p| File::create(p).expect("out file"));
        let pcm = o.pcm.as_ref().map(|p| File::create(p).expect("pcm file"));
        let shared = Arc::new(Shared {
            features,
            clock_id: 0x1122_3344_5566_7788,
            started: Instant::now(),
            state: Mutex::default(),
            stopped: AtomicBool::new(false),
            refuse: AtomicU16::new(0),
            end_data: AtomicBool::new(false),
            break_data: AtomicBool::new(false),
            events: Mutex::new(None),
            event_port: port(&events),
            data_port: port(&data),
            audio_data: udp(),
            audio_control: udp(),
            timing: udp(),
            out: Mutex::new(out),
            pcm: Mutex::new(pcm),
            o,
        });
        let port = port(&control);
        let s = shared.clone();
        std::thread::spawn(move || accept(&s, &control, Role::Control));
        let s = shared.clone();
        std::thread::spawn(move || accept(&s, &events, Role::Events));
        let s = shared.clone();
        std::thread::spawn(move || accept(&s, &data, Role::Data));
        for socket in 0..3 {
            let s = shared.clone();
            std::thread::spawn(move || udp_loop(&s, socket));
        }
        Self { port, shared }
    }

    pub fn host(&self) -> &'static str {
        "127.0.0.1"
    }

    pub fn features(&self) -> u64 {
        self.shared.features
    }

    pub fn clock_id(&self) -> u64 {
        self.shared.clock_id
    }

    pub fn options(&self) -> &MockOptions {
        &self.shared.o
    }

    /// Receiver ms on its PTP time line now.
    pub fn remote_now_ms(&self) -> f64 {
        self.shared.started.elapsed().as_secs_f64() * 1000.0 + 1_000_000.0
    }

    pub fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.shared.state)
    }

    /// Refuses the control-only SETUP from now on.
    pub fn refuse_control_setup(&self, status: u16) {
        // Options are fixed at start; this one may change later, as in the TypeScript test.
        self.shared.refuse.store(status, Ordering::SeqCst);
    }

    /// Ends mirroring from the receiver side (closes the data connection in order).
    pub fn end_mirroring(&self) {
        self.shared.end_data.store(true, Ordering::SeqCst);
    }

    /// Breaks the data connection (network failure).
    pub fn break_data(&self) {
        self.shared.break_data.store(true, Ordering::SeqCst);
    }

    /// Announces a new PTP time line on the event channel.
    pub fn announce_timeline(&self, id: u64) {
        let body = plist::encode(&Value::Dict(
            Dict::new()
                .with("type", "updateTimingPeerInfo")
                .with("value", Dict::new().with("ClockID", id)),
        ));
        let msg = serialize(
            "POST /command RTSP/1.0",
            &[
                ("CSeq", "1".into()),
                ("Content-Type", "application/x-apple-binary-plist".into()),
            ],
            &body,
        );
        let mut events = lock(&self.shared.events);
        if let Some((stream, cipher)) = events.as_mut() {
            let bytes = match cipher {
                Some(c) => c.encrypt(&msg).expect("encrypt"),
                None => msg,
            };
            let _ = send_all(stream, &bytes);
        }
    }

    /// Asks the sender to send sound packets again, like a receiver that lost them.
    pub fn request_resend(&self, first: u16, count: u16) {
        let to = self
            .state()
            .sender_control
            .expect("no sync packet seen yet");
        let mut msg = vec![0x80, 0xd5, 0, 1];
        msg.extend_from_slice(&first.to_be_bytes());
        msg.extend_from_slice(&count.to_be_bytes());
        let _ = self.shared.audio_control.send_to(&msg, to);
    }

    /// NTP sessions: Unix ms at which the sample with RTP time `rtp` sounds, by the latest sync
    /// packet (the playhead sounds at its network time).
    pub fn audio_play_ms(&self, rtp: u32) -> Option<f64> {
        let state = self.state();
        let sync = state.syncs.last()?;
        if sync.kind != 0xd4 {
            return None;
        }
        let base = timestamp_ms(sync.network_time) - NTP_EPOCH_MS;
        Some(base + f64::from(rtp.wrapping_sub(sync.playhead) as i32) * 1000.0 / 44100.0)
    }

    pub fn stop(&self) {
        self.shared.stopped.store(true, Ordering::SeqCst);
        for file in [&self.shared.out, &self.shared.pcm] {
            if let Some(f) = lock(file).as_mut() {
                let _ = f.flush();
            }
        }
    }
}

impl Drop for MirrorMock {
    fn drop(&mut self) {
        self.stop();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Control,
    Events,
    Data,
}

fn accept(shared: &Arc<Shared>, listener: &TcpListener, role: Role) {
    while !shared.stopped.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _)) => {
                // Polled like the sockets of `udp`, for the same reason.
                let _ = stream.set_nonblocking(true);
                let _ = stream.set_nodelay(true);
                let s = shared.clone();
                std::thread::spawn(move || match role {
                    Role::Control => control_loop(&s, stream),
                    Role::Events => events_loop(&s, stream),
                    Role::Data => data_loop(&s, stream),
                });
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(_) => return,
        }
    }
}

/// Reads with a timeout; `None` when the connection is over.
fn read_some(shared: &Shared, stream: &mut TcpStream, buf: &mut [u8]) -> Option<usize> {
    loop {
        if shared.stopped.load(Ordering::SeqCst) {
            return None;
        }
        match stream.read(buf) {
            Ok(0) => return None,
            Ok(n) => return Some(n),
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(1));
                return Some(0);
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
}

fn serialize(first: &str, headers: &[(&str, String)], body: &[u8]) -> Vec<u8> {
    let mut head = format!("{first}\r\n");
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    if !body.is_empty() {
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    head.push_str("\r\n");
    let mut out = head.into_bytes();
    out.extend_from_slice(body);
    out
}

/// Splits a byte stream into RTSP or HTTP messages.
fn parse(buf: &mut Vec<u8>) -> Option<(String, BTreeMap<String, String>, Vec<u8>)> {
    let end = buf.windows(4).position(|w| w == b"\r\n\r\n")?;
    let text = String::from_utf8_lossy(&buf[..end]).into_owned();
    let mut lines = text.split("\r\n");
    let first = lines.next().unwrap_or_default().to_owned();
    let headers: BTreeMap<String, String> = lines
        .filter_map(|l| {
            let (k, v) = l.split_once(':')?;
            Some((k.trim().to_lowercase(), v.trim().to_owned()))
        })
        .collect();
    let len: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    if buf.len() < end + 4 + len {
        return None;
    }
    let body = buf[end + 4..end + 4 + len].to_vec();
    buf.drain(..end + 4 + len);
    Some((first, headers, body))
}

struct Answer {
    status: u16,
    headers: Vec<(&'static str, String)>,
    body: Vec<u8>,
}

impl Answer {
    fn status(status: u16) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    fn plist(dict: Dict, headers: Vec<(&'static str, String)>) -> Self {
        let mut headers = headers;
        headers.push(("Content-Type", "application/x-apple-binary-plist".into()));
        Self {
            status: 200,
            headers,
            body: plist::encode(&Value::Dict(dict)),
        }
    }

    fn bytes(body: Vec<u8>, headers: Vec<(&'static str, String)>) -> Self {
        Self {
            status: 200,
            headers,
            body,
        }
    }
}

fn control_loop(shared: &Arc<Shared>, mut stream: TcpStream) {
    let mut cipher = shared.o.secret.as_ref().map(|secret| {
        let read = hkdf(secret, "Control-Salt", "Control-Read-Encryption-Key").expect("key");
        let write = hkdf(secret, "Control-Salt", "Control-Write-Encryption-Key").expect("key");
        HapCipher::new(read, write)
    });
    let mut pending = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let Some(n) = read_some(shared, &mut stream, &mut buf) else {
            return;
        };
        if n == 0 {
            continue;
        }
        match cipher.as_mut() {
            Some(c) => match c.decrypt(&buf[..n]) {
                Ok(plain) => pending.extend(plain),
                Err(_) => {
                    lock(&shared.state)
                        .errors
                        .push("control decryption failed".into());
                    return;
                }
            },
            None => pending.extend_from_slice(&buf[..n]),
        }
        while let Some((first, headers, body)) = parse(&mut pending) {
            let mut parts = first.split(' ');
            let method = parts.next().unwrap_or_default().to_owned();
            let uri = parts.next().unwrap_or_default().to_owned();
            let protocol = parts.next().unwrap_or("RTSP/1.0").to_owned();
            let cseq = headers.get("cseq").cloned();
            let answer = answer(shared, &method, &uri, headers, body);
            let mut h = answer.headers;
            if let Some(cseq) = cseq {
                h.insert(0, ("CSeq", cseq));
            }
            h.push(("Server", "AirTunes/770.8.1".into()));
            let reason = if answer.status == 200 { "OK" } else { "Error" };
            let line = format!("{protocol} {} {reason}", answer.status);
            let out = serialize(&line, &h, &answer.body);
            let bytes = match cipher.as_mut() {
                Some(c) => c.encrypt(&out).expect("encrypt"),
                None => out,
            };
            if send_all(&mut stream, &bytes).is_err() {
                return;
            }
        }
    }
}

impl Shared {
    fn clock_headers(&self) -> Vec<(&'static str, String)> {
        if !self.o.ptp {
            return Vec::new();
        }
        // Milliseconds on the receiver's PTP time line: a fixed offset from our clock.
        let now = self.started.elapsed().as_millis() as u64 + 1_000_000;
        vec![
            ("X-Apple-RequestReceivedTimestamp", now.to_string()),
            ("X-Apple-ProcessingTime", "1".into()),
        ]
    }

    fn info(&self) -> Dict {
        let (w, h, fps) = self.o.display.unwrap_or((1920, 1080, 60));
        let display = Dict::new()
            .with("widthPixels", i64::from(w))
            .with("heightPixels", i64::from(h))
            .with("maxFPS", i64::from(fps))
            .with("uuid", "mock-display");
        let model = if self.o.secret.is_some() {
            "AppleTV11,1"
        } else {
            "AppleTV3,2"
        };
        let mut info = Dict::new()
            .with("deviceID", "AA:BB:CC:00:11:22")
            .with("features", Value::Integer(self.features.into()))
            .with("model", model)
            .with("name", "Mock Mirror")
            .with("sourceVersion", "770.8.1")
            .with("statusFlags", 4)
            .with("displays", vec![Value::Dict(display)]);
        if let Some(formats) = self.o.screen_formats {
            info.insert(
                "supportedFormats",
                Dict::new().with("screenStream", Value::Integer(formats.into())),
            );
        }
        info
    }

    fn refused_control_setup(&self) -> Option<u16> {
        match self.refuse.load(Ordering::SeqCst) {
            0 => self.o.refuse_control_setup,
            status => Some(status),
        }
    }
}

fn answer(
    shared: &Arc<Shared>,
    method: &str,
    uri: &str,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
) -> Answer {
    lock(&shared.state).requests.push(Request {
        method: method.into(),
        uri: uri.into(),
        headers,
        body: body.clone(),
    });
    match (method, uri) {
        ("GET", "/info" | "/server-info") => return Answer::plist(shared.info(), Vec::new()),
        ("POST", "/fp-setup") => {
            if shared.o.no_fair_play {
                return Answer::status(404);
            }
            let mut state = lock(&shared.state);
            if body.len() == 16 {
                // m1: a new exchange.
                state.fair_play = Some(FairPlayReceiver::new(system_random));
            }
            let Some(fp) = state.fair_play.as_mut() else {
                return Answer::status(400);
            };
            return match fp.exchange(&body) {
                Ok(reply) => Answer::bytes(
                    reply,
                    vec![("Content-Type", "application/octet-stream".into())],
                ),
                Err(e) => {
                    state.errors.push(format!("fp-setup: {e}"));
                    Answer::status(400)
                }
            };
        }
        ("POST", "/feedback") => {
            lock(&shared.state).feedbacks += 1;
            return Answer::bytes(Vec::new(), shared.clock_headers());
        }
        ("RECORD", _) => return Answer::bytes(Vec::new(), vec![("Audio-Latency", "0".into())]),
        ("TEARDOWN", _) => {
            lock(&shared.state).teardowns += 1;
            return Answer::bytes(Vec::new(), Vec::new());
        }
        ("SETUP", _) => {}
        _ => return Answer::status(404),
    }
    let body = plist::parse_dict(&body).unwrap_or_default();
    lock(&shared.state)
        .setups
        .push((uri.to_owned(), body.clone()));
    let streams: Option<Vec<Dict>> = match body.get("streams") {
        Some(Value::Array(s)) => Some(s.iter().filter_map(Value::as_dict).cloned().collect()),
        _ => None,
    };
    let root = body.get("sessionUUID").is_some();
    if streams.is_none()
        && let Some(status) = shared.refused_control_setup()
    {
        return Answer::status(status);
    }
    let mut reply = Dict::new();
    if root {
        let mut state = lock(&shared.state);
        if let Some(eiv) = body.data("eiv") {
            state.eiv = eiv.try_into().ok();
        }
        if let Some(ekey) = body.data("ekey") {
            let key = state.fair_play.as_ref().map(|fp| fp.unwrap_key(ekey));
            match key {
                Some(Ok(key)) => state.fair_play_key = Some(key),
                other => {
                    state.errors.push(format!("ekey: {other:?}"));
                    return Answer::status(400);
                }
            }
        }
        drop(state);
        reply.insert("eventPort", shared.event_port);
        let timing = body.str("timingProtocol");
        if timing == Some("NTP")
            && let Some(port) = body.num("timingPort")
        {
            probe_timing(shared, port as u16);
        }
        if timing == Some("PTP") && shared.o.ptp {
            reply.insert(
                "timingPeerInfo",
                Dict::new()
                    .with("ClockID", Value::Integer(shared.clock_id.into()))
                    .with("Addresses", vec![Value::from("127.0.0.1")]),
            );
        }
        if streams.is_none() {
            reply.insert("info", shared.info());
        }
    }
    if let Some(streams) = streams {
        let mut out = Vec::new();
        for s in streams {
            match s.num("type") {
                Some(96.0) => {
                    let data = shared.audio_data.local_addr().expect("address").port();
                    let control = shared.audio_control.local_addr().expect("address").port();
                    let mut r = Dict::new()
                        .with("type", 96)
                        .with("dataPort", data)
                        .with("controlPort", control);
                    if s.get("streamConnections").is_some() {
                        r.insert(
                            "streamConnections",
                            Dict::new()
                                .with(
                                    "streamConnectionTypeRTP",
                                    Dict::new().with("streamConnectionKeyPort", data),
                                )
                                .with(
                                    "streamConnectionTypeRTCP",
                                    Dict::new().with("streamConnectionKeyPort", control),
                                ),
                        );
                    }
                    lock(&shared.state).audio_setup = Some(s.clone());
                    out.push(Value::Dict(r));
                }
                Some(110.0) => {
                    let id = match s.get("streamConnectionID") {
                        Some(Value::Integer(n)) => *n as u64,
                        _ => 0,
                    };
                    let shk = s.data("shk").map(<[u8]>::to_vec);
                    lock(&shared.state).video_stream = Some((id, shk));
                    out.push(Value::Dict(
                        Dict::new()
                            .with("type", 110)
                            .with("dataPort", shared.data_port),
                    ));
                }
                _ => {}
            }
        }
        reply.insert("streams", out);
    }
    Answer::plist(reply, shared.clock_headers())
}

/// NTP: asks the sender's timing port once, like receivers do during SETUP.
fn probe_timing(shared: &Shared, port: u16) {
    let mut state = lock(&shared.state);
    if state.probed {
        return;
    }
    state.probed = true;
    let mut request = [0u8; 32];
    request[0] = 0x80;
    request[1] = 0xd2;
    request[2..4].copy_from_slice(&7u16.to_be_bytes());
    request[24..28].copy_from_slice(&0x1234_5678u32.to_be_bytes());
    let _ = shared.timing.send_to(&request, ("127.0.0.1", port));
}

fn events_loop(shared: &Arc<Shared>, mut stream: TcpStream) {
    let cipher = shared.o.secret.as_ref().map(|secret| {
        let write = hkdf(secret, "Events-Salt", "Events-Write-Encryption-Key").expect("key");
        let read = hkdf(secret, "Events-Salt", "Events-Read-Encryption-Key").expect("key");
        HapCipher::new(write, read)
    });
    let Ok(writer) = stream.try_clone() else {
        return;
    };
    *lock(&shared.events) = Some((writer, cipher));
    let mut buf = [0u8; 4096];
    while read_some(shared, &mut stream, &mut buf).is_some() {}
}

// ---- sound ------------------------------------------------------------------------------------

fn udp_loop(shared: &Arc<Shared>, which: u8) {
    let socket = match which {
        0 => &shared.audio_data,
        1 => &shared.audio_control,
        _ => &shared.timing,
    };
    let mut buf = [0u8; 4096];
    while !shared.stopped.load(Ordering::SeqCst) {
        let (n, from) = match socket.recv_from(&mut buf) {
            Ok(got) => got,
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(1));
                continue;
            }
            // Windows reports an ICMP answer to an earlier packet here; the socket works on.
            Err(_) => continue,
        };
        let msg = &buf[..n];
        match which {
            0 => {
                if let Err(e) = audio_packet(shared, msg) {
                    lock(&shared.state).errors.push(format!("audio: {e}"));
                }
            }
            1 => control_packet(shared, msg, from),
            _ => lock(&shared.state).timing_replies.push(msg.to_vec()),
        }
    }
}

fn audio_payload(shared: &Shared, packet: &[u8]) -> Result<Vec<u8>, String> {
    let header = &packet[..12];
    let body = &packet[12..];
    let state = lock(&shared.state);
    let shk = state
        .audio_setup
        .as_ref()
        .and_then(|s| s.data("shk"))
        .filter(|k| k.len() == 32)
        .map(<[u8]>::to_vec);
    if let Some(shk) = shk {
        // ChaCha20-Poly1305: nonce = 4 zero bytes + the last 8 bytes, AAD = time and SSRC.
        let split = body.len().checked_sub(8).ok_or("short packet")?;
        let mut nonce = [0u8; 12];
        nonce[4..].copy_from_slice(&body[split..]);
        let key: [u8; 32] = shk.try_into().map_err(|_| "key")?;
        return open(&key, nonce, &body[..split], &header[4..12]).map_err(|e| e.to_string());
    }
    if let (Some(key), Some(iv)) = (state.fair_play_key, state.eiv) {
        let mut out = body.to_vec();
        let whole = out.len() - out.len() % 16;
        if whole > 0 {
            let k = UnboundCipherKey::new(&AES_128, &key).map_err(|e| e.to_string())?;
            let d = DecryptingKey::cbc(k).map_err(|e| e.to_string())?;
            d.decrypt(
                &mut out[..whole],
                DecryptionContext::Iv128(FixedLength::from(&iv)),
            )
            .map_err(|e| e.to_string())?;
        }
        return Ok(out);
    }
    Ok(body.to_vec())
}

fn audio_packet(shared: &Shared, packet: &[u8]) -> Result<(), String> {
    if packet.len() < 12 || packet[0] != 0x80 || packet[1] & 0x7f != 0x60 {
        return Err(format!(
            "unexpected audio packet {:02x?}",
            &packet[..2.min(packet.len())]
        ));
    }
    if packet[8..12] != [0, 0, 0, 0] {
        lock(&shared.state)
            .errors
            .push("audio SSRC is not 0".into());
    }
    let pcm = decode_alac(&audio_payload(shared, packet)?)?;
    if let Some(f) = lock(&shared.pcm).as_mut() {
        let _ = f.write_all(&pcm);
    }
    lock(&shared.state).audio.push(Sound {
        seq: u16::from_be_bytes([packet[2], packet[3]]),
        rtp: u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]),
        pcm,
    });
    Ok(())
}

fn control_packet(shared: &Shared, msg: &[u8], from: SocketAddr) {
    let mut state = lock(&shared.state);
    state.sender_control = Some(from);
    let kind = msg.get(1).copied().unwrap_or(0);
    if kind == 0xd6 {
        // Retransmission: 0x80 0xd6 id + the original datagram, or 8 bytes when it is gone.
        if msg.len() == 8 {
            state.resend_gone.push(u16::from_be_bytes([msg[4], msg[5]]));
        } else {
            state.resent.push(msg[4..].to_vec());
        }
        return;
    }
    if kind != 0xd4 && kind != 0xd7 {
        state.errors.push(format!(
            "unknown control packet {:02x?}",
            &msg[..2.min(msg.len())]
        ));
        return;
    }
    let ptp = kind == 0xd7;
    if msg.len() != if ptp { 28 } else { 20 } || (msg[0] != 0x80 && msg[0] != 0x90) {
        state.errors.push("bad sync packet".into());
        return;
    }
    let u32_at = |at: usize| u32::from_be_bytes([msg[at], msg[at + 1], msg[at + 2], msg[at + 3]]);
    let u64_at = |at: usize| u64::from_be_bytes(msg[at..at + 8].try_into().unwrap_or([0; 8]));
    state.syncs.push(Sync {
        first: msg[0] == 0x90,
        kind,
        playhead: u32_at(4),
        network_time: u64_at(8),
        rtp_now: u32_at(16),
        timeline: if ptp { u64_at(20) } else { 0 },
    });
}

/// Decodes a stereo 16-bit ALAC frame of the verbatim kind (what senders of live sound use).
pub fn decode_alac(frame: &[u8]) -> Result<Vec<u8>, String> {
    let mut bit = 0usize;
    let mut read = |n: usize| -> Result<u32, String> {
        let mut v = 0u32;
        for _ in 0..n {
            let byte = frame.get(bit >> 3).ok_or("ALAC frame too short")?;
            v = (v << 1) | u32::from((byte >> (7 - (bit & 7))) & 1);
            bit += 1;
        }
        Ok(v)
    };
    if read(3)? != 1 {
        return Err("ALAC: not a channel pair element".into());
    }
    read(4)?;
    read(12)?;
    let has_size = read(1)?;
    if read(2)? != 0 {
        return Err("ALAC: unexpected extra bytes".into());
    }
    if read(1)? != 1 {
        return Err("ALAC: compressed frames are not expected".into());
    }
    let samples = if has_size == 1 { read(32)? } else { 352 };
    let mut pcm = Vec::with_capacity(samples as usize * 4);
    for _ in 0..samples * 2 {
        pcm.extend_from_slice(&(read(16)? as u16).to_le_bytes());
    }
    if read(3)? != 7 {
        return Err("ALAC: missing end tag".into());
    }
    Ok(pcm)
}

// ---- mirroring data ---------------------------------------------------------------------------

enum Decryptor {
    Chacha([u8; 32], u64),
    Aes(AesCtr),
}

impl Decryptor {
    /// Derived the way receivers do.
    fn new(shared: &Shared) -> Result<Self, String> {
        let state = lock(&shared.state);
        let (id, shk) = state.video_stream.clone().ok_or("no video stream")?;
        if let Some(secret) = &shared.o.secret {
            let key = hkdf(
                secret,
                &format!("DataStream-Salt{id}"),
                "DataStream-Output-Encryption-Key",
            )
            .map_err(|e| e.to_string())?;
            return Ok(Self::Chacha(key, 0));
        }
        // Plain control: the key comes from FairPlay, or shk when there is none.
        let shk = match (state.fair_play_key, shk) {
            (Some(key), _) => key.to_vec(),
            (None, Some(shk)) => shk,
            (None, None) => return Err("no stream key".into()),
        };
        let h = |label: &str| -> [u8; 16] {
            sha512(&[format!("{label}{id}").as_bytes(), &shk])[..16]
                .try_into()
                .unwrap_or([0; 16])
        };
        let ctr = AesCtr::new(&h("AirPlayStreamKey"), &h("AirPlayStreamIV"))
            .map_err(|e| e.to_string())?;
        Ok(Self::Aes(ctr))
    }

    fn decrypt(&mut self, payload: &[u8], header: &[u8]) -> Result<Vec<u8>, String> {
        match self {
            Self::Chacha(key, counter) => {
                let nonce = counter_nonce(*counter);
                *counter += 1;
                open(key, nonce, payload, header).map_err(|e| e.to_string())
            }
            Self::Aes(ctr) => ctr.encrypt(payload).map_err(|e| e.to_string()),
        }
    }
}

fn data_loop(shared: &Arc<Shared>, mut stream: TcpStream) {
    let mut pending: Vec<u8> = Vec::new();
    let mut decryptor: Option<Decryptor> = None;
    let mut buf = vec![0u8; 256 * 1024];
    let mut ended = false;
    loop {
        if shared.break_data.load(Ordering::SeqCst) {
            // A reset, not an orderly end.
            let _ = socket2::SockRef::from(&stream).set_linger(Some(Duration::ZERO));
            return;
        }
        if !ended && shared.end_data.load(Ordering::SeqCst) {
            ended = true;
            let _ = stream.shutdown(Shutdown::Write);
        }
        let Some(n) = read_some(shared, &mut stream, &mut buf) else {
            return;
        };
        pending.extend_from_slice(&buf[..n]);
        while pending.len() >= 128 {
            let size =
                u32::from_le_bytes([pending[0], pending[1], pending[2], pending[3]]) as usize;
            if pending.len() < 128 + size {
                break;
            }
            let header = pending[..128].to_vec();
            let payload = pending[128..128 + size].to_vec();
            pending.drain(..128 + size);
            if decryptor.is_none() {
                match Decryptor::new(shared) {
                    Ok(d) => decryptor = Some(d),
                    Err(e) => {
                        lock(&shared.state).errors.push(format!("data: {e}"));
                        continue;
                    }
                }
            }
            if let Some(d) = decryptor.as_mut()
                && let Err(e) = packet(shared, &header, &payload, d)
            {
                lock(&shared.state).errors.push(format!("data: {e}"));
            }
        }
    }
}

fn packet(shared: &Shared, header: &[u8], payload: &[u8], d: &mut Decryptor) -> Result<(), String> {
    let float = |at: usize| {
        f32::from_le_bytes([header[at], header[at + 1], header[at + 2], header[at + 3]])
    };
    match header[4] {
        2 => {
            let mut state = lock(&shared.state);
            if header[6] != 0x1e || !payload.is_empty() {
                state.errors.push("bad heartbeat".into());
            }
            state.heartbeats += 1;
            return Ok(());
        }
        1 => {
            if header[6] != 0x16 || header[7] != 0x01 {
                lock(&shared.state).errors.push("bad codec option".into());
            }
            let (sps, pps) = parse_codec(payload).ok_or("bad avcC")?;
            let (width, height) = (float(16), float(20));
            if float(40) != width || float(56) != width {
                lock(&shared.state).errors.push("codec rects differ".into());
            }
            if let Some(f) = lock(&shared.out).as_mut() {
                let mut bytes = START.to_vec();
                bytes.extend_from_slice(&sps);
                bytes.extend_from_slice(&START);
                bytes.extend_from_slice(&pps);
                let _ = f.write_all(&bytes);
            }
            lock(&shared.state).codecs.push(Codec {
                sps,
                pps,
                width,
                height,
            });
            return Ok(());
        }
        0 => {}
        other => return Err(format!("unknown packet type {other}")),
    }
    let plain = d.decrypt(payload, header)?;
    let mut nal_types = Vec::new();
    let mut annex_b = Vec::new();
    let mut at = 0;
    while at < plain.len() {
        if at + 4 > plain.len() {
            return Err("truncated NAL length".into());
        }
        let len =
            u32::from_be_bytes([plain[at], plain[at + 1], plain[at + 2], plain[at + 3]]) as usize;
        at += 4;
        if len == 0 || at + len > plain.len() {
            return Err(format!("bad NAL length {len}"));
        }
        nal_types.push(plain[at] & 0x1f);
        annex_b.extend_from_slice(&START);
        annex_b.extend_from_slice(&plain[at..at + len]);
        at += len;
    }
    let key = header[5] == 0x10;
    let mut state = lock(&shared.state);
    if key != nal_types.contains(&5) {
        state
            .errors
            .push(format!("IDR flag {key} but NAL types {nal_types:?}"));
    }
    state.pictures.push(Picture {
        key,
        timestamp: u64::from_le_bytes(header[8..16].try_into().unwrap_or([0; 8])),
        timeline: u64::from_le_bytes(header[40..48].try_into().unwrap_or([0; 8])),
        nal_types,
        bytes: plain.len(),
        at: unix_ms(),
    });
    drop(state);
    if let Some(f) = lock(&shared.out).as_mut() {
        let _ = f.write_all(&annex_b);
    }
    Ok(())
}

/// avcC (one SPS, one PPS) followed by the 4-byte trailer.
fn parse_codec(p: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    if p.len() < 12 || p[0] != 1 || p[4] != 0xff || p[5] != 0xe1 {
        return None;
    }
    let sps_len = usize::from(u16::from_be_bytes([p[6], p[7]]));
    let sps = p.get(8..8 + sps_len)?;
    let mut at = 8 + sps_len;
    if *p.get(at)? != 1 {
        return None;
    }
    let pps_len = usize::from(u16::from_be_bytes([*p.get(at + 1)?, *p.get(at + 2)?]));
    let pps = p.get(at + 3..at + 3 + pps_len)?;
    at += 3 + pps_len;
    let trailer = p.get(at..)?;
    if trailer.len() != 4 || trailer[0] != 2 || sps[0] & 0x1f != 7 || pps.first()? & 0x1f != 8 {
        return None;
    }
    if p[1..4] != sps[1..4] {
        return None;
    }
    Some((sps.to_vec(), pps.to_vec()))
}
