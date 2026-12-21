//! Mock RAOP receiver that behaves like shairport-sync: RTSP over TCP, sound, control and timing
//! over UDP, all on 127.0.0.1. Decrypts and decodes ALAC or L16 back to samples and checks the
//! rules of the stream as packets arrive; broken rules go to `errors`.
//!
//! Ported from `test/raop/mock-receiver.ts`. It runs on threads of its own, so the client under
//! test cannot delay it.

#![allow(dead_code)]

use aws_lc_rs::cipher::{AES_128, DecryptingKey, DecryptionContext, UnboundCipherKey};
use aws_lc_rs::rsa::{OAEP_SHA1_MGF1SHA1, OaepPrivateDecryptingKey};
use base64::Engine as _;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use farscreen_crypto::digest::Credentials;
use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const NTP_OFFSET: f64 = 2_208_988_800.0;

/// Reads an ALAC escape frame back into samples.
pub fn alac_verbatim_decode(frame: &[u8]) -> Result<Vec<i16>, String> {
    let mut pos = 0usize;
    let mut get = |n: u32| -> Result<u32, String> {
        let mut v = 0u32;
        for _ in 0..n {
            let byte = frame.get(pos >> 3).ok_or("ALAC frame truncated")?;
            v = (v << 1) | u32::from((byte >> (7 - (pos & 7))) & 1);
            pos += 1;
        }
        Ok(v)
    };
    if get(3)? != 1 {
        return Err("not a stereo element".into());
    }
    get(4)?;
    if get(12)? != 0 {
        return Err("unused header bits set".into());
    }
    let has_size = get(1)?;
    let shift = get(2)?;
    let escape = get(1)?;
    if escape == 0 || shift != 0 {
        return Err("compressed ALAC frame".into());
    }
    let frames = if has_size == 1 { get(32)? } else { 352 };
    let overhead = if has_size == 1 { 8 } else { 4 };
    if u64::from(frames) * 4 + overhead > frame.len() as u64 {
        return Err("ALAC sample count exceeds packet size".into());
    }
    let samples = frames as usize * 2;
    let mut pcm = Vec::with_capacity(samples);
    for _ in 0..samples {
        pcm.push(get(16)? as u16 as i16);
    }
    if get(3)? != 7 {
        return Err("missing end tag".into());
    }
    if pos.div_ceil(8) != frame.len() {
        return Err(format!(
            "frame length {}, expected {}",
            frame.len(),
            pos.div_ceil(8)
        ));
    }
    Ok(pcm)
}

#[derive(Debug, Clone)]
pub struct AudioPacket {
    pub seq: u16,
    pub ts: u32,
    pub ssrc: u32,
    pub marker: bool,
    pub pcm: Vec<i16>,
    pub at: Instant,
}

#[derive(Debug, Clone)]
pub struct SyncRecord {
    pub first: bool,
    pub head_ts: u32,
    pub latency: u32,
    pub ntp_ms: f64,
    pub at: Instant,
}

#[derive(Debug, Clone)]
pub struct TimingRecord {
    pub origin_echo: bool,
    pub rtt: Duration,
    pub recv_ms: f64,
}

#[derive(Debug, Clone)]
pub struct RequestRecord {
    pub method: String,
    pub uri: String,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtpInfo {
    pub seq: u16,
    pub rtptime: u32,
}

#[derive(Default)]
pub struct MockOptions {
    pub password: Option<String>,
    pub rsa: Option<Arc<OaepPrivateDecryptingKey>>,
    /// Answer ANNOUNCE with 453.
    pub busy: bool,
    /// Answer ANNOUNCE with 403 unless `POST /auth-setup` came first on this connection.
    pub need_auth_setup: bool,
    /// Drop every Nth sound datagram (loss).
    pub drop_every: u32,
    /// Ask for dropped packets again at once.
    pub auto_resend: bool,
    /// Send the digest challenge with `realm=raop`, without quotes.
    pub unquoted_realm: bool,
    /// Leave volume requests after the initial one unanswered.
    pub ignore_volume_changes: bool,
}

#[derive(Default)]
pub struct State {
    pub requests: Vec<RequestRecord>,
    pub audio: Vec<AudioPacket>,
    pub resent: Vec<AudioPacket>,
    pub dropped: Vec<u16>,
    pub dropped_pcm: HashMap<u16, Vec<i16>>,
    /// Packets or syncs sent before a FLUSH that arrived after it (dropped, as receivers do).
    pub late: u32,
    pub syncs: Vec<SyncRecord>,
    pub timing: Vec<TimingRecord>,
    pub volumes: Vec<f64>,
    pub record: Option<RtpInfo>,
    pub flushes: Vec<RtpInfo>,
    pub errors: Vec<String>,
    pub l16: bool,
    pub encrypted: bool,
    pub connections: u32,
    aes: Option<([u8; 16], [u8; 16])>,
    client: Option<(u16, u16)>,
    expect_marker: bool,
    expect_first_sync: bool,
    last: Option<AudioPacket>,
    audio_count: u32,
    timing_sent: HashMap<[u8; 8], Instant>,
}

impl State {
    pub fn methods(&self) -> Vec<String> {
        self.requests.iter().map(|r| r.method.clone()).collect()
    }

    fn decode(&self, packet: &[u8]) -> Result<AudioPacket, String> {
        if packet.len() < 12 {
            return Err("short packet".into());
        }
        let mut payload = packet[12..].to_vec();
        if let Some((key, iv)) = self.aes {
            let whole = payload.len() & !15;
            if whole > 0 {
                let key = UnboundCipherKey::new(&AES_128, &key).map_err(|e| e.to_string())?;
                let key = DecryptingKey::cbc(key).map_err(|e| e.to_string())?;
                key.decrypt(&mut payload[..whole], DecryptionContext::Iv128(iv.into()))
                    .map_err(|e| e.to_string())?;
            }
        }
        let pcm = if self.l16 {
            let (pairs, _) = payload.as_chunks::<2>();
            pairs.iter().map(|b| i16::from_be_bytes(*b)).collect()
        } else {
            alac_verbatim_decode(&payload)?
        };
        Ok(AudioPacket {
            seq: u16::from_be_bytes([packet[2], packet[3]]),
            ts: u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]),
            ssrc: u32::from_be_bytes([packet[8], packet[9], packet[10], packet[11]]),
            marker: packet[1] & 0x80 != 0,
            pcm,
            at: Instant::now(),
        })
    }
}

fn ntp_to_ms(seconds: u32, fraction: u32) -> f64 {
    (f64::from(seconds) - NTP_OFFSET) * 1000.0 + f64::from(fraction) / 4_294_967_296.0 * 1000.0
}

fn word(bytes: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

pub struct Mock {
    pub state: Arc<Mutex<State>>,
    pub port: u16,
    control: UdpSocket,
    timing: UdpSocket,
    udp_ports: [u16; 3],
    closing: Arc<AtomicBool>,
    connections: Arc<Mutex<Vec<TcpStream>>>,
    threads: Vec<JoinHandle<()>>,
}

struct Shared {
    state: Arc<Mutex<State>>,
    options: MockOptions,
    nonce: String,
    audio_port: u16,
    control: UdpSocket,
    timing: UdpSocket,
    closing: Arc<AtomicBool>,
}

impl Shared {
    fn st(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn request_resend(&self, seq: u16, count: u16) {
        let Some((control, _)) = self.st().client else {
            return;
        };
        if self.closing.load(Ordering::Acquire) {
            return;
        }
        let mut b = [0u8; 8];
        b[0] = 0x80;
        b[1] = 0xd5;
        b[2..4].copy_from_slice(&1u16.to_be_bytes());
        b[4..6].copy_from_slice(&seq.to_be_bytes());
        b[6..8].copy_from_slice(&count.to_be_bytes());
        let _ = self.control.send_to(&b, ("127.0.0.1", control));
    }

    fn send_timing_request(&self) {
        let Some((_, timing)) = self.st().client else {
            return;
        };
        let mut b = [0u8; 32];
        b[0] = 0x80;
        b[1] = 0xd2;
        b[2..4].copy_from_slice(&7u16.to_be_bytes());
        let mut origin = [0u8; 8];
        aws_lc_rs::rand::fill(&mut origin).expect("random");
        b[24..32].copy_from_slice(&origin);
        self.st().timing_sent.insert(origin, Instant::now());
        let _ = self.timing.send_to(&b, ("127.0.0.1", timing));
    }

    fn on_audio(&self, packet: &[u8]) {
        let resend = {
            let mut st = self.st();
            match self.audio(&mut st, packet) {
                Ok(resend) => resend,
                Err(error) => {
                    st.errors.push(format!("audio: {error}"));
                    None
                }
            }
        };
        if let Some(seq) = resend {
            self.request_resend(seq, 1);
        }
    }

    /// Returns a sequence number to ask for again.
    fn audio(&self, st: &mut State, packet: &[u8]) -> Result<Option<u16>, String> {
        if packet.len() < 12 + 16 || packet[0] != 0x80 || packet[1] & 0x7f != 0x60 {
            return Err("bad audio header".into());
        }
        let p = st.decode(packet)?;
        let reference = st.flushes.last().copied().or(st.record);
        if st.expect_marker
            && !p.marker
            && let Some(r) = reference
        {
            let behind = r.seq.wrapping_sub(p.seq);
            if behind > 0 && behind < 0x8000 {
                st.late += 1;
                return Ok(None);
            }
        }
        if st.expect_marker != p.marker {
            let expected = st.expect_marker;
            st.errors.push(format!(
                "marker {} at seq {}, expected {expected}",
                p.marker, p.seq
            ));
        }
        if st.expect_marker {
            if let Some(r) = reference
                && (r.seq != p.seq || r.rtptime != p.ts)
            {
                st.errors.push(format!(
                    "first packet {}/{} != RTP-Info {}/{}",
                    p.seq, p.ts, r.seq, r.rtptime
                ));
            }
        } else if let Some(last) = &st.last {
            let mut errors = Vec::new();
            if p.seq != last.seq.wrapping_add(1) {
                errors.push(format!("seq jump {} -> {}", last.seq, p.seq));
            }
            if p.ts != last.ts.wrapping_add(352) {
                errors.push(format!(
                    "ts step {} at seq {}",
                    p.ts.wrapping_sub(last.ts),
                    p.seq
                ));
            }
            if p.ssrc != last.ssrc {
                errors.push("ssrc changed".into());
            }
            st.errors.extend(errors);
        }
        st.expect_marker = false;
        st.audio_count += 1;
        st.last = Some(p.clone());
        if self.options.drop_every > 0 && st.audio_count.is_multiple_of(self.options.drop_every) {
            st.dropped.push(p.seq);
            st.dropped_pcm.insert(p.seq, p.pcm);
            Ok(self.options.auto_resend.then_some(p.seq))
        } else {
            st.audio.push(p);
            Ok(None)
        }
    }

    fn on_control(&self, m: &[u8]) {
        let mut st = self.st();
        if m.len() >= 2 && m[1] == 0xd4 {
            if m.len() != 20 {
                st.errors.push("sync length".into());
                return;
            }
            let first = m[0] == 0x90;
            let head_ts = word(m, 16);
            if let Some(r) = st.flushes.last().copied() {
                let behind = r.rtptime.wrapping_sub(head_ts);
                if st.expect_first_sync && !first && behind > 0 && behind < 0x8000_0000 {
                    st.late += 1;
                    return;
                }
            }
            if first != st.expect_first_sync {
                let expected = st.expect_first_sync;
                st.errors
                    .push(format!("sync first={first}, expected {expected}"));
            }
            if u16::from_be_bytes([m[2], m[3]]) != 7 {
                st.errors.push("sync bytes 2..3 != 7".into());
            }
            st.expect_first_sync = false;
            st.syncs.push(SyncRecord {
                first,
                head_ts,
                latency: head_ts.wrapping_sub(word(m, 4)),
                ntp_ms: ntp_to_ms(word(m, 8), word(m, 12)),
                at: Instant::now(),
            });
        } else if m.len() >= 4 && m[1] == 0xd6 {
            match st.decode(&m[4..]) {
                Ok(p) => st.resent.push(p),
                Err(error) => st.errors.push(format!("resend: {error}")),
            }
        } else {
            let head: String = m.iter().take(2).map(|b| format!("{b:02x}")).collect();
            st.errors.push(format!("unexpected control packet {head}"));
        }
    }

    fn on_timing(&self, m: &[u8]) {
        let mut st = self.st();
        if m.len() != 32 || m[1] != 0xd3 {
            st.errors.push("bad timing reply".into());
            return;
        }
        let mut origin = [0u8; 8];
        origin.copy_from_slice(&m[8..16]);
        let sent = st.timing_sent.get(&origin).copied();
        st.timing.push(TimingRecord {
            origin_echo: sent.is_some(),
            rtt: sent.map_or(Duration::MAX, |at| at.elapsed()),
            recv_ms: ntp_to_ms(word(m, 16), word(m, 20)),
        });
    }

    /// Answers one request; returns the reply and whether to end the connection after it.
    fn answer(
        &self,
        method: &str,
        uri: &str,
        h: &BTreeMap<String, String>,
        body: &[u8],
        conn: &mut ConnectionState,
    ) -> (String, bool) {
        let mut st = self.st();
        st.requests.push(RequestRecord {
            method: method.to_owned(),
            uri: uri.to_owned(),
            headers: h.clone(),
            body: body.to_vec(),
        });
        let mut out: Vec<(String, String)> = vec![
            ("CSeq".into(), h.get("cseq").cloned().unwrap_or_default()),
            ("Server".into(), "AirTunes/105.1".into()),
        ];
        let (mut code, mut text) = (200, "OK");
        let mut response_body = String::new();
        if let Some(password) = &self.options.password
            && method != "OPTIONS"
        {
            let a = h.get("authorization").cloned().unwrap_or_default();
            let g = |k: &str| {
                let needle = format!("{k}=\"");
                a.find(&needle)
                    .and_then(|at| {
                        let rest = &a[at + needle.len()..];
                        rest.find('"').map(|end| rest[..end].to_owned())
                    })
                    .unwrap_or_default()
            };
            let expected = Credentials {
                username: &g("username"),
                password,
                realm: "raop",
                nonce: &self.nonce,
                method,
                uri: &g("uri"),
            }
            .response(false);
            if a.is_empty() || g("response") != expected {
                code = 401;
                text = "Unauthorized";
                let realm = if self.options.unquoted_realm {
                    "realm=raop".to_owned()
                } else {
                    "realm=\"raop\"".to_owned()
                };
                out.push((
                    "WWW-Authenticate".into(),
                    format!("Digest {realm}, nonce=\"{}\"", self.nonce),
                ));
            }
        }
        let rtp_info = |value: Option<&String>| -> Option<RtpInfo> {
            let value = value?;
            let rest = value.split("seq=").nth(1)?;
            let (seq, rest) = rest.split_once(";rtptime=")?;
            let end = rest
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(rest.len());
            Some(RtpInfo {
                seq: seq.parse().ok()?,
                rtptime: rest[..end].parse().ok()?,
            })
        };
        if code == 200 {
            match method {
                "OPTIONS" => out.push((
                    "Public".into(),
                    "ANNOUNCE, SETUP, RECORD, PAUSE, FLUSH, TEARDOWN, OPTIONS, GET_PARAMETER, SET_PARAMETER".into(),
                )),
                "POST" => {
                    if uri == "/auth-setup" {
                        conn.auth_setup = true;
                    }
                }
                "ANNOUNCE" => 'announce: {
                    if self.options.busy || conn.announced {
                        (code, text) = (453, "Not Enough Bandwidth");
                        break 'announce;
                    }
                    if self.options.need_auth_setup && !conn.auth_setup {
                        (code, text) = (403, "Forbidden");
                        break 'announce;
                    }
                    let sdp = String::from_utf8_lossy(body).into_owned();
                    let lines: Vec<&str> = sdp.split("\r\n").collect();
                    st.l16 = lines.contains(&"a=rtpmap:96 L16/44100/2");
                    if !st.l16 && !lines.contains(&"a=fmtp:96 352 0 16 40 10 14 2 255 0 0 44100") {
                        st.errors.push("fmtp line".into());
                    }
                    let key = lines.iter().find_map(|l| l.strip_prefix("a=rsaaeskey:"));
                    let iv = lines.iter().find_map(|l| l.strip_prefix("a=aesiv:"));
                    if key.is_some() != iv.is_some() {
                        (code, text) = (456, "Invalid");
                        break 'announce;
                    }
                    if let (Some(key), Some(iv)) = (key, iv) {
                        let engine = GeneralPurpose::new(
                            &base64::alphabet::STANDARD,
                            GeneralPurposeConfig::new()
                                .with_decode_padding_mode(DecodePaddingMode::Indifferent),
                        );
                        let rsa = self.options.rsa.as_ref().expect("mock has no RSA key");
                        let wrapped = engine.decode(key).expect("base64 key");
                        let mut plain = vec![0u8; rsa.min_output_size()];
                        let plain = rsa
                            .decrypt(&OAEP_SHA1_MGF1SHA1, &wrapped, &mut plain, None)
                            .expect("OAEP");
                        let iv = engine.decode(iv).expect("base64 iv");
                        st.aes = Some((
                            plain.try_into().expect("16-byte key"),
                            iv.try_into().expect("16-byte iv"),
                        ));
                        st.encrypted = true;
                    }
                    conn.announced = true;
                }
                "SETUP" => {
                    let t = h.get("transport").cloned().unwrap_or_default();
                    let find = |k: &str| {
                        t.split(';')
                            .find_map(|p| p.strip_prefix(k))
                            .and_then(|v| v.parse::<u16>().ok())
                    };
                    match (conn.announced, find("control_port="), find("timing_port=")) {
                        (true, Some(control), Some(timing)) => {
                            st.client = Some((control, timing));
                            out.push((
                                "Transport".into(),
                                format!(
                                    "RTP/AVP/UDP;unicast;interleaved=0-1;mode=record;control_port={};timing_port={};server_port={}",
                                    self.control.local_addr().map_or(0, |a| a.port()),
                                    self.timing.local_addr().map_or(0, |a| a.port()),
                                    self.audio_port
                                ),
                            ));
                            out.push(("Session".into(), "1".into()));
                            out.push(("Audio-Jack-Status".into(), "connected; type=analog".into()));
                            conn.timing_after_reply = true;
                        }
                        _ => (code, text) = (451, "Invalid"),
                    }
                }
                "RECORD" => {
                    if h.get("session").map(String::as_str) != Some("1") {
                        st.errors.push("RECORD without session".into());
                    }
                    match rtp_info(h.get("rtp-info")) {
                        Some(info) => st.record = Some(info),
                        None => st.errors.push("RECORD without RTP-Info".into()),
                    }
                    st.expect_marker = true;
                    st.expect_first_sync = true;
                    st.last = None;
                    out.push(("Audio-Latency".into(), "11025".into()));
                }
                "SET_PARAMETER" => {
                    let text = String::from_utf8_lossy(body).into_owned();
                    let value = text
                        .strip_prefix("volume: ")
                        .and_then(|v| v.strip_suffix("\r\n"))
                        .filter(|v| v.split_once('.').is_some_and(|(_, d)| d.len() == 6))
                        .and_then(|v| v.parse::<f64>().ok());
                    match value {
                        Some(v) => st.volumes.push(v),
                        None => st.errors.push(format!("SET_PARAMETER body {text:?}")),
                    }
                }
                "FLUSH" => {
                    match rtp_info(h.get("rtp-info")) {
                        Some(info) => st.flushes.push(info),
                        None => st.errors.push("FLUSH without RTP-Info".into()),
                    }
                    st.expect_marker = true;
                    st.expect_first_sync = true;
                    st.last = None;
                }
                "GET_PARAMETER" => response_body = "volume: -20.000000\r\n".into(),
                "TEARDOWN" => out.push(("Connection".into(), "close".into())),
                _ => (code, text) = (501, "Not Implemented"),
            }
        }
        if !response_body.is_empty() {
            out.push(("Content-Type".into(), "text/parameters".into()));
            out.push(("Content-Length".into(), response_body.len().to_string()));
        }
        let mut reply = format!("RTSP/1.0 {code} {text}\r\n");
        for (k, v) in out {
            reply.push_str(&format!("{k}: {v}\r\n"));
        }
        reply.push_str("\r\n");
        reply.push_str(&response_body);
        (reply, method == "TEARDOWN" && code == 200)
    }
}

#[derive(Default)]
struct ConnectionState {
    announced: bool,
    auth_setup: bool,
    timing_after_reply: bool,
}

fn serve(shared: Arc<Shared>, mut stream: TcpStream) {
    let mut buffer: Vec<u8> = Vec::new();
    let mut conn = ConnectionState::default();
    let mut chunk = [0u8; 4096];
    while !shared.closing.load(Ordering::Acquire) {
        match stream.read(&mut chunk) {
            Ok(0) => return,
            Ok(n) => buffer.extend_from_slice(&chunk[..n]),
            Err(_) => return,
        }
        while let Some(end) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buffer[..end]).into_owned();
            let mut lines = head.split("\r\n");
            let first: Vec<&str> = lines.next().unwrap_or_default().split(' ').collect();
            let method = first.first().copied().unwrap_or_default().to_owned();
            let uri = first.get(1).copied().unwrap_or_default().to_owned();
            let mut headers = BTreeMap::new();
            for line in lines {
                if let Some((k, v)) = line.split_once(':') {
                    headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
                }
            }
            let length: usize = headers
                .get("content-length")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            if buffer.len() < end + 4 + length {
                break;
            }
            let body = buffer[end + 4..end + 4 + length].to_vec();
            buffer.drain(..end + 4 + length);
            let (reply, end_after) = shared.answer(&method, &uri, &headers, &body, &mut conn);
            if shared.options.ignore_volume_changes
                && method == "SET_PARAMETER"
                && shared.state.lock().expect("state").volumes.len() > 1
            {
                continue;
            }
            let _ = stream.write_all(reply.as_bytes());
            if std::mem::take(&mut conn.timing_after_reply) {
                // shairport-sync asks for the time right after SETUP.
                shared.send_timing_request();
            }
            if end_after {
                let _ = stream.shutdown(Shutdown::Write);
            }
        }
    }
}

type Handler = fn(&Shared, &[u8]);

fn udp_loop(shared: Arc<Shared>, socket: UdpSocket, handle: Handler) {
    // No read time-out: on Windows a receive that times out can swallow a datagram arriving at
    // that moment (seen as single lost packets on idle sockets). `close` wakes the thread.
    let mut buffer = [0u8; 4096];
    loop {
        let received = socket.recv_from(&mut buffer);
        if shared.closing.load(Ordering::Acquire) {
            return;
        }
        if let Ok((n, _)) = received {
            handle(&shared, &buffer[..n]);
        }
    }
}

impl Mock {
    pub fn start(options: MockOptions) -> Mock {
        let bind = || {
            let socket = UdpSocket::bind("127.0.0.1:0").expect("udp");
            let _ = socket2::SockRef::from(&socket).set_recv_buffer_size(4 << 20);
            socket
        };
        let (audio, control, timing) = (bind(), bind(), bind());
        let listener = TcpListener::bind("127.0.0.1:0").expect("tcp");
        listener.set_nonblocking(true).expect("nonblocking");
        let port = listener.local_addr().expect("address").port();
        let mut nonce = [0u8; 16];
        aws_lc_rs::rand::fill(&mut nonce).expect("random");
        let state = Arc::new(Mutex::new(State::default()));
        let closing = Arc::new(AtomicBool::new(false));
        let shared = Arc::new(Shared {
            state: state.clone(),
            options,
            nonce: nonce.iter().map(|b| format!("{b:02x}")).collect(),
            audio_port: audio.local_addr().expect("address").port(),
            control: control.try_clone().expect("clone"),
            timing: timing.try_clone().expect("clone"),
            closing: closing.clone(),
        });
        let connections: Arc<Mutex<Vec<TcpStream>>> = Arc::default();
        let mut threads = Vec::new();
        {
            let shared = shared.clone();
            let connections = connections.clone();
            threads.push(std::thread::spawn(move || {
                while !shared.closing.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            shared.st().connections += 1;
                            if let Ok(copy) = stream.try_clone() {
                                connections
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .push(copy);
                            }
                            let shared = shared.clone();
                            std::thread::spawn(move || serve(shared, stream));
                        }
                        Err(_) => std::thread::sleep(Duration::from_millis(5)),
                    }
                }
            }));
        }
        let port_of = |s: &UdpSocket| s.local_addr().expect("address").port();
        let udp_ports = [port_of(&audio), port_of(&control), port_of(&timing)];
        let sockets: [(UdpSocket, Handler); 3] = [
            (audio, Shared::on_audio),
            (control.try_clone().expect("clone"), Shared::on_control),
            (timing.try_clone().expect("clone"), Shared::on_timing),
        ];
        for (socket, handle) in sockets {
            let shared = shared.clone();
            threads.push(std::thread::spawn(move || udp_loop(shared, socket, handle)));
        }
        Mock {
            state,
            port,
            udp_ports,
            control,
            timing,
            closing,
            connections,
            threads,
        }
    }

    pub fn st(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn request_resend(&self, seq: u16, count: u16) {
        let Some((control, _)) = self.st().client else {
            return;
        };
        let mut b = [0u8; 8];
        b[0] = 0x80;
        b[1] = 0xd5;
        b[2..4].copy_from_slice(&1u16.to_be_bytes());
        b[4..6].copy_from_slice(&seq.to_be_bytes());
        b[6..8].copy_from_slice(&count.to_be_bytes());
        let _ = self.control.send_to(&b, ("127.0.0.1", control));
    }

    /// Another sender takes over: the receiver drops our control connection.
    pub fn drop_connections(&self) {
        for stream in self
            .connections
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
        {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }

    pub fn close(self) {
        self.closing.store(true, Ordering::Release);
        self.drop_connections();
        if let Ok(waker) = UdpSocket::bind("127.0.0.1:0") {
            for port in self.udp_ports {
                let _ = waker.send_to(&[0], ("127.0.0.1", port));
            }
        }
        for thread in self.threads {
            let _ = thread.join();
        }
    }
}

#[test]
fn the_mock_checks_alac_sample_count_before_allocating() {
    use farscreen_raop::packets::{FRAMES_PER_PACKET, SAMPLES_PER_PACKET, alac_verbatim_frame};

    let frame = alac_verbatim_frame(&[0; SAMPLES_PER_PACKET], FRAMES_PER_PACKET, true).unwrap();
    assert_eq!(
        alac_verbatim_decode(&frame[..frame.len() - 3]).unwrap_err(),
        "ALAC sample count exceeds packet size"
    );
}

#[test]
fn the_mock_checks_continuity_even_for_a_simulated_drop() {
    use farscreen_raop::packets::{SAMPLES_PER_PACKET, audio_header, l16_payload};

    let bind = || UdpSocket::bind("127.0.0.1:0").unwrap();
    let shared = Shared {
        state: Arc::default(),
        options: MockOptions {
            drop_every: 2,
            ..MockOptions::default()
        },
        nonce: String::new(),
        audio_port: 4810,
        control: bind(),
        timing: bind(),
        closing: Arc::default(),
    };
    let mut state = State {
        l16: true,
        ..State::default()
    };
    let pcm = l16_payload(&[0; SAMPLES_PER_PACKET]);
    for (seq, ts) in [(1, 352), (2, 705)] {
        let mut packet = audio_header(false, seq, ts, 1).to_vec();
        packet.extend_from_slice(&pcm);
        shared.audio(&mut state, &packet).unwrap();
    }
    assert_eq!(state.dropped, [2]);
    assert_eq!(state.errors, ["ts step 353 at seq 2"]);
}
