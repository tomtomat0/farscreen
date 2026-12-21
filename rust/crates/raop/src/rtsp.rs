//! RTSP/1.0 client of one control connection. One task owns the socket and sends one request at a
//! time; every request has a time limit, and a time-out or a broken connection is fatal: the task
//! ends and every waiting request fails with the same error.

use farscreen_core::{Lease, Result, spawn_scoped};
use farscreen_crypto::digest::{Challenge, Credentials};
use farscreen_model::{ErrorCode, FarscreenError};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::rc::Rc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot};

/// What iTunes called itself; receivers expect it.
pub const USER_AGENT: &str = "iTunes/7.6.2 (Windows; N;)";
const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 64 * 1024;

/// Changes the port without losing the IPv6 scope of the TCP endpoint.
pub(crate) fn media_address(mut tcp: SocketAddr, port: u16) -> SocketAddr {
    match (tcp, tcp.ip().to_canonical()) {
        (SocketAddr::V6(_), IpAddr::V4(ip)) => SocketAddr::new(ip.into(), port),
        _ => {
            tcp.set_port(port);
            tcp
        }
    }
}

/// An answer. Header names in lower case.
#[derive(Debug, Clone)]
pub struct Response {
    /// Status code.
    pub code: u16,
    /// Headers by lower-case name.
    pub headers: BTreeMap<String, String>,
    /// Body, empty when there is none.
    pub body: Vec<u8>,
}

impl Response {
    /// A header by its lower-case name.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }
}

/// A request. Without `uri` it goes to the session URI.
#[derive(Debug, Clone, Default)]
pub struct Request {
    /// Method, such as `ANNOUNCE`.
    pub method: &'static str,
    /// Target; the session URI when empty.
    pub uri: Option<String>,
    /// Extra headers.
    pub headers: Vec<(String, String)>,
    /// Type of the body.
    pub content_type: Option<&'static str>,
    /// Body, if any.
    pub body: Option<Vec<u8>>,
    /// In place of the client's limit.
    pub timeout: Option<Duration>,
}

impl Request {
    /// A request without body to the session URI.
    pub fn new(method: &'static str) -> Self {
        Self {
            method,
            ..Self::default()
        }
    }

    /// To another URI, such as `*`.
    pub fn uri(mut self, uri: &str) -> Self {
        self.uri = Some(uri.to_owned());
        self
    }

    /// Adds a header.
    pub fn header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.push((name.to_owned(), value.into()));
        self
    }

    /// Sets the body and its type.
    pub fn body(mut self, content_type: &'static str, body: impl Into<Vec<u8>>) -> Self {
        self.content_type = Some(content_type);
        self.body = Some(body.into());
        self
    }
}

/// Settings of one connection.
#[derive(Debug, Clone)]
pub struct RtspOptions {
    /// Name of the receiver, for messages.
    pub name: String,
    /// Password for digest authentication.
    pub password: Option<String>,
    /// Send the digest response in upper-case hex (receivers without an `am` key).
    pub digest_uppercase: bool,
    /// Longest wait for one answer.
    pub request_timeout: Duration,
}

/// Why the connection ended, unless we closed it.
#[derive(Debug, Clone)]
pub struct Lost {
    /// Message for the user.
    pub reason: String,
    /// The receiver closed it cleanly: no socket error, time-out or garbled answer.
    pub by_peer: bool,
}

/// Opens the TCP connection. Fails with `Unreachable`.
pub async fn connect(host: &str, port: u16, limit: Duration, name: &str) -> Result<TcpStream> {
    let attempt = async {
        let addresses = match host.parse::<IpAddr>() {
            Ok(ip) => vec![SocketAddr::new(ip, port)],
            Err(_) => resolve(host, port).await?,
        };
        let mut last = io::Error::new(io::ErrorKind::AddrNotAvailable, "no address");
        for address in addresses {
            match TcpStream::connect(address).await {
                Ok(stream) => return Ok(stream),
                Err(error) => last = error,
            }
        }
        Err(last)
    };
    let unreachable = |why: &str| {
        FarscreenError::new(
            ErrorCode::Unreachable,
            format!("Could not reach {name}.{why}"),
        )
    };
    match tokio::time::timeout(limit, attempt).await {
        Ok(Ok(stream)) => {
            let _ = stream.set_nodelay(true);
            Ok(stream)
        }
        Ok(Err(error)) if error.kind() == io::ErrorKind::ConnectionRefused => {
            Err(unreachable(" It refused the connection.").with_source(error))
        }
        Ok(Err(error)) => Err(unreachable("").with_source(error)),
        Err(_) => Err(unreachable(" It did not answer in time.")),
    }
}

/// Looks a name up on a thread of its own: the resolver cannot be cancelled and may hang, so it
/// must not hold a thread of the blocking pool. Same as net's private `resolve`.
async fn resolve(name: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
    let (sender, answer) = oneshot::channel();
    let target = (name.to_owned(), port);
    std::thread::Builder::new()
        .name("farscreen-dns".into())
        .spawn(move || {
            let found = target.to_socket_addrs().map(Iterator::collect::<Vec<_>>);
            let _ = sender.send(found);
        })?;
    let mut found = answer
        .await
        .map_err(|_| io::Error::other("the lookup ended without an answer"))??;
    found.sort_by_key(SocketAddr::is_ipv6);
    Ok(found)
}

struct Job {
    request: Request,
    session: Option<String>,
    reply: oneshot::Sender<Result<Response>>,
}

/// The error that ended the connection, as code and text, so every later request gets it.
type Dead = Rc<RefCell<Option<(ErrorCode, String)>>>;

/// Handle of one connection; clones share it. The connection ends with the last clone.
#[derive(Clone)]
pub struct Rtsp(Rc<Inner>);

struct Inner {
    jobs: mpsc::Sender<Job>,
    dead: Dead,
    session_id: String,
    uri: String,
    local: SocketAddr,
    remote: SocketAddr,
    session: RefCell<Option<String>>,
    _task: Lease,
}

fn random_u32() -> u32 {
    let mut bytes = [0; 4];
    farscreen_crypto::system_random(&mut bytes);
    u32::from_be_bytes(bytes)
}

impl Rtsp {
    /// Takes over a connected socket. The receiver of [`Lost`] hears when the connection ends for
    /// any reason except dropping every handle.
    pub fn new(
        stream: TcpStream,
        options: RtspOptions,
    ) -> io::Result<(Self, oneshot::Receiver<Lost>)> {
        let local = media_address(stream.local_addr()?, 0);
        let remote = media_address(stream.peer_addr()?, 0);
        let session_id = random_u32().to_string();
        let host = match local.ip() {
            IpAddr::V6(v6) => format!("[{v6}]"),
            IpAddr::V4(v4) => v4.to_string(),
        };
        let uri = format!("rtsp://{host}/{session_id}");
        let mut instance = [0u8; 8];
        farscreen_crypto::system_random(&mut instance);
        let instance: String = instance.iter().map(|b| format!("{b:02X}")).collect();
        let (jobs, mailbox) = mpsc::channel(32);
        let (lost_sender, lost) = oneshot::channel();
        let dead = Dead::default();
        let connection = Connection {
            stream,
            buffer: Vec::new(),
            cseq: 0,
            digest: None,
            uri: uri.clone(),
            instance,
            active_remote: random_u32().to_string(),
            options,
        };
        let task = spawn_scoped(
            "RTSP connection",
            run(connection, mailbox, lost_sender, dead.clone()),
        );
        let inner = Inner {
            jobs,
            dead,
            session_id,
            uri,
            local,
            remote,
            session: RefCell::new(None),
            _task: task,
        };
        Ok((Self(Rc::new(inner)), lost))
    }

    /// The number in the session URI.
    pub fn session_id(&self) -> &str {
        &self.0.session_id
    }

    /// Our address on this connection.
    pub fn local(&self) -> IpAddr {
        self.0.local.ip()
    }

    /// The receiver's address.
    pub fn remote(&self) -> IpAddr {
        self.0.remote.ip()
    }

    /// Local UDP bind address, with port zero.
    pub(crate) fn local_udp(&self) -> SocketAddr {
        self.0.local
    }

    /// UDP destination address before assigning a port from SETUP.
    pub(crate) fn remote_udp(&self) -> SocketAddr {
        self.0.remote
    }

    /// The session URI.
    pub fn uri(&self) -> &str {
        &self.0.uri
    }

    /// The token from SETUP, sent with every later request.
    pub fn set_session(&self, token: String) {
        *self.0.session.borrow_mut() = Some(token);
    }

    /// False once the connection has ended.
    pub fn is_open(&self) -> bool {
        self.0.dead.borrow().is_none() && !self.0.jobs.is_closed()
    }

    /// Queues a request. Answers with any status except 401, which digest auth handles. Dropping
    /// the future only discards the answer.
    pub fn request(&self, request: Request) -> impl Future<Output = Result<Response>> + 'static {
        let jobs = self.0.jobs.clone();
        let dead = self.0.dead.clone();
        let session = self.0.session.borrow().clone();
        async move {
            let gone = || {
                let (code, text) = dead
                    .borrow()
                    .clone()
                    .unwrap_or((ErrorCode::Cancelled, "The session was closed.".to_owned()));
                FarscreenError::new(code, text)
            };
            let (reply, answer) = oneshot::channel();
            let job = Job {
                request,
                session,
                reply,
            };
            if jobs.send(job).await.is_err() {
                return Err(gone());
            }
            answer.await.unwrap_or_else(|_| Err(gone()))
        }
    }
}

/// A failure that ends the connection.
struct Fatal {
    error: FarscreenError,
    by_peer: bool,
}

enum Failure {
    /// Only this request failed (authentication, a bad header).
    Request(FarscreenError),
    Fatal(Fatal),
}

struct Connection {
    stream: TcpStream,
    buffer: Vec<u8>,
    cseq: u32,
    digest: Option<(String, String)>,
    uri: String,
    instance: String,
    active_remote: String,
    options: RtspOptions,
}

async fn run(
    mut connection: Connection,
    mut mailbox: mpsc::Receiver<Job>,
    lost: oneshot::Sender<Lost>,
    dead: Dead,
) -> Result<()> {
    let (fatal, failed_job) = loop {
        tokio::select! {
            job = mailbox.recv() => {
                // Every handle is gone: closed by us, nobody to tell.
                let Some(job) = job else { return Ok(()) };
                match connection.exec(&job).await {
                    Ok(response) => { let _ = job.reply.send(Ok(response)); }
                    Err(Failure::Request(error)) => { let _ = job.reply.send(Err(error)); }
                    Err(Failure::Fatal(fatal)) => {
                        break (fatal, Some(job.reply));
                    }
                }
            }
            fatal = connection.idle() => break (fatal, None),
        }
    };
    *dead.borrow_mut() = Some((fatal.error.code, fatal.error.message.clone()));
    mailbox.close();
    while let Ok(job) = mailbox.try_recv() {
        let _ = job.reply.send(Err(copy(&fatal.error)));
    }
    let _ = lost.send(Lost {
        reason: fatal.error.message.clone(),
        by_peer: fatal.by_peer,
    });
    if let Some(reply) = failed_job {
        let _ = reply.send(Err(fatal.error));
    } else if let Some(cause) = fatal.error.source {
        tracing::debug!(%cause, "{}", fatal.error.message);
    }
    Ok(())
}

fn copy(error: &FarscreenError) -> FarscreenError {
    FarscreenError::new(error.code, error.message.clone())
}

/// The quoted value of `name="..."` in a challenge, as the TypeScript read it: receivers that
/// leave the quotes out are refused rather than guessed at.
fn quoted<'a>(header: &'a str, name: &str) -> Option<&'a str> {
    let lower = header.to_ascii_lowercase();
    let needle = format!("{name}=\"");
    let start = lower.find(&needle)? + needle.len();
    let rest = &header[start..];
    let end = rest.find('"')?;
    Some(&rest[..end])
}

impl Connection {
    fn name(&self) -> &str {
        &self.options.name
    }

    async fn exec(&mut self, job: &Job) -> std::result::Result<Response, Failure> {
        let uri = job.request.uri.clone().unwrap_or_else(|| self.uri.clone());
        let response = self.send_once(job, &uri).await?;
        if response.code != 401 {
            return Ok(response);
        }
        let name = self.name().to_owned();
        let password = self.options.password.clone().unwrap_or_default();
        if password.is_empty() {
            return Err(Failure::Request(FarscreenError::new(
                ErrorCode::AuthRequired,
                format!("{name} asks for a password."),
            )));
        }
        let header = response.header("www-authenticate").unwrap_or_default();
        let challenge = Challenge::parse(header);
        let realm = quoted(header, "realm");
        let nonce = quoted(header, "nonce");
        let (Some(_), Some(realm), Some(nonce)) = (challenge, realm, nonce) else {
            return Err(Failure::Request(FarscreenError::new(
                ErrorCode::AuthFailed,
                format!("{name} did not accept the password."),
            )));
        };
        let wrong = || {
            Failure::Request(FarscreenError::new(
                ErrorCode::AuthFailed,
                format!("The password for {name} is not correct."),
            ))
        };
        let challenge = (realm.to_owned(), nonce.to_owned());
        if self.digest.as_ref() == Some(&challenge) {
            // The same challenge again although we answered it: the password is wrong.
            return Err(wrong());
        }
        self.digest = Some(challenge);
        let response = self.send_once(job, &uri).await?;
        if response.code == 401 {
            return Err(wrong());
        }
        Ok(response)
    }

    async fn send_once(&mut self, job: &Job, uri: &str) -> std::result::Result<Response, Failure> {
        let request = &job.request;
        self.cseq += 1;
        let cseq = self.cseq;
        let mut head = format!(
            "{} {uri} RTSP/1.0\r\nCSeq: {cseq}\r\nUser-Agent: {USER_AGENT}\r\nClient-Instance: {}\r\nDACP-ID: {}\r\nActive-Remote: {}\r\n",
            request.method, self.instance, self.instance, self.active_remote
        );
        if let Some(session) = &job.session {
            head.push_str(&format!("Session: {session}\r\n"));
        }
        if let (Some((realm, nonce)), Some(password)) = (&self.digest, &self.options.password)
            && !password.is_empty()
        {
            let credentials = Credentials {
                username: "iTunes",
                password,
                realm,
                nonce,
                method: request.method,
                uri,
            };
            let value = credentials.header(self.options.digest_uppercase);
            head.push_str(&format!("Authorization: {value}\r\n"));
        }
        for (name, value) in &request.headers {
            if name.contains(['\r', '\n']) || value.contains(['\r', '\n']) {
                return Err(Failure::Request(FarscreenError::new(
                    ErrorCode::Internal,
                    "Invalid RTSP header.",
                )));
            }
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        if let Some(body) = &request.body {
            let content_type = request.content_type.unwrap_or("application/octet-stream");
            head.push_str(&format!(
                "Content-Type: {content_type}\r\nContent-Length: {}\r\n",
                body.len()
            ));
        }
        head.push_str("\r\n");
        let mut bytes = head.into_bytes();
        if let Some(body) = &request.body {
            bytes.extend_from_slice(body);
        }
        let limit = request.timeout.unwrap_or(self.options.request_timeout);
        let exchange = async {
            if let Err(error) = self.stream.write_all(&bytes).await {
                return Err(self.broken(error));
            }
            self.answer(cseq).await
        };
        match tokio::time::timeout(limit, exchange).await {
            Ok(result) => result.map_err(Failure::Fatal),
            Err(_) => Err(Failure::Fatal(Fatal {
                error: FarscreenError::new(
                    ErrorCode::Unreachable,
                    format!("{} stopped answering.", self.name()),
                ),
                by_peer: false,
            })),
        }
    }

    /// Reads until the answer with this CSeq. Answers to other numbers are ignored.
    async fn answer(&mut self, cseq: u32) -> std::result::Result<Response, Fatal> {
        // A partial answer left in the buffer began before this request.
        let mut unsolicited = !self.buffer.is_empty();
        loop {
            while let Some((response, number)) = self.parse()? {
                if !std::mem::take(&mut unsolicited) && number.is_none_or(|n| n == cseq) {
                    // Any other complete answers in this read arrived before the next request.
                    self.discard_unsolicited()?;
                    return Ok(response);
                }
            }
            self.read_more().await?;
        }
    }

    /// Waits while no request runs: an answer nobody asked for is dropped, an end is fatal.
    async fn idle(&mut self) -> Fatal {
        loop {
            if let Err(fatal) = self.discard_unsolicited() {
                return fatal;
            }
            if let Err(fatal) = self.read_more().await {
                return fatal;
            }
        }
    }

    fn discard_unsolicited(&mut self) -> std::result::Result<(), Fatal> {
        while self.parse()?.is_some() {}
        Ok(())
    }

    async fn read_more(&mut self) -> std::result::Result<(), Fatal> {
        let mut chunk = [0u8; 4096];
        match self.stream.read(&mut chunk).await {
            Ok(0) => Err(Fatal {
                error: FarscreenError::new(
                    ErrorCode::Closed,
                    format!("{} closed the connection.", self.name()),
                ),
                by_peer: true,
            }),
            Ok(size) => {
                self.buffer.extend_from_slice(&chunk[..size]);
                Ok(())
            }
            Err(error) => Err(self.broken(error)),
        }
    }

    fn broken(&self, error: io::Error) -> Fatal {
        Fatal {
            error: FarscreenError::new(
                ErrorCode::Closed,
                format!("The connection to {} broke.", self.name()),
            )
            .with_source(error),
            by_peer: false,
        }
    }

    fn garbled(&self) -> Fatal {
        Fatal {
            error: FarscreenError::new(
                ErrorCode::Rejected,
                format!(
                    "{} sent an answer Farscreen does not understand.",
                    self.name()
                ),
            ),
            by_peer: false,
        }
    }

    /// One whole answer from the buffer and its CSeq, if there is one.
    fn parse(&mut self) -> std::result::Result<Option<(Response, Option<u32>)>, Fatal> {
        match parse_response(&self.buffer) {
            Parsed::Incomplete => Ok(None),
            Parsed::Garbled => Err(self.garbled()),
            Parsed::Done(response, used) => {
                self.buffer.drain(..used);
                // A CSeq that is not a number matches nothing.
                let number = response
                    .header("cseq")
                    .map(|text| text.trim().parse::<u32>().unwrap_or(0));
                Ok(Some((response, number)))
            }
        }
    }
}

enum Parsed {
    Incomplete,
    Garbled,
    /// The answer and the bytes it used.
    Done(Response, usize),
}

fn parse_response(buffer: &[u8]) -> Parsed {
    const END: &[u8] = b"\r\n\r\n";
    let Some(end) = buffer.windows(END.len()).position(|w| w == END) else {
        return if buffer.len() > MAX_HEADER_BYTES && !END.starts_with(&buffer[MAX_HEADER_BYTES..]) {
            Parsed::Garbled
        } else {
            Parsed::Incomplete
        };
    };
    if end > MAX_HEADER_BYTES {
        return Parsed::Garbled;
    }
    // Latin-1, as receivers may send any byte.
    let head: String = buffer[..end].iter().map(|&b| char::from(b)).collect();
    let mut lines = head.split("\r\n");
    if lines
        .clone()
        .any(|line| line.bytes().any(|b| (b < b' ' && b != b'\t') || b == 0x7f))
    {
        return Parsed::Garbled;
    }
    let status = lines.next().unwrap_or_default();
    let Some(code) = status_code(status) else {
        return Parsed::Garbled;
    };
    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim().to_ascii_lowercase();
            let value = value.trim();
            if name == "content-length" && headers.get(&name).is_some_and(|old| old != value) {
                return Parsed::Garbled;
            }
            if !name.is_empty() {
                headers.insert(name, value.to_owned());
            }
        }
    }
    let length = headers.get("content-length").map_or("0", String::as_str);
    let length = match length.len() {
        1..=9 if length.bytes().all(|b| b.is_ascii_digit()) => length.parse().unwrap_or(usize::MAX),
        _ => return Parsed::Garbled,
    };
    if length > MAX_BODY_BYTES {
        return Parsed::Garbled;
    }
    let total = end + 4 + length;
    if buffer.len() < total {
        return Parsed::Incomplete;
    }
    let body = buffer[end + 4..total].to_vec();
    Parsed::Done(
        Response {
            code,
            headers,
            body,
        },
        total,
    )
}

/// `RTSP/1.0 200 OK` gives 200.
fn status_code(line: &str) -> Option<u16> {
    let rest = line.strip_prefix("RTSP/1.0 ")?;
    let (digits, after) = rest.split_at_checked(3)?;
    if !digits.bytes().all(|b| b.is_ascii_digit()) || !(after.is_empty() || after.starts_with(' '))
    {
        return None;
    }
    digits.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn udp_endpoints_keep_the_ipv6_interface_scope_from_tcp() {
        let tcp: SocketAddr = "[fe80::1234%7]:5000".parse().unwrap();
        assert_eq!(media_address(tcp, 0), "[fe80::1234%7]:0".parse().unwrap());
        assert_eq!(
            media_address(tcp, 6000),
            "[fe80::1234%7]:6000".parse().unwrap()
        );
        let mapped: SocketAddr = "[::ffff:127.0.0.1]:5000".parse().unwrap();
        assert_eq!(
            media_address(mapped, 6000),
            "127.0.0.1:6000".parse().unwrap()
        );
    }

    #[test]
    fn digest_answers_match_the_reference() {
        let credentials = Credentials {
            username: "iTunes",
            password: "secret",
            realm: "raop",
            nonce: "abcdef0123456789",
            method: "ANNOUNCE",
            uri: "rtsp://192.168.1.10/1234567890",
        };
        assert_eq!(
            credentials.response(false),
            "48db4929d978221e19ea5a74b733e6d4"
        );
        assert_eq!(
            credentials.response(true),
            "169597A773F769852149D1527A83F939"
        );
    }

    #[test]
    fn challenges_need_quoted_values() {
        let header = r#"Digest realm="raop", nonce="abc""#;
        assert_eq!(quoted(header, "realm"), Some("raop"));
        assert_eq!(quoted(header, "nonce"), Some("abc"));
        assert_eq!(quoted(r#"Digest REALM="x", nonce="n""#, "realm"), Some("x"));
        assert_eq!(quoted(r#"Digest realm=raop, nonce="abc""#, "realm"), None);
        assert_eq!(quoted(r#"Digest realm="raop"#, "realm"), None);
    }

    #[test]
    fn answers_are_parsed_with_limits() {
        let ok = b"RTSP/1.0 200 OK\r\nCSeq: 3\r\nContent-Length: 2\r\nX-A : b \r\n\r\nhiRTSP";
        let Parsed::Done(response, used) = parse_response(ok) else {
            panic!("an answer")
        };
        assert_eq!(response.code, 200);
        assert_eq!(response.header("cseq"), Some("3"));
        assert_eq!(response.header("x-a"), Some("b"));
        assert_eq!(response.body, b"hi");
        assert_eq!(used, ok.len() - 4);
        assert!(matches!(
            parse_response(b"RTSP/1.0 200\r\n\r\n"),
            Parsed::Done(..)
        ));
        assert!(matches!(
            parse_response(b"RTSP/1.0 200 OK\r\nContent-Length: 5\r\n\r\nab"),
            Parsed::Incomplete
        ));
        assert!(matches!(
            parse_response(b"HTTP/1.1 200 OK\r\n\r\n"),
            Parsed::Garbled
        ));
        assert!(matches!(
            parse_response(b"RTSP/1.0 20 OK\r\n\r\n"),
            Parsed::Garbled
        ));
        assert!(matches!(
            parse_response(b"RTSP/1.0 200 OK\r\nContent-Length: -1\r\n\r\n"),
            Parsed::Garbled
        ));
        assert!(matches!(
            parse_response(b"RTSP/1.0 200 OK\r\nContent-Length: 70000\r\n\r\n"),
            Parsed::Garbled
        ));
        assert!(matches!(
            parse_response(&[b'a'; MAX_HEADER_BYTES + 1]),
            Parsed::Garbled
        ));
    }

    #[test]
    fn a_maximum_length_header_can_have_a_fragmented_terminator() {
        let mut bytes = b"RTSP/1.0 200 OK\r\nX-Padding: ".to_vec();
        bytes.resize(MAX_HEADER_BYTES, b'x');
        bytes.extend_from_slice(b"\r\n\r\n");
        for size in MAX_HEADER_BYTES..bytes.len() {
            assert!(matches!(parse_response(&bytes[..size]), Parsed::Incomplete));
        }
        assert!(matches!(parse_response(&bytes), Parsed::Done(..)));
    }

    #[test]
    fn conflicting_body_lengths_and_invalid_header_bytes_are_refused() {
        let lengths = b"RTSP/1.0 200 OK\r\nContent-Length: 4\r\ncontent-length: 0\r\n\r\n";
        let bad_value = b"RTSP/1.0 200 OK\r\nX-Note: a\x00b\r\n\r\n";
        assert!(matches!(parse_response(lengths), Parsed::Garbled));
        assert!(matches!(parse_response(bad_value), Parsed::Garbled));
    }

    #[tokio::test(flavor = "local")]
    async fn a_pipelined_unsolicited_answer_does_not_answer_the_next_request() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let peer = tokio::task::spawn_local(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            for answer in [
                &b"RTSP/1.0 200 OK\r\nCSeq: 1\r\n\r\nRTSP/1.0 453 Busy\r\n\r\n"[..],
                &b"RTSP/1.0 200 OK\r\nCSeq: 2\r\n\r\n"[..],
            ] {
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(socket.read_u8().await.unwrap());
                }
                socket.write_all(answer).await.unwrap();
                request.clear();
            }
        });
        let stream = TcpStream::connect(address).await.unwrap();
        let (rtsp, _) = Rtsp::new(
            stream,
            RtspOptions {
                name: "Kitchen".into(),
                password: None,
                digest_uppercase: false,
                request_timeout: Duration::from_secs(2),
            },
        )
        .unwrap();
        assert_eq!(
            rtsp.request(Request::new("OPTIONS")).await.unwrap().code,
            200
        );
        assert_eq!(
            rtsp.request(Request::new("OPTIONS")).await.unwrap().code,
            200
        );
        peer.await.unwrap();
    }

    #[tokio::test(flavor = "local")]
    async fn a_tcp_reset_keeps_its_cause_and_the_reference_error_text() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let peer = tokio::task::spawn_local(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            socket.read_u8().await.unwrap();
            socket2::SockRef::from(&socket)
                .set_linger(Some(Duration::ZERO))
                .unwrap();
        });
        let stream = TcpStream::connect(address).await.unwrap();
        let (rtsp, lost) = Rtsp::new(
            stream,
            RtspOptions {
                name: "Kitchen".into(),
                password: None,
                digest_uppercase: false,
                request_timeout: Duration::from_secs(2),
            },
        )
        .unwrap();
        let error = rtsp.request(Request::new("OPTIONS")).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::Closed);
        assert_eq!(error.message, "The connection to Kitchen broke.");
        assert!(
            error.source.is_some(),
            "the socket error belongs in the log"
        );
        assert!(!lost.await.unwrap().by_peer);
        peer.await.unwrap();
    }
}
