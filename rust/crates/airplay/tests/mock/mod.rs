//! Mock AirPlay receivers on 127.0.0.1, ported from `test/airplay/mock.ts`:
//!  - `Legacy`: Kodi or Apple TV 3 style (plain HTTP /play, /scrub, /rate, /stop, /playback-info,
//!    /photo, /reverse events), optional Digest password and AirPlay 1 device verification.
//!  - `Atv`: AirPlay 2 Apple TV (HomeKit pair-setup with a PIN or transient 3939, pair-verify,
//!    encrypted RTSP: SETUP, event channel, RECORD, feedback, /play, /playback-info).
//!  - `Tv`: AirPlay 2 third-party TV (no /play: play-queue /command over a type-130 stream).
//!
//! The receiver side of SRP and of every signature is computed here, not by the code under test.
//! It runs on threads of its own, so the client under test cannot delay it.

#![allow(dead_code)]

pub mod bignum;

use bignum::{Modulus, min_bytes, pad};
use farscreen_airplay::plist::{self, Dict, Value};
use farscreen_airplay::tlv8::{self, kind};
use farscreen_crypto::aes::AesCtr;
use farscreen_crypto::chacha::{HapCipher, hkdf, named_nonce, open, seal};
use farscreen_crypto::curves::{
    ed25519_public_key, ed25519_sign, ed25519_verify, x25519, x25519_public_key,
};
use farscreen_crypto::digest::Credentials;
use farscreen_crypto::hash::{sha1, sha512};
use farscreen_crypto::legacy::setup_seal;
use farscreen_crypto::system_random;
use std::collections::BTreeMap;
use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Variant {
    #[default]
    Legacy,
    Atv,
    Tv,
}

#[derive(Debug, Clone, Default)]
pub struct MockOptions {
    pub variant: Variant,
    /// Legacy: Digest password. AirPlay 2: the password used as the SRP code.
    pub password: Option<String>,
    /// Code of AirPlay 1 device verification.
    pub legacy_pin: Option<String>,
    /// HomeKit pairing code shown "on screen".
    pub pin: Option<String>,
    /// Accept transient pairing (X-Apple-HKP: 4).
    pub transient: bool,
    /// Answer /play with 500 this many times first.
    pub fail500: u32,
    /// /playback-info polls that report "not ready" after /play (default 1).
    pub loading_polls: Option<u32>,
    pub device_id: Option<String>,
    /// Never answer /play (a receiver that hangs).
    pub hang_play: bool,
    /// Legacy: accept /play at once but send the answer this much later.
    pub play_delay_ms: u64,
    /// Legacy: answer `GET /info` like an Apple TV 3 (AppleTV3,2, 220.68) does.
    pub apple_tv3: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Idle,
    Loading,
    Playing,
}

#[derive(Debug, Clone, Copy)]
pub struct Media {
    pub duration: f64,
    pub position: f64,
    pub rate: f64,
}

/// What the receiver saw and how it stands. Tests read it through [`Mock::state`].
pub struct State {
    /// `METHOD path` of every request, in order (after decryption).
    pub log: Vec<String>,
    /// Bodies of /play, with `userAgent` and `protocol` added.
    pub plays: Vec<Dict>,
    pub photos: Vec<Vec<u8>>,
    pub commands: Vec<Dict>,
    pub setups: Vec<Dict>,
    pub pin_shown: u32,
    pub phase: Phase,
    pub media: Option<Media>,
    pub volume: Option<f64>,
    /// HomeKit pairings: controller id to its long-term public key.
    pub paired: BTreeMap<String, Vec<u8>>,
    /// The Ed25519 key of the computer paired by AirPlay 1 device verification.
    pub legacy_paired: Option<Vec<u8>>,
    loading_left: u32,
    fail500: u32,
    end_after_poll: bool,
    cseq: u32,
}

/// One client connection, from any thread.
struct Peer {
    stream: TcpStream,
    /// Encrypts what we write and decrypts what we read, once pairing is done.
    cipher: Mutex<Option<HapCipher>>,
    closed: AtomicBool,
    reverse: AtomicBool,
}

impl Peer {
    fn write(&self, data: &[u8]) {
        let mut cipher = lock(&self.cipher);
        let bytes = match cipher.as_mut() {
            Some(c) => c.encrypt(data).expect("encrypt"),
            None => data.to_vec(),
        };
        let _ = (&self.stream).write_all(&bytes);
    }

    fn shut(&self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

struct Shared {
    o: MockOptions,
    state: Mutex<State>,
    stopped: AtomicBool,
    /// SETUP opened an event channel: commands wait a moment for the sender to connect to it.
    events_opened: AtomicBool,
    conns: Mutex<Vec<Arc<Peer>>>,
    event_conns: Mutex<Vec<Arc<Peer>>>,
    server_ltsk: [u8; 32],
    nonce: String,
}

/// A started mock receiver. Dropping it stops it.
pub struct Mock {
    pub port: u16,
    shared: Arc<Shared>,
}

/// Receiver side of SRP.
struct Srp {
    modulus: Modulus,
    prime: Vec<u8>,
    g: u8,
    legacy: bool,
    user: String,
    salt: [u8; 16],
    b: [u8; 32],
    big_b: Vec<u8>,
    v: Vec<u8>,
    key: Option<Vec<u8>>,
}

/// Per-connection state of the reader.
#[derive(Default)]
struct ConnState {
    verified: bool,
    srp: Option<Srp>,
    hkp: &'static str,
    verify: Option<HapVerify>,
    legacy_verify: Option<LegacyVerify>,
    secret: Option<Vec<u8>>,
}

struct HapVerify {
    e_pub: [u8; 32],
    client_e_pub: Vec<u8>,
    shared: [u8; 32],
}

struct LegacyVerify {
    auth_pub: Vec<u8>,
    shared: [u8; 32],
    atv_pub: [u8; 32],
    verify_pub: Vec<u8>,
}

struct Req {
    method: String,
    path: String,
    protocol: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    system_random(&mut b);
    b
}

fn prime(text: &str) -> Vec<u8> {
    let hex: String = text.chars().filter(char::is_ascii_hexdigit).collect();
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).expect("hex"))
        .collect()
}

fn hash(legacy: bool, parts: &[&[u8]]) -> Vec<u8> {
    if legacy {
        sha1(parts).to_vec()
    } else {
        sha512(parts).to_vec()
    }
}

impl Srp {
    fn start(legacy: bool, user: &str, password: &str) -> Self {
        let prime = if legacy {
            prime(include_str!("../data/prime-2048.txt"))
        } else {
            prime(include_str!("../data/prime-3072.txt"))
        };
        let modulus = Modulus::new(&prime);
        let len = modulus.bytes;
        let g: u8 = if legacy { 2 } else { 5 };
        let salt = random::<16>();
        let inner = hash(legacy, &[format!("{user}:{password}").as_bytes()]);
        let x = hash(legacy, &[&salt, &inner]);
        let v = modulus.pow(&[g], &x);
        let k = hash(legacy, &[&prime, &pad(&[g], len)]);
        loop {
            let b = random::<32>();
            let big_b = modulus.add(&modulus.mul(&k, &v), &modulus.pow(&[g], &b));
            if pad(&big_b, len)[0] != 0 {
                return Self {
                    modulus,
                    prime,
                    g,
                    legacy,
                    user: user.to_owned(),
                    salt,
                    b,
                    big_b,
                    v,
                    key: None,
                };
            }
        }
    }

    fn public(&self) -> Vec<u8> {
        pad(&self.big_b, self.modulus.bytes)
    }

    /// M2 when the client's proof is right.
    fn finish(&mut self, a: &[u8], m1: &[u8]) -> Option<Vec<u8>> {
        let (l, len) = (self.legacy, self.modulus.bytes);
        let h = |parts: &[&[u8]]| hash(l, parts);
        let u = h(&[&pad(a, len), &pad(&self.big_b, len)]);
        let base = self.modulus.mul(a, &self.modulus.pow(&self.v, &u));
        let s = self.modulus.pow(&base, &self.b);
        let s = min_bytes(&s).to_vec();
        let key = if l {
            [h(&[&s, &[0, 0, 0, 0]]), h(&[&s, &[0, 0, 0, 1]])].concat()
        } else {
            h(&[&s])
        };
        let hn = h(&[min_bytes(&self.prime)]);
        let hg = h(&[&[self.g]]);
        let hx: Vec<u8> = hn.iter().zip(&hg).map(|(a, b)| a ^ b).collect();
        let expect = h(&[
            &hx,
            &h(&[self.user.as_bytes()]),
            &self.salt,
            min_bytes(a),
            min_bytes(&self.big_b),
            &key,
        ]);
        if expect != m1 {
            return None;
        }
        let m2 = h(&[min_bytes(a), m1, &key]);
        self.key = Some(key);
        Some(m2)
    }
}

fn serialize(first: &str, headers: &[(&str, String)], body: &[u8]) -> Vec<u8> {
    let mut head = format!("{first}\r\n");
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
    [head.as_bytes(), body].concat()
}

/// Complete messages at the front of `buf`: first line, headers in lower case, body.
fn messages(buf: &mut Vec<u8>) -> Vec<(String, BTreeMap<String, String>, Vec<u8>)> {
    let mut out = Vec::new();
    loop {
        let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
            return out;
        };
        let head = String::from_utf8_lossy(&buf[..end]).into_owned();
        let mut lines = head.split("\r\n");
        let first = lines.next().unwrap_or_default().to_owned();
        let mut headers = BTreeMap::new();
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
            }
        }
        let len: usize = headers
            .get("content-length")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        if buf.len() < end + 4 + len {
            return out;
        }
        let body = buf[end + 4..end + 4 + len].to_vec();
        buf.drain(..end + 4 + len);
        out.push((first, headers, body));
    }
}

fn xml(dict: &Dict) -> Vec<u8> {
    let mut items = String::new();
    for (k, v) in dict.iter() {
        let value = match v {
            Value::Integer(i) => format!("<integer>{i}</integer>"),
            Value::Real(r) if r.fract() == 0.0 => format!("<integer>{r}</integer>"),
            Value::Real(r) => format!("<real>{r}</real>"),
            Value::Bool(b) => format!("<{b}/>"),
            Value::String(s) => format!("<string>{s}</string>"),
            other => panic!("not in the XML mock: {other:?}"),
        };
        items.push_str(&format!("<key>{k}</key>{value}"));
    }
    format!(r#"<?xml version="1.0"?><plist version="1.0"><dict>{items}</dict></plist>"#)
        .into_bytes()
}

fn query(path: &str, key: &str) -> Option<f64> {
    let (_, q) = path.split_once('?')?;
    q.split('&')
        .filter_map(|p| p.split_once('='))
        .find(|(k, _)| *k == key)
        .and_then(|(_, v)| v.parse().ok())
}

fn derive16(label: &str, secret: &[u8]) -> [u8; 16] {
    let h = sha512(&[label.as_bytes(), secret]);
    std::array::from_fn(|i| h[i])
}

fn ed_public(seed: &[u8; 32]) -> [u8; 32] {
    ed25519_public_key(seed).expect("key")
}

impl Mock {
    pub fn start(o: MockOptions) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.set_nonblocking(true).expect("nonblocking");
        let port = listener.local_addr().expect("address").port();
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                log: Vec::new(),
                plays: Vec::new(),
                photos: Vec::new(),
                commands: Vec::new(),
                setups: Vec::new(),
                pin_shown: 0,
                phase: Phase::Idle,
                media: None,
                volume: None,
                paired: BTreeMap::new(),
                legacy_paired: None,
                loading_left: 0,
                fail500: o.fail500,
                end_after_poll: false,
                cseq: 0,
            }),
            o,
            stopped: AtomicBool::new(false),
            events_opened: AtomicBool::new(false),
            conns: Mutex::default(),
            event_conns: Mutex::default(),
            server_ltsk: random(),
            nonce: format!("n{}", farscreen_airplay::util::hex(&random::<6>())),
        });
        let s = shared.clone();
        std::thread::spawn(move || accept_loop(&s, listener, false, None));
        Self { port, shared }
    }

    pub fn device_id(&self) -> String {
        self.shared.device_id()
    }

    /// The TXT record the device advertises.
    pub fn txt(&self) -> BTreeMap<String, String> {
        self.shared.txt()
    }

    /// The state, to read or change.
    pub fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.shared.state)
    }

    pub fn log_has(&self, line: &str) -> bool {
        self.state().log.iter().any(|l| l == line)
    }

    pub fn log_count(&self, line: &str) -> usize {
        self.state().log.iter().filter(|l| *l == line).count()
    }

    /// Client connections still open, without the event channel.
    pub fn open_connections(&self) -> usize {
        lock(&self.shared.conns)
            .iter()
            .filter(|c| !c.closed.load(Ordering::SeqCst))
            .count()
    }

    /// Drops every client connection (the device went away).
    pub fn drop_all(&self) {
        for c in lock(&self.shared.conns)
            .iter()
            .chain(lock(&self.shared.event_conns).iter())
        {
            c.shut();
        }
    }

    /// Playback finished, or was stopped with the TV's remote.
    pub fn end_playback(&self, at_end: bool) {
        let tv = self.shared.o.variant == Variant::Tv;
        {
            let mut s = self.state();
            if at_end
                && !tv
                && let Some(media) = s.media.as_mut()
            {
                // Report the final position once more, as a real player does before it unloads.
                media.position = media.duration;
                media.rate = 0.0;
                s.end_after_poll = true;
                return;
            }
            s.phase = Phase::Idle;
        }
        if tv {
            let command = if at_end {
                Dict::new()
                    .with("type", "notification")
                    .with("name", "itemPlayedToEnd")
            } else {
                Dict::new()
                    .with("type", "playbackState")
                    .with("name", "stopped")
            };
            self.shared.send_command(&command);
        } else {
            self.shared.event("stopped");
        }
    }

    /// Sends a command to the sender on the AirPlay 2 event channel.
    pub fn send_command(&self, command: &Dict) {
        self.shared.send_command(command);
    }

    pub fn close(&self) {
        self.shared.stopped.store(true, Ordering::SeqCst);
        self.drop_all();
    }
}

impl Drop for Mock {
    fn drop(&mut self) {
        self.close();
    }
}

fn accept_loop(shared: &Arc<Shared>, listener: TcpListener, events: bool, secret: Option<Vec<u8>>) {
    while !shared.stopped.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _)) => {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_nodelay(true);
                let Ok(writer) = stream.try_clone() else {
                    continue;
                };
                let peer = Arc::new(Peer {
                    stream: writer,
                    cipher: Mutex::new(None),
                    closed: AtomicBool::new(false),
                    reverse: AtomicBool::new(false),
                });
                if events {
                    let secret = secret.clone().unwrap_or_default();
                    let out = hkdf(&secret, "Events-Salt", "Events-Write-Encryption-Key");
                    let inn = hkdf(&secret, "Events-Salt", "Events-Read-Encryption-Key");
                    *lock(&peer.cipher) =
                        Some(HapCipher::new(out.expect("key"), inn.expect("key")));
                    lock(&shared.event_conns).push(peer.clone());
                    let command = Dict::new()
                        .with("type", "updateInfo")
                        .with("value", Dict::new().with("name", "Mock TV"));
                    shared.send_command(&command);
                } else {
                    lock(&shared.conns).push(peer.clone());
                }
                let s = shared.clone();
                std::thread::spawn(move || read_loop(&s, stream, &peer, events));
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(_) => break,
        }
    }
}

fn read_loop(shared: &Arc<Shared>, mut stream: TcpStream, peer: &Arc<Peer>, events: bool) {
    let mut conn = ConnState::default();
    let mut buf = Vec::new();
    let mut chunk = vec![0u8; 65536];
    loop {
        let n = match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        let plain = {
            let mut cipher = lock(&peer.cipher);
            match cipher.as_mut() {
                Some(c) => match c.decrypt(&chunk[..n]) {
                    Ok(p) => p,
                    Err(_) => break,
                },
                None => chunk[..n].to_vec(),
            }
        };
        buf.extend_from_slice(&plain);
        for (first, headers, body) in messages(&mut buf) {
            if events {
                lock(&shared.state).log.push(format!("event-reply {first}"));
                continue;
            }
            let parts: Vec<&str> = first.split(' ').collect();
            if parts.len() != 3 || parts[1].starts_with(|c: char| c.is_ascii_digit()) {
                continue; // an answer to something we sent
            }
            let req = Req {
                method: parts[0].to_owned(),
                path: parts[1].to_owned(),
                protocol: parts[2].to_owned(),
                headers,
                body,
            };
            shared.handle(peer, &mut conn, &req);
        }
    }
    peer.closed.store(true, Ordering::SeqCst);
    peer.shut();
}

impl Shared {
    fn device_id(&self) -> String {
        self.o
            .device_id
            .clone()
            .unwrap_or_else(|| "AA:BB:CC:00:11:22".into())
    }

    fn txt(&self) -> BTreeMap<String, String> {
        let mut t = BTreeMap::new();
        let mut put = |k: &str, v: &str| {
            t.insert(k.to_owned(), v.to_owned());
        };
        put("deviceid", &self.device_id());
        match self.o.variant {
            Variant::Legacy => {
                put("features", "0x20F7");
                put("model", "Xbmc,1");
                put("srcvers", "101.28");
                if self.o.password.is_some() {
                    put("pw", "1");
                }
                if self.o.legacy_pin.is_some() {
                    put("flags", "0x200");
                }
            }
            Variant::Atv => {
                put("features", "0x4A7FDFD5,0x3C155FDE");
                put("model", "AppleTV6,2");
                put("srcvers", "770.8.1");
                let flags = if self.o.password.is_some() {
                    "0x80"
                } else if self.o.transient {
                    "0x4"
                } else {
                    "0x244"
                };
                put("flags", flags);
            }
            Variant::Tv => {
                // Video v2 only (bit 49), AirPlay 2 (38), photos.
                put("features", "0x40000002,0x20040");
                put("model", "OLED42C2");
                put("srcvers", "377.40.00");
                put("flags", "0x200");
            }
        }
        t
    }

    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    fn reply(&self, peer: &Peer, req: &Req, status: u16, body: &[u8], headers: &[(&str, String)]) {
        let mut h: Vec<(&str, String)> = headers.to_vec();
        if let Some(cseq) = req.headers.get("cseq") {
            h.push(("CSeq", cseq.clone()));
        }
        let text = if status == 200 { "OK" } else { "X" };
        peer.write(&serialize(
            &format!("{} {status} {text}", req.protocol),
            &h,
            body,
        ));
    }

    fn status(&self, peer: &Peer, req: &Req, status: u16) {
        self.reply(peer, req, status, &[], &[]);
    }

    fn bplist(&self, peer: &Peer, req: &Req, value: Dict) {
        let body = plist::encode(&Value::Dict(value));
        let ct = [(
            "Content-Type",
            "application/x-apple-binary-plist".to_owned(),
        )];
        self.reply(peer, req, 200, &body, &ct);
    }

    fn xml(&self, peer: &Peer, req: &Req, value: &Dict) {
        let ct = [("Content-Type", "text/x-apple-plist+xml".to_owned())];
        self.reply(peer, req, 200, &xml(value), &ct);
    }

    fn handle(self: &Arc<Self>, peer: &Arc<Peer>, conn: &mut ConnState, req: &Req) {
        self.state()
            .log
            .push(format!("{} {}", req.method, req.path));
        let path = req.path.split('?').next().unwrap_or_default().to_owned();
        if self.o.variant == Variant::Legacy {
            self.legacy(peer, conn, req, &path);
        } else {
            self.ap2(peer, conn, req, &path);
        }
    }

    // ---- legacy -----------------------------------------------------------------------------------

    fn digest_ok(&self, req: &Req) -> bool {
        let auth = req
            .headers
            .get("authorization")
            .cloned()
            .unwrap_or_default();
        let mut f = BTreeMap::new();
        let mut rest = auth.as_str();
        while let Some(eq) = rest.find("=\"") {
            let key = rest[..eq]
                .rsplit([' ', ','])
                .next()
                .unwrap_or_default()
                .to_owned();
            let after = &rest[eq + 2..];
            let Some(end) = after.find('"') else { break };
            f.insert(key, after[..end].to_owned());
            rest = &after[end + 1..];
        }
        let get = |k: &str| f.get(k).map_or("", String::as_str);
        if get("nonce") != self.nonce {
            return false;
        }
        let expected = Credentials {
            username: get("username"),
            password: self.o.password.as_deref().unwrap_or_default(),
            realm: "AirPlay",
            nonce: &self.nonce,
            method: &req.method,
            uri: get("uri"),
        }
        .response(false);
        get("response").eq_ignore_ascii_case(&expected)
    }

    fn legacy(self: &Arc<Self>, peer: &Arc<Peer>, conn: &mut ConnState, req: &Req, path: &str) {
        if self.o.password.is_some() && !self.digest_ok(req) {
            let challenge = format!(r#"Digest realm="AirPlay", nonce="{}""#, self.nonce);
            self.reply(peer, req, 401, &[], &[("WWW-Authenticate", challenge)]);
            return;
        }
        if self.o.legacy_pin.is_some() && !conn.verified && !path.starts_with("/pair-") {
            return self.status(peer, req, 403);
        }
        match (req.method.as_str(), path) {
            ("GET", "/info") if self.o.apple_tv3 => self.bplist(peer, req, apple_tv3_info(self)),
            ("GET", "/server-info") => {
                let info = Dict::new()
                    .with("deviceid", self.device_id())
                    .with("features", 0x20f7_i64)
                    .with("model", "Xbmc,1")
                    .with("protovers", "1.0")
                    .with("srcvers", "101.28");
                self.xml(peer, req, &info);
            }
            ("POST", "/pair-pin-start") => {
                self.state().pin_shown += 1;
                self.status(peer, req, 200);
            }
            ("POST", "/pair-setup-pin") => self.legacy_setup(peer, conn, req),
            ("POST", "/pair-verify") => self.legacy_verify(peer, conn, req),
            ("POST", "/reverse") => {
                peer.reverse.store(true, Ordering::SeqCst);
                let h = [
                    ("Upgrade", "PTTH/1.0".to_owned()),
                    ("Connection", "Upgrade".to_owned()),
                ];
                self.reply(peer, req, 101, &[], &h);
            }
            ("POST", "/play") => {
                if self.o.hang_play {
                    return;
                }
                if self.take_500() {
                    return self.status(peer, req, 500);
                }
                let text = req
                    .headers
                    .get("content-type")
                    .is_some_and(|c| c.contains("text/parameters"));
                let mut body = if text {
                    let params = plist::parse_text_parameters(&String::from_utf8_lossy(&req.body));
                    let mut d = Dict::new();
                    for (k, v) in params {
                        d.insert(k, v);
                    }
                    d
                } else {
                    plist::parse_dict(&req.body).unwrap_or_default()
                };
                let ua = req.headers.get("user-agent").cloned().unwrap_or_default();
                body.insert("userAgent", ua);
                self.state().plays.push(body);
                self.begin_loading();
                if self.o.play_delay_ms > 0 {
                    let (me, peer, delay) = (self.clone(), peer.clone(), self.o.play_delay_ms);
                    let req = Req {
                        method: req.method.clone(),
                        path: req.path.clone(),
                        protocol: req.protocol.clone(),
                        headers: req.headers.clone(),
                        body: Vec::new(),
                    };
                    std::thread::spawn(move || {
                        std::thread::sleep(Duration::from_millis(delay));
                        me.status(&peer, &req, 200);
                    });
                    return;
                }
                self.status(peer, req, 200);
            }
            ("GET", "/playback-info") => {
                let info = self.playback_info();
                self.xml(peer, req, &info);
            }
            ("POST", "/rate") => {
                if let Some(m) = self.state().media.as_mut() {
                    m.rate = query(&req.path, "value").unwrap_or(0.0);
                }
                self.status(peer, req, 200);
            }
            ("POST", "/scrub") => {
                if let Some(m) = self.state().media.as_mut() {
                    m.position = query(&req.path, "position").unwrap_or(0.0);
                }
                self.status(peer, req, 200);
            }
            ("POST", "/stop") => {
                {
                    let mut s = self.state();
                    s.phase = Phase::Idle;
                    s.media = None;
                }
                self.status(peer, req, 200);
                self.event("stopped");
            }
            ("PUT", "/photo") => {
                self.state().photos.push(req.body.clone());
                self.status(peer, req, 200);
            }
            ("POST", "/volume") => {
                self.state().volume = query(&req.path, "volume");
                self.status(peer, req, 200);
            }
            _ => self.status(peer, req, 404),
        }
    }

    fn take_500(&self) -> bool {
        let mut s = self.state();
        if s.fail500 > 0 {
            s.fail500 -= 1;
            return true;
        }
        false
    }

    fn legacy_setup(&self, peer: &Peer, conn: &mut ConnState, req: &Req) {
        let d = plist::parse_dict(&req.body).unwrap_or_default();
        if d.str("method") == Some("pin") {
            let pin = self.o.legacy_pin.clone().unwrap_or_default();
            let srp = Srp::start(true, d.str("user").unwrap_or_default(), &pin);
            let answer = Dict::new()
                .with("pk", pad(&srp.big_b, 256))
                .with("salt", srp.salt.to_vec());
            conn.srp = Some(srp);
            return self.bplist(peer, req, answer);
        }
        if let (Some(pk), Some(proof), Some(srp)) =
            (d.data("pk"), d.data("proof"), conn.srp.as_mut())
        {
            return match srp.finish(pk, proof) {
                Some(m2) => self.bplist(peer, req, Dict::new().with("proof", m2)),
                None => self.status(peer, req, 470),
            };
        }
        let key = conn.srp.as_ref().and_then(|s| s.key.clone());
        if let (Some(epk), Some(tag), Some(key)) = (d.data("epk"), d.data("authTag"), key) {
            // AES-GCM decryption: the key stream of the same key and IV, then the tag of the plain.
            let stream = setup_seal(&key, &[0; 32]).expect("seal").encrypted;
            let plain: Vec<u8> = epk.iter().zip(stream).map(|(a, b)| a ^ b).collect();
            let Ok(plain32) = <[u8; 32]>::try_from(plain.as_slice()) else {
                return self.status(peer, req, 470);
            };
            if setup_seal(&key, &plain32).expect("seal").tag != tag {
                return self.status(peer, req, 470);
            }
            self.state().legacy_paired = Some(plain);
            let answer = Dict::new()
                .with("epk", random::<32>().to_vec())
                .with("authTag", random::<16>().to_vec());
            return self.bplist(peer, req, answer);
        }
        self.status(peer, req, 400);
    }

    fn legacy_verify(&self, peer: &Peer, conn: &mut ConnState, req: &Req) {
        let b = &req.body;
        if b.len() == 68 && b[0] == 1 {
            let verify_pub = b[4..36].to_vec();
            let auth_pub = b[36..68].to_vec();
            let private = random::<32>();
            let atv_pub = x25519_public_key(&private).expect("key");
            let shared = x25519(&private, &verify_pub).expect("x25519");
            let mut ctr = AesCtr::new(
                &derive16("Pair-Verify-AES-Key", &shared),
                &derive16("Pair-Verify-AES-IV", &shared),
            )
            .expect("ctr");
            let signed = ed25519_sign(&self.server_ltsk, &[&atv_pub[..], &verify_pub].concat());
            let atv_data = ctr.encrypt(&signed.expect("sign")).expect("ctr");
            conn.legacy_verify = Some(LegacyVerify {
                auth_pub,
                shared,
                atv_pub,
                verify_pub,
            });
            let ct = [("Content-Type", "application/octet-stream".to_owned())];
            return self.reply(peer, req, 200, &[&atv_pub[..], &atv_data].concat(), &ct);
        }
        if let Some(v) = conn.legacy_verify.as_ref()
            && b.len() == 68
            && b[0] == 0
        {
            let mut ctr = AesCtr::new(
                &derive16("Pair-Verify-AES-Key", &v.shared),
                &derive16("Pair-Verify-AES-IV", &v.shared),
            )
            .expect("ctr");
            ctr.encrypt(&[0; 64]).expect("ctr");
            let sig = ctr.encrypt(&b[4..]).expect("ctr");
            let known = self.state().legacy_paired.as_ref() == Some(&v.auth_pub);
            let signed = [&v.verify_pub[..], &v.atv_pub].concat();
            if known && ed25519_verify(&v.auth_pub, &signed, &sig) {
                conn.verified = true;
                return self.status(peer, req, 200);
            }
        }
        self.status(peer, req, 470);
    }

    // ---- AirPlay 2 --------------------------------------------------------------------------------

    fn ap2(self: &Arc<Self>, peer: &Arc<Peer>, conn: &mut ConnState, req: &Req, path: &str) {
        let key = (req.method.as_str(), path);
        match key {
            ("GET", "/info") => {
                let txt = self.txt();
                let parse =
                    |s: &str| i128::from_str_radix(s.trim_start_matches("0x"), 16).unwrap_or(0);
                let f: Vec<&str> = txt["features"].split(',').collect();
                let features = (parse(f.get(1).copied().unwrap_or("0x0")) << 32) | parse(f[0]);
                let info = Dict::new()
                    .with("features", Value::Integer(features))
                    .with("statusFlags", Value::Integer(parse(&txt["flags"])))
                    .with("deviceID", self.device_id())
                    .with("model", txt["model"].as_str())
                    .with("name", "Mock TV")
                    .with("pk", ed_public(&self.server_ltsk).to_vec());
                return self.bplist(peer, req, info);
            }
            ("POST", "/pair-pin-start") => {
                self.state().pin_shown += 1;
                return self.status(peer, req, 200);
            }
            ("POST", "/pair-setup") => return self.hap_setup(peer, conn, req),
            ("POST", "/pair-verify") => return self.hap_verify(peer, conn, req),
            _ => {}
        }
        if lock(&peer.cipher).is_none() {
            return self.status(peer, req, 470);
        }
        let tv = self.o.variant == Variant::Tv;
        match key {
            ("SETUP", _) => {
                let body = plist::parse_dict(&req.body).unwrap_or_default();
                let streams = matches!(body.get("streams"), Some(Value::Array(_)));
                self.state().setups.push(body);
                if streams {
                    let stream = Dict::new().with("streamID", 7_i64).with("type", 130_i64);
                    let answer = Dict::new().with("streams", vec![Value::Dict(stream)]);
                    return self.bplist(peer, req, answer);
                }
                let port = self.open_event_server(conn.secret.clone());
                let answer = Dict::new()
                    .with("eventPort", i64::from(port))
                    .with("timingPort", 0_i64);
                self.bplist(peer, req, answer);
            }
            ("RECORD", _) | ("POST", "/feedback") => self.status(peer, req, 200),
            ("POST", "/play") => {
                if tv {
                    return self.status(peer, req, 404);
                }
                if self.take_500() {
                    return self.status(peer, req, 500);
                }
                let mut body = plist::parse_dict(&req.body).unwrap_or_default();
                body.insert("protocol", req.protocol.as_str());
                self.state().plays.push(body);
                self.begin_loading();
                self.status(peer, req, 200);
            }
            ("GET", "/playback-info") => {
                if tv {
                    return self.status(peer, req, 404);
                }
                let info = self.playback_info();
                self.bplist(peer, req, info);
            }
            ("PUT", "/setProperty") => {
                if tv {
                    return self.status(peer, req, 501);
                }
                self.bplist(peer, req, Dict::new().with("errorCode", 0_i64));
            }
            ("POST", "/rate") => {
                if let Some(m) = self.state().media.as_mut() {
                    m.rate = query(&req.path, "value").unwrap_or(0.0);
                }
                self.status(peer, req, 200);
            }
            ("POST", "/scrub") => {
                if let Some(m) = self.state().media.as_mut() {
                    m.position = query(&req.path, "position").unwrap_or(0.0);
                }
                self.status(peer, req, 200);
            }
            ("PUT", "/photo") => {
                self.state().photos.push(req.body.clone());
                self.status(peer, req, 200);
            }
            ("POST", "/command") => {
                if req.headers.get("x-apple-streamid").map(String::as_str) != Some("7") {
                    return self.status(peer, req, 400);
                }
                let inner = plist::parse_dict(&req.body)
                    .and_then(|o| {
                        o.dict("params")
                            .and_then(|p| p.data("data"))
                            .map(<[u8]>::to_vec)
                    })
                    .and_then(|d| plist::parse_dict(&d));
                let Some(inner) = inner else {
                    return self.status(peer, req, 400);
                };
                self.state().commands.push(inner.clone());
                self.status(peer, req, 200);
                match inner.str("type") {
                    Some("insertPlayQueueItem") => self.begin_loading(),
                    Some("setRate") => {
                        let rate = inner.num("rate").unwrap_or(0.0);
                        let position = {
                            let mut s = self.state();
                            if s.phase == Phase::Loading {
                                s.media = Some(Media {
                                    duration: 100.0,
                                    position: 0.0,
                                    rate: 1.0,
                                });
                            }
                            s.phase = Phase::Playing;
                            let media = s.media.get_or_insert(Media {
                                duration: 100.0,
                                position: 0.0,
                                rate: 1.0,
                            });
                            media.rate = rate;
                            media.position
                        };
                        let name = if rate == 0.0 { "paused" } else { "playing" };
                        let params = Dict::new()
                            .with("position", Value::Real(position))
                            .with("duration", 100_i64);
                        let command = Dict::new()
                            .with("type", "playbackState")
                            .with("name", name)
                            .with("params", params);
                        self.send_command(&command);
                    }
                    _ => {}
                }
            }
            _ => self.status(peer, req, 404),
        }
    }

    fn send_tlv(&self, peer: &Peer, req: &Req, items: &[(u8, &[u8])]) {
        let ct = [("Content-Type", "application/octet-stream".to_owned())];
        self.reply(peer, req, 200, &tlv8::encode(items), &ct);
    }

    fn hap_setup(&self, peer: &Peer, conn: &mut ConnState, req: &Req) {
        let tlv = tlv8::decode(&req.body).unwrap_or_default();
        let state = tlv.get(&kind::STATE).and_then(|s| s.first().copied());
        let transient = req.headers.get("x-apple-hkp").map(String::as_str) == Some("4");
        match state {
            Some(1) => {
                if transient && !self.o.transient {
                    return self.status(peer, req, 470);
                }
                conn.hkp = if transient { "4" } else { "3" };
                let code = if transient {
                    "3939".to_owned()
                } else {
                    self.o
                        .password
                        .clone()
                        .or_else(|| self.o.pin.clone())
                        .unwrap_or_default()
                };
                let srp = Srp::start(false, "Pair-Setup", &code);
                let public = srp.public();
                let salt = srp.salt;
                conn.srp = Some(srp);
                self.send_tlv(
                    peer,
                    req,
                    &[
                        (kind::STATE, &[2]),
                        (kind::SALT, &salt),
                        (kind::PUBLIC_KEY, &public),
                    ],
                );
            }
            Some(3) if conn.srp.is_some() => {
                let empty = Vec::new();
                let a = tlv.get(&kind::PUBLIC_KEY).unwrap_or(&empty);
                let m1 = tlv.get(&kind::PROOF).unwrap_or(&empty);
                let Some(srp) = conn.srp.as_mut() else { return };
                let Some(m2) = srp.finish(a, m1) else {
                    return self.send_tlv(peer, req, &[(kind::STATE, &[4]), (kind::ERROR, &[2])]);
                };
                self.send_tlv(peer, req, &[(kind::STATE, &[4]), (kind::PROOF, &m2)]);
                if conn.hkp == "4" {
                    let key = srp.key.clone().unwrap_or_default();
                    self.encrypt(peer, conn, &key);
                }
            }
            Some(5) => {
                let Some(k) = conn.srp.as_ref().and_then(|s| s.key.clone()) else {
                    return self.status(peer, req, 400);
                };
                let key =
                    hkdf(&k, "Pair-Setup-Encrypt-Salt", "Pair-Setup-Encrypt-Info").expect("hkdf");
                let empty = Vec::new();
                let sealed = tlv.get(&kind::ENCRYPTED_DATA).unwrap_or(&empty);
                let Ok(opened) = open(&key, named_nonce(b"PS-Msg05"), sealed, b"") else {
                    return self.send_tlv(peer, req, &[(kind::STATE, &[6]), (kind::ERROR, &[2])]);
                };
                let sub = tlv8::decode(&opened).unwrap_or_default();
                let get = |k: u8| sub.get(&k).cloned().unwrap_or_default();
                let (id, ltpk, sig) = (
                    get(kind::IDENTIFIER),
                    get(kind::PUBLIC_KEY),
                    get(kind::SIGNATURE),
                );
                let device_x = hkdf(
                    &k,
                    "Pair-Setup-Controller-Sign-Salt",
                    "Pair-Setup-Controller-Sign-Info",
                )
                .expect("hkdf");
                if !ed25519_verify(&ltpk, &[&device_x[..], &id, &ltpk].concat(), &sig) {
                    return self.send_tlv(peer, req, &[(kind::STATE, &[6]), (kind::ERROR, &[2])]);
                }
                self.state()
                    .paired
                    .insert(String::from_utf8_lossy(&id).into_owned(), ltpk);
                let acc_x = hkdf(
                    &k,
                    "Pair-Setup-Accessory-Sign-Salt",
                    "Pair-Setup-Accessory-Sign-Info",
                )
                .expect("hkdf");
                let server_id = b"11:22:33:44:55:66";
                let server_ltpk = ed_public(&self.server_ltsk);
                let signed = [&acc_x[..], server_id, &server_ltpk].concat();
                let signature = ed25519_sign(&self.server_ltsk, &signed).expect("sign");
                let inner = tlv8::encode(&[
                    (kind::IDENTIFIER, server_id),
                    (kind::PUBLIC_KEY, &server_ltpk),
                    (kind::SIGNATURE, &signature),
                ]);
                let sealed = seal(&key, named_nonce(b"PS-Msg06"), &inner, b"").expect("seal");
                self.send_tlv(
                    peer,
                    req,
                    &[(kind::STATE, &[6]), (kind::ENCRYPTED_DATA, &sealed)],
                );
            }
            _ => self.status(peer, req, 400),
        }
    }

    fn hap_verify(&self, peer: &Peer, conn: &mut ConnState, req: &Req) {
        let tlv = tlv8::decode(&req.body).unwrap_or_default();
        let state = tlv.get(&kind::STATE).and_then(|s| s.first().copied());
        let server_id = b"11:22:33:44:55:66";
        match state {
            Some(1) => {
                let client_e_pub = tlv.get(&kind::PUBLIC_KEY).cloned().unwrap_or_default();
                let e_priv = random::<32>();
                let e_pub = x25519_public_key(&e_priv).expect("key");
                let Ok(shared) = x25519(&e_priv, &client_e_pub) else {
                    return self.status(peer, req, 400);
                };
                let key = hkdf(
                    &shared,
                    "Pair-Verify-Encrypt-Salt",
                    "Pair-Verify-Encrypt-Info",
                )
                .expect("hkdf");
                let signed = [&e_pub[..], server_id, &client_e_pub].concat();
                let sig = ed25519_sign(&self.server_ltsk, &signed).expect("sign");
                let inner = tlv8::encode(&[(kind::IDENTIFIER, server_id), (kind::SIGNATURE, &sig)]);
                let enc = seal(&key, named_nonce(b"PV-Msg02"), &inner, b"").expect("seal");
                conn.verify = Some(HapVerify {
                    e_pub,
                    client_e_pub,
                    shared,
                });
                self.send_tlv(
                    peer,
                    req,
                    &[
                        (kind::STATE, &[2]),
                        (kind::PUBLIC_KEY, &e_pub),
                        (kind::ENCRYPTED_DATA, &enc),
                    ],
                );
            }
            Some(3) if conn.verify.is_some() => {
                let Some(v) = conn.verify.as_ref() else {
                    return;
                };
                let key = hkdf(
                    &v.shared,
                    "Pair-Verify-Encrypt-Salt",
                    "Pair-Verify-Encrypt-Info",
                )
                .expect("hkdf");
                let empty = Vec::new();
                let sealed = tlv.get(&kind::ENCRYPTED_DATA).unwrap_or(&empty);
                let sub = open(&key, named_nonce(b"PV-Msg03"), sealed, b"")
                    .ok()
                    .and_then(|o| tlv8::decode(&o).ok())
                    .unwrap_or_default();
                let id = sub.get(&kind::IDENTIFIER).cloned().unwrap_or_default();
                let sig = sub.get(&kind::SIGNATURE).cloned().unwrap_or_default();
                let ltpk = self
                    .state()
                    .paired
                    .get(&*String::from_utf8_lossy(&id))
                    .cloned();
                let signed = [&v.client_e_pub[..], &id, &v.e_pub].concat();
                if !ltpk.is_some_and(|ltpk| ed25519_verify(&ltpk, &signed, &sig)) {
                    return self.send_tlv(peer, req, &[(kind::STATE, &[4]), (kind::ERROR, &[2])]);
                }
                let shared = v.shared;
                self.send_tlv(peer, req, &[(kind::STATE, &[4])]);
                self.encrypt(peer, conn, &shared);
            }
            _ => self.status(peer, req, 400),
        }
    }

    /// Server side of the control channel: reads with Control-Write, writes with Control-Read.
    fn encrypt(&self, peer: &Peer, conn: &mut ConnState, secret: &[u8]) {
        let out = hkdf(secret, "Control-Salt", "Control-Read-Encryption-Key").expect("hkdf");
        let inn = hkdf(secret, "Control-Salt", "Control-Write-Encryption-Key").expect("hkdf");
        *lock(&peer.cipher) = Some(HapCipher::new(out, inn));
        conn.secret = Some(secret.to_vec());
    }

    fn open_event_server(self: &Arc<Self>, secret: Option<Vec<u8>>) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.set_nonblocking(true).expect("nonblocking");
        let port = listener.local_addr().expect("address").port();
        let me = self.clone();
        self.events_opened.store(true, Ordering::SeqCst);
        std::thread::spawn(move || accept_loop(&me, listener, true, secret));
        port
    }

    fn send_command(&self, command: &Dict) {
        let inner = plist::encode(&Value::Dict(command.clone()));
        let body = plist::encode(&Value::Dict(
            Dict::new().with("params", Dict::new().with("data", inner)),
        ));
        // The sender connects to the event port while it goes on with its requests; a command
        // sent before the connection is accepted would be lost.
        let open = || {
            lock(&self.event_conns)
                .iter()
                .any(|c| !c.closed.load(Ordering::SeqCst))
        };
        for _ in 0..200 {
            if open() || !self.events_opened.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let conns: Vec<Arc<Peer>> = lock(&self.event_conns).clone();
        for c in conns.iter().filter(|c| !c.closed.load(Ordering::SeqCst)) {
            let cseq = {
                let mut s = self.state();
                s.cseq += 1;
                s.cseq
            };
            let h = [
                ("CSeq", cseq.to_string()),
                (
                    "Content-Type",
                    "application/x-apple-binary-plist".to_owned(),
                ),
            ];
            c.write(&serialize("POST /command RTSP/1.0", &h, &body));
        }
    }

    // ---- shared playback simulation ---------------------------------------------------------------

    fn begin_loading(&self) {
        let mut s = self.state();
        s.phase = Phase::Loading;
        s.media = None;
        s.loading_left = self.o.loading_polls.unwrap_or(1);
    }

    fn playback_info(self: &Arc<Self>) -> Dict {
        let mut guard = self.state();
        let s = &mut *guard;
        if s.phase == Phase::Loading {
            if s.loading_left > 0 {
                s.loading_left -= 1;
                return Dict::new().with("readyToPlay", false);
            }
            s.phase = Phase::Playing;
            s.media = Some(Media {
                duration: 100.0,
                position: 0.0,
                rate: 1.0,
            });
        }
        let playing = s.phase == Phase::Playing;
        let Some(media) = s.media.as_mut().filter(|_| playing) else {
            return Dict::new();
        };
        if s.end_after_poll {
            let m = *media;
            s.end_after_poll = false;
            let me = self.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(5));
                me.state().phase = Phase::Idle;
                me.event("stopped");
            });
            return Dict::new()
                .with("duration", Value::Real(m.duration))
                .with("position", Value::Real(m.position))
                .with("rate", Value::Real(0.0))
                .with("readyToPlay", true);
        }
        media.position = (media.position + media.rate * 0.5).min(media.duration);
        Dict::new()
            .with("duration", Value::Real(media.duration))
            .with("position", Value::Real(media.position))
            .with("rate", Value::Real(media.rate))
            .with("readyToPlay", true)
            .with("playbackLikelyToKeepUp", true)
    }

    /// Legacy reverse-channel event.
    fn event(&self, state: &str) {
        let body = format!(
            r#"<?xml version="1.0"?><plist version="1.0"><dict><key>category</key><string>video</string><key>sessionID</key><integer>3</integer><key>state</key><string>{state}</string></dict></plist>"#
        );
        let conns: Vec<Arc<Peer>> = lock(&self.conns).clone();
        for c in conns.iter().filter(|c| c.reverse.load(Ordering::SeqCst)) {
            let h = [
                ("Content-Type", "text/x-apple-plist+xml".to_owned()),
                ("X-Apple-Session-ID", "x".to_owned()),
            ];
            c.write(&serialize("POST /event HTTP/1.1", &h, body.as_bytes()));
        }
    }
}

/// `GET /info` of an Apple TV 3 (AppleTV3,2, software 220.68), as captured from one: a binary
/// plist with the features as a 32-bit integer, nested arrays and reals.
fn apple_tv3_info(shared: &Shared) -> Dict {
    let display = Dict::new()
        .with("width", 1920_i64)
        .with("height", 1080_i64)
        .with("widthPixels", 1920_i64)
        .with("heightPixels", 1080_i64)
        .with("refreshRate", Value::Real(1.0 / 60.0))
        .with("rotation", false)
        .with("overscanned", true)
        .with("uuid", "e0ff8a27-6738-3d56-8a16-cc53aacee925");
    let audio = Dict::new()
        .with("type", 100_i64)
        .with("audioInputFormats", 0x03ff_fffc_i64)
        .with("audioOutputFormats", 0x03ff_fffc_i64);
    Dict::new()
        .with("audioFormats", vec![Value::Dict(audio)])
        .with(
            "audioLatencies",
            vec![Value::Dict(
                Dict::new()
                    .with("type", 100_i64)
                    .with("audioType", "default")
                    .with("inputLatencyMicros", 0_i64)
                    .with("outputLatencyMicros", 400_000_i64),
            )],
        )
        .with("deviceID", shared.device_id())
        .with("displays", vec![Value::Dict(display)])
        .with("features", 0x5A7F_FFF7_i64)
        .with("keepAliveLowPower", 1_i64)
        .with("keepAliveSendStatsAsBody", 1_i64)
        .with("macAddress", shared.device_id())
        .with("model", "AppleTV3,2")
        .with("name", "Apple TV")
        .with("pi", "b08f5a79-db29-4384-b456-a4784d9e6055")
        .with("pk", ed_public(&shared.server_ltsk).to_vec())
        .with("sourceVersion", "220.68")
        .with("statusFlags", 0x44_i64)
        .with("vv", 2_i64)
}
