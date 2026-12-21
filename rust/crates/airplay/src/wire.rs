//! One AirPlay TCP connection. It carries HTTP/1.1 and RTSP/1.0 messages alike, optionally inside
//! the HomeKit encrypted framing, and answers requests the receiver sends on it (the reverse event
//! channel, the AirPlay 2 event channel).
//!
//! A task of its own owns the socket and writes every message, so a caller that gives up only
//! loses its answer, never half a message. Requests go out strictly one at a time; one that times
//! out takes the connection down, since the stream would no longer line up.

use farscreen_core::{Lease, Result, spawn_scoped};
use farscreen_crypto::chacha::HapCipher;
use farscreen_crypto::digest::{Challenge, Credentials};
use farscreen_model::{ErrorCode, FarscreenError};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::rc::Rc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;

const MAX_HEAD: usize = 64 * 1024;
const MAX_BODY: usize = 8 * 1024 * 1024;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

/// A message the far end sent: an answer or a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireResponse {
    pub protocol: String,
    pub status: u16,
    /// Names in lower case.
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

/// A request the receiver sent us.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireRequest {
    pub method: String,
    pub uri: String,
    pub protocol: String,
    /// Names in lower case.
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

/// Our answer to a [`WireRequest`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WireReply {
    /// 200 when not given.
    pub status: Option<u16>,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// What a request carries besides method and URI.
#[derive(Debug, Clone, Default)]
pub struct RequestOptions {
    pub rtsp: bool,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub timeout: Option<Duration>,
    /// Do not answer a 401 with Digest credentials (pairing requests).
    pub no_digest: bool,
}

impl RequestOptions {
    /// HTTP/1.1 with these headers.
    pub fn http(headers: &[(&str, &str)]) -> Self {
        Self {
            headers: headers
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
            ..Self::default()
        }
    }

    /// RTSP/1.0 with these headers.
    pub fn rtsp(headers: &[(&str, &str)]) -> Self {
        Self {
            rtsp: true,
            ..Self::http(headers)
        }
    }

    /// With a body.
    pub fn body(mut self, body: Vec<u8>) -> Self {
        self.body = body;
        self
    }

    /// With a limit for the answer.
    pub fn timeout(mut self, limit: Duration) -> Self {
        self.timeout = Some(limit);
        self
    }

    /// Without Digest.
    pub fn no_digest(mut self) -> Self {
        self.no_digest = true;
        self
    }
}

/// Answers requests that the receiver sends on a connection.
pub type RequestHandler = Rc<dyn Fn(&WireRequest) -> WireReply>;

enum Command {
    Request {
        bytes: Vec<u8>,
        expect_cseq: Option<String>,
        timeout: Duration,
        reply: oneshot::Sender<Result<WireResponse>>,
    },
    Encrypt([u8; 32], [u8; 32]),
    Close,
}

struct Shared {
    name: String,
    /// The reason once closed.
    closed: watch::Sender<Option<String>>,
    on_request: RefCell<Option<RequestHandler>>,
}

impl Shared {
    fn close(&self, reason: &str) {
        self.closed.send_if_modified(|current| {
            if current.is_some() {
                return false;
            }
            *current = Some(reason.to_owned());
            true
        });
    }

    fn closed_error(&self) -> FarscreenError {
        let name = &self.name;
        FarscreenError::new(
            ErrorCode::Closed,
            format!("The connection to {name} was closed."),
        )
    }
}

/// An open connection. Dropping it closes the socket.
pub struct Wire {
    shared: Rc<Shared>,
    commands: mpsc::UnboundedSender<Command>,
    /// One exchange (with its Digest retry) at a time.
    exchange: tokio::sync::Mutex<()>,
    cseq: Cell<u32>,
    password: RefCell<Option<String>>,
    challenge: RefCell<Option<Challenge>>,
    rtsp_headers: RefCell<Vec<(String, String)>>,
    local: SocketAddr,
    remote: SocketAddr,
    encrypted: Cell<bool>,
    _task: Lease,
}

impl Wire {
    /// Opens a TCP connection. `host` is an IP literal. Fails with `Unreachable`.
    pub async fn connect(host: &str, port: u16, name: &str, limit: Duration) -> Result<Rc<Self>> {
        let unreachable = |text: String| FarscreenError::new(ErrorCode::Unreachable, text);
        let ip: IpAddr = host
            .parse()
            .map_err(|_| unreachable(format!("{name} could not be reached.")))?;
        let stream = match tokio::time::timeout(limit, TcpStream::connect((ip, port))).await {
            Ok(Ok(stream)) => stream,
            Ok(Err(error)) => {
                return Err(unreachable(format!("{name} could not be reached.")).with_source(error));
            }
            Err(_) => return Err(unreachable(format!("{name} did not answer."))),
        };
        Ok(Self::from_stream(stream, name))
    }

    /// Takes over a connected socket.
    pub fn from_stream(stream: TcpStream, name: &str) -> Rc<Self> {
        let _ = stream.set_nodelay(true);
        let keep_alive = socket2::TcpKeepalive::new().with_time(Duration::from_secs(15));
        let _ = socket2::SockRef::from(&stream).set_tcp_keepalive(&keep_alive);
        let unknown = SocketAddr::from(([0, 0, 0, 0], 0));
        let local = stream.local_addr().unwrap_or(unknown);
        let remote = stream.peer_addr().unwrap_or(unknown);
        let shared = Rc::new(Shared {
            name: name.to_owned(),
            closed: watch::Sender::new(None),
            on_request: RefCell::new(None),
        });
        let (commands, inbox) = mpsc::unbounded_channel();
        let task = spawn_scoped("airplay connection", {
            let shared = shared.clone();
            async move {
                let reason = run(stream, inbox, &shared).await;
                shared.close(&reason);
                Ok(())
            }
        });
        Rc::new(Self {
            shared,
            commands,
            exchange: tokio::sync::Mutex::new(()),
            cseq: Cell::new(0),
            password: RefCell::new(None),
            challenge: RefCell::new(None),
            rtsp_headers: RefCell::new(Vec::new()),
            local,
            remote,
            encrypted: Cell::new(false),
            _task: task,
        })
    }

    /// The receiver's name, for messages.
    pub fn name(&self) -> &str {
        &self.shared.name
    }

    /// Password for HTTP Digest challenges; `None` reports `AuthRequired`.
    pub fn set_password(&self, password: Option<String>) {
        *self.password.borrow_mut() = password;
    }

    /// Headers added to every RTSP request after the CSeq.
    pub fn set_rtsp_headers(&self, headers: Vec<(String, String)>) {
        *self.rtsp_headers.borrow_mut() = headers;
    }

    /// Answers requests the far end sends on this connection.
    pub fn set_on_request(&self, handler: RequestHandler) {
        *self.shared.on_request.borrow_mut() = Some(handler);
    }

    /// Our end of the connection.
    pub fn local_address(&self) -> IpAddr {
        self.local.ip()
    }

    /// The receiver's end.
    pub fn remote_address(&self) -> IpAddr {
        self.remote.ip()
    }

    /// Whether the connection is down.
    pub fn is_closed(&self) -> bool {
        self.shared.closed.borrow().is_some()
    }

    /// Resolves with the reason once the connection is down.
    pub fn closed(&self) -> impl std::future::Future<Output = String> + 'static {
        let mut watch = self.shared.closed.subscribe();
        async move {
            match watch.wait_for(Option::is_some).await {
                Ok(reason) => reason.clone().unwrap_or_default(),
                Err(_) => "closed".to_owned(),
            }
        }
    }

    /// Idempotent.
    pub fn close(&self, reason: &str) {
        self.shared.close(reason);
        let _ = self.commands.send(Command::Close);
    }

    /// Switches to the HomeKit framing. Call between two messages.
    pub fn enable_encryption(&self, out_key: [u8; 32], in_key: [u8; 32]) {
        self.encrypted.set(true);
        let _ = self.commands.send(Command::Encrypt(out_key, in_key));
    }

    /// Whether the framing is on.
    pub fn is_encrypted(&self) -> bool {
        self.encrypted.get()
    }

    /// Sends a request and returns the answer, whatever its status. Waits behind earlier ones.
    pub async fn request(
        &self,
        method: &str,
        uri: &str,
        options: RequestOptions,
    ) -> Result<WireResponse> {
        let _turn = self.exchange.lock().await;
        let response = self
            .once(
                method,
                uri,
                &options,
                self.authorization(method, uri, &options),
            )
            .await?;
        if response.status != 401 || options.no_digest {
            return Ok(response);
        }
        let header = response
            .headers
            .get("www-authenticate")
            .map_or("", String::as_str);
        let Some(challenge) = Challenge::parse(header) else {
            return Ok(response);
        };
        let name = self.name();
        if self.password.borrow().is_none() {
            let text = format!("{name} asks for a password.");
            return Err(FarscreenError::new(ErrorCode::AuthRequired, text));
        }
        let refused = || {
            let text = format!("{name} did not accept the password.");
            FarscreenError::new(ErrorCode::AuthFailed, text)
        };
        let retried = self
            .challenge
            .borrow()
            .as_ref()
            .is_some_and(|c| c.nonce == challenge.nonce);
        *self.challenge.borrow_mut() = Some(challenge);
        if retried {
            return Err(refused());
        }
        let response = self
            .once(
                method,
                uri,
                &options,
                self.authorization(method, uri, &options),
            )
            .await?;
        if response.status == 401 {
            return Err(refused());
        }
        Ok(response)
    }

    fn authorization(&self, method: &str, uri: &str, options: &RequestOptions) -> Option<String> {
        if options.no_digest {
            return None;
        }
        let challenge = self.challenge.borrow();
        let challenge = challenge.as_ref()?;
        let password = self.password.borrow();
        let credentials = Credentials {
            username: "AirPlay",
            password: password.as_deref()?,
            realm: challenge.realm.as_deref().unwrap_or("AirPlay"),
            nonce: &challenge.nonce,
            method,
            uri,
        };
        Some(credentials.header(false))
    }

    async fn once(
        &self,
        method: &str,
        uri: &str,
        options: &RequestOptions,
        authorization: Option<String>,
    ) -> Result<WireResponse> {
        if self.is_closed() {
            return Err(self.shared.closed_error());
        }
        let protocol = if options.rtsp { "RTSP/1.0" } else { "HTTP/1.1" };
        let mut headers: Vec<(String, String)> = Vec::new();
        let mut set = |name: &str, value: String| match headers.iter_mut().find(|(k, _)| k == name)
        {
            Some(entry) => entry.1 = value,
            None => headers.push((name.to_owned(), value)),
        };
        let mut expect_cseq = None;
        if options.rtsp {
            let cseq = self.cseq.get();
            self.cseq.set(cseq.wrapping_add(1));
            set("CSeq", cseq.to_string());
            expect_cseq = Some(cseq.to_string());
            for (k, v) in self.rtsp_headers.borrow().iter() {
                set(k, v.clone());
            }
        }
        for (k, v) in &options.headers {
            set(k, v.clone());
        }
        if let Some(authorization) = authorization {
            set("Authorization", authorization);
        }
        // Old receivers want Content-Length: 0 on HTTP requests without a body; RTSP peers do not.
        let post = method == "POST" || method == "PUT";
        if !options.body.is_empty() || (!options.rtsp && post) {
            set("Content-Length", options.body.len().to_string());
        }
        let mut bytes = format!("{method} {uri} {protocol}\r\n").into_bytes();
        for (k, v) in &headers {
            bytes.extend_from_slice(format!("{k}: {v}\r\n").as_bytes());
        }
        bytes.extend_from_slice(b"\r\n");
        bytes.extend_from_slice(&options.body);
        let (reply, answer) = oneshot::channel();
        let command = Command::Request {
            bytes,
            expect_cseq,
            timeout: options.timeout.unwrap_or(DEFAULT_TIMEOUT),
            reply,
        };
        if self.commands.send(command).is_err() {
            return Err(self.shared.closed_error());
        }
        answer
            .await
            .unwrap_or_else(|_| Err(self.shared.closed_error()))
    }
}

impl Drop for Wire {
    fn drop(&mut self) {
        self.shared.close("closed");
    }
}

struct Queued {
    bytes: Vec<u8>,
    expect_cseq: Option<String>,
    timeout: Duration,
    reply: oneshot::Sender<Result<WireResponse>>,
}

struct Pending {
    expect_cseq: Option<String>,
    deadline: Instant,
    reply: oneshot::Sender<Result<WireResponse>>,
}

/// One message read from the buffer.
enum Message {
    Response(WireResponse),
    Request(WireRequest),
}

/// The life of the socket. Returns why it ended.
async fn run(
    mut stream: TcpStream,
    mut inbox: mpsc::UnboundedReceiver<Command>,
    shared: &Shared,
) -> String {
    let name = shared.name.clone();
    let mut cipher: Option<HapCipher> = None;
    let mut buffer: Vec<u8> = Vec::new();
    let mut queue: VecDeque<Queued> = VecDeque::new();
    let mut pending: Option<Pending> = None;
    let mut read = vec![0u8; 16 * 1024];
    let reason = 'life: loop {
        // Send the next request when nothing is in flight.
        if pending.is_none()
            && let Some(next) = queue.pop_front()
        {
            // The time runs from when it is sent, writing included: a receiver that stops reading
            // must not hold the connection. Waiting in the queue does not count.
            let deadline = Instant::now() + next.timeout;
            if let Err(error) = write(&mut stream, cipher.as_mut(), &next.bytes, deadline).await {
                let _ = next.reply.send(Err(error.for_request(shared)));
                break 'life error.reason();
            }
            pending = Some(Pending {
                expect_cseq: next.expect_cseq,
                deadline,
                reply: next.reply,
            });
            continue;
        }
        let deadline = pending.as_ref().map(|p| p.deadline);
        tokio::select! {
            biased;
            command = inbox.recv() => match command {
                None | Some(Command::Close) => break 'life "closed".to_owned(),
                Some(Command::Encrypt(out_key, in_key)) => {
                    let mut fresh = HapCipher::new(out_key, in_key);
                    // Bytes that came after the last plain message are already encrypted.
                    let raw = std::mem::take(&mut buffer);
                    match fresh.decrypt(&raw) {
                        Ok(plain) => buffer = plain,
                        Err(_) => break 'life "decryption failed".to_owned(),
                    }
                    cipher = Some(fresh);
                }
                Some(Command::Request { bytes, expect_cseq, timeout, reply }) => {
                    queue.push_back(Queued { bytes, expect_cseq, timeout, reply });
                    continue;
                }
            },
            _ = sleep_until(deadline), if deadline.is_some() => {
                if let Some(p) = pending.take() {
                    let text = format!("{name} did not answer in time.");
                    let _ = p.reply.send(Err(FarscreenError::new(ErrorCode::Unreachable, text)));
                }
                break 'life "request timed out".to_owned();
            }
            got = stream.read(&mut read) => {
                let n = match got {
                    Ok(0) => break 'life "connection closed by the receiver".to_owned(),
                    Ok(n) => n,
                    Err(error) => break 'life format!("socket error: {error}"),
                };
                match cipher.as_mut() {
                    Some(c) => match c.decrypt(&read[..n]) {
                        Ok(plain) => buffer.extend_from_slice(&plain),
                        Err(_) => break 'life "decryption failed".to_owned(),
                    },
                    None => buffer.extend_from_slice(&read[..n]),
                }
            }
        }
        // Read every complete message.
        loop {
            let message = match parse_one(&mut buffer) {
                Ok(Some(m)) => m,
                Ok(None) => break,
                Err(text) => break 'life text.to_owned(),
            };
            match message {
                Message::Response(response) => {
                    if response.status == 100 {
                        continue;
                    }
                    let Some(p) = pending.take() else {
                        break 'life "unexpected response".to_owned();
                    };
                    let cseq = response.headers.get("cseq");
                    if let (Some(want), Some(got)) = (&p.expect_cseq, cseq)
                        && want != got
                    {
                        let text = format!("{name} answered out of order.");
                        let _ = p
                            .reply
                            .send(Err(FarscreenError::new(ErrorCode::Rejected, text)));
                        break 'life "CSeq mismatch".to_owned();
                    }
                    let _ = p.reply.send(Ok(response));
                }
                Message::Request(request) => {
                    let handler = shared.on_request.borrow().clone();
                    let reply = match handler {
                        Some(handler) => handler(&request),
                        None => WireReply::default(),
                    };
                    let bytes = answer(&request, reply);
                    // A receiver that sends requests and reads no answers would otherwise stop
                    // this loop, and with it the limit of the request in flight.
                    let limit = Instant::now() + DEFAULT_TIMEOUT;
                    let deadline = pending.as_ref().map_or(limit, |p| p.deadline.min(limit));
                    if let Err(error) = write(&mut stream, cipher.as_mut(), &bytes, deadline).await
                    {
                        if let Some(p) = pending.take() {
                            let _ = p.reply.send(Err(error.for_request(shared)));
                        }
                        break 'life error.reason();
                    }
                }
            }
        }
    };
    shared.close(&reason);
    if let Some(p) = pending.take() {
        let _ = p.reply.send(Err(shared.closed_error()));
    }
    for q in queue {
        let _ = q.reply.send(Err(shared.closed_error()));
    }
    let _ = stream.shutdown().await;
    reason
}

async fn sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// Why a write did not finish.
enum WriteError {
    /// The deadline passed: the receiver does not read.
    Late,
    Failed(String),
}

impl WriteError {
    fn reason(&self) -> String {
        match self {
            Self::Late => "request timed out".to_owned(),
            Self::Failed(reason) => reason.clone(),
        }
    }

    /// What the caller of the request in flight is told.
    fn for_request(&self, shared: &Shared) -> FarscreenError {
        match self {
            Self::Late => {
                let text = format!("{} did not answer in time.", shared.name);
                FarscreenError::new(ErrorCode::Unreachable, text)
            }
            Self::Failed(_) => shared.closed_error(),
        }
    }
}

async fn write(
    stream: &mut TcpStream,
    cipher: Option<&mut HapCipher>,
    bytes: &[u8],
    deadline: Instant,
) -> std::result::Result<(), WriteError> {
    let data = match cipher {
        Some(c) => c
            .encrypt(bytes)
            .map_err(|_| WriteError::Failed("encryption failed".to_owned()))?,
        None => bytes.to_vec(),
    };
    match tokio::time::timeout_at(deadline, stream.write_all(&data)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(WriteError::Failed(format!("socket error: {error}"))),
        Err(_) => Err(WriteError::Late),
    }
}

fn answer(request: &WireRequest, reply: WireReply) -> Vec<u8> {
    let status = reply.status.unwrap_or(200);
    let mut headers: Vec<(String, String)> =
        vec![("Content-Length".into(), reply.body.len().to_string())];
    for (k, v) in reply.headers {
        match headers.iter_mut().find(|(name, _)| *name == k) {
            Some(entry) => entry.1 = v,
            None => headers.push((k, v)),
        }
    }
    if request.protocol.starts_with("RTSP") {
        if !headers.iter().any(|(k, _)| k == "Audio-Latency") {
            headers.push(("Audio-Latency".into(), "0".into()));
        }
        let server = request.headers.get("server").cloned();
        headers.retain(|(k, _)| k != "Server");
        headers.push((
            "Server".into(),
            server.unwrap_or_else(|| "AirTunes/550.10".into()),
        ));
    }
    if let Some(cseq) = request.headers.get("cseq") {
        headers.retain(|(k, _)| k != "CSeq");
        headers.push(("CSeq".into(), cseq.clone()));
    }
    let reason = match status {
        200 => "OK",
        404 => "Not Found",
        _ => "Error",
    };
    let mut out = format!("{} {status} {reason}\r\n", request.protocol).into_bytes();
    for (k, v) in headers {
        out.extend_from_slice(format!("{k}: {v}\r\n").as_bytes());
    }
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(&reply.body);
    out
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn is_protocol(text: &str) -> bool {
    let b = text.as_bytes();
    (text.starts_with("HTTP/") || text.starts_with("RTSP/"))
        && b.len() == 8
        && b[5].is_ascii_digit()
        && b[6] == b'.'
        && b[7].is_ascii_digit()
}

/// One complete message from the front of the buffer; `None` when more bytes are needed.
fn parse_one(buffer: &mut Vec<u8>) -> std::result::Result<Option<Message>, &'static str> {
    let Some(end) = find(buffer, b"\r\n\r\n") else {
        if buffer.len() > MAX_HEAD {
            return Err("header too large");
        }
        return Ok(None);
    };
    if end > MAX_HEAD {
        return Err("header too large");
    }
    let head: String = buffer[..end].iter().map(|b| char::from(*b)).collect();
    let mut lines = head.split("\r\n");
    let first = lines.next().unwrap_or_default().to_owned();
    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some(at) = line.find(':').filter(|at| *at > 0) {
            headers.insert(
                line[..at].trim().to_lowercase(),
                line[at + 1..].trim().to_owned(),
            );
        }
    }
    if headers
        .get("transfer-encoding")
        .is_some_and(|v| v.to_lowercase().contains("chunked"))
    {
        return Err("chunked encoding is not supported");
    }
    let length_text = headers.get("content-length").map_or("0", String::as_str);
    if length_text.is_empty()
        || length_text.len() > 10
        || !length_text.bytes().all(|b| b.is_ascii_digit())
    {
        return Err("bad Content-Length");
    }
    let length: usize = length_text.parse().map_err(|_| "bad Content-Length")?;
    if length > MAX_BODY {
        return Err("body too large");
    }
    if buffer.len() < end + 4 + length {
        return Ok(None);
    }
    let body = buffer[end + 4..end + 4 + length].to_vec();
    buffer.drain(..end + 4 + length);

    let parts: Vec<&str> = first.splitn(3, ' ').collect();
    if parts.len() >= 2
        && is_protocol(parts[0])
        && parts[1].len() == 3
        && parts[1].bytes().all(|b| b.is_ascii_digit())
    {
        let status = parts[1].parse().map_err(|_| "malformed message")?;
        return Ok(Some(Message::Response(WireResponse {
            protocol: parts[0].to_owned(),
            status,
            headers,
            body,
        })));
    }
    let method_ok = |m: &str| {
        (1..=32).contains(&m.len())
            && m.bytes()
                .all(|b| b.is_ascii_uppercase() || b == b'_' || b == b'-')
    };
    let uri_ok =
        |u: &str| (1..=2048).contains(&u.len()) && !u.bytes().any(|b| b.is_ascii_whitespace());
    if parts.len() == 3 && method_ok(parts[0]) && uri_ok(parts[1]) && is_protocol(parts[2]) {
        return Ok(Some(Message::Request(WireRequest {
            method: parts[0].to_owned(),
            uri: parts[1].to_owned(),
            protocol: parts[2].to_owned(),
            headers,
            body,
        })));
    }
    Err("malformed message")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_are_read_whole_and_in_order() {
        let mut buffer = b"RTSP/1.0 200 OK\r\nCSeq: 3\r\nContent-Length: 2\r\n\r\nhiPOST /event HTTP/1.1\r\n\r\n".to_vec();
        let Ok(Some(Message::Response(r))) = parse_one(&mut buffer) else {
            panic!("a response")
        };
        assert_eq!(
            (r.status, r.body.as_slice(), r.headers["cseq"].as_str()),
            (200, &b"hi"[..], "3")
        );
        let Ok(Some(Message::Request(q))) = parse_one(&mut buffer) else {
            panic!("a request")
        };
        assert_eq!((q.method.as_str(), q.uri.as_str()), ("POST", "/event"));
        assert!(buffer.is_empty());
        let mut partial = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nab".to_vec();
        assert!(matches!(parse_one(&mut partial), Ok(None)));
        for broken in [
            &b"\x00\x01\x02 not http at all\r\n\r\n"[..],
            b"HTTP/1.1 200 OK\r\nContent-Length: 999999999\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n",
        ] {
            assert!(parse_one(&mut broken.to_vec()).is_err());
        }
        let mut huge = b"HTTP/1.1 200 OK\r\nX: ".to_vec();
        huge.resize(70_000, b'a');
        assert!(parse_one(&mut huge).is_err());
    }

    /// A peer on 127.0.0.1 that reads `read_first` bytes, then runs `then` and never reads again.
    fn stubborn_peer(read_first: usize, then: fn(&mut std::net::TcpStream)) -> u16 {
        use std::io::Read;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("address").port();
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut head = vec![0u8; read_first];
            let _ = stream.read_exact(&mut head);
            then(&mut stream);
            // Hold the socket open without reading, longer than any test waits.
            std::thread::sleep(Duration::from_secs(10));
        });
        port
    }

    async fn gives_up_in_time(wire: &Wire) {
        let options = RequestOptions::http(&[]).timeout(Duration::from_millis(300));
        let started = std::time::Instant::now();
        let answer = tokio::time::timeout(
            Duration::from_secs(8),
            wire.request("PUT", "/photo", options),
        )
        .await;
        let Ok(answer) = answer else {
            panic!("the request hung")
        };
        assert_eq!(answer.err().map(|e| e.code), Some(ErrorCode::Unreachable));
        assert!(started.elapsed() < Duration::from_secs(3));
        tokio::time::timeout(Duration::from_secs(1), wire.closed())
            .await
            .expect("closed");
    }

    #[tokio::test(flavor = "local")]
    async fn a_receiver_that_floods_requests_without_reading_answers_cannot_hold_the_connection() {
        // Reads our small request, then sends requests for ever and reads none of our answers.
        let port = stubborn_peer(10, |stream| {
            use std::io::Write;
            let flood = b"GET /event RTSP/1.0\r\nCSeq: 1\r\n\r\n".repeat(1000);
            while stream.write_all(&flood).is_ok() {}
        });
        let wire = Wire::connect("127.0.0.1", port, "Flood", Duration::from_secs(2))
            .await
            .expect("connect");
        gives_up_in_time(&wire).await;
    }

    #[test]
    fn answers_echo_the_sequence_number() {
        let request = WireRequest {
            method: "POST".into(),
            uri: "/command".into(),
            protocol: "RTSP/1.0".into(),
            headers: [("cseq".to_owned(), "7".to_owned())].into(),
            body: Vec::new(),
        };
        let text = String::from_utf8(answer(&request, WireReply::default())).unwrap_or_default();
        assert_eq!(
            text,
            "RTSP/1.0 200 OK\r\nContent-Length: 0\r\nAudio-Latency: 0\r\nServer: AirTunes/550.10\r\nCSeq: 7\r\n\r\n"
        );
    }
}
