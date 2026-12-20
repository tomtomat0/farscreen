//! HTTP client for receivers and GitHub: one request per connection (many TVs mishandle
//! keep-alive), https through rustls, and limits on body size, total time and redirects for every
//! call. Dropping a call closes its socket.
//!
//! Known gap: a system proxy is ignored, which Electron honoured for updates.

use crate::tls;
use bytes::{Bytes, BytesMut};
use farscreen_model::{ErrorCode, FarscreenError};
use http::header::{self, HeaderMap, HeaderName, HeaderValue};
use http::{Method, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::client::conn::http1::{self, Connection, SendRequest};
use hyper_util::rt::TokioIo;
use rustls::ClientConfig;
use rustls::pki_types::ServerName;
use std::cell::OnceCell;
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpSocket, TcpStream};
use tokio::time::{Instant, timeout_at};
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use url::{Host, Position, Url};

/// Default cap on the body of an answer.
pub const DEFAULT_MAX_BODY: u64 = 1024 * 1024;
/// Default limit for a whole call, the request limit of `session.ts`.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(15);

/// Why a call failed. A status like 404 is not an error: it is in the answer.
#[derive(Debug, thiserror::Error)]
pub enum HttpError {
    /// The URL or a redirect target could not be read.
    #[error("not a usable address: {0}")]
    InvalidUrl(String),
    /// A header name or value with characters HTTP does not allow.
    #[error("not a usable header: {0}")]
    InvalidHeader(String),
    /// Wrong scheme, plain http where https is required, or a redirect from https to http.
    #[error("refused: {0}")]
    Refused(String),
    /// The name of the host could not be resolved.
    #[error("could not look up {host}: {source}")]
    Resolve {
        /// The name that was looked up.
        host: String,
        /// What the resolver said.
        source: io::Error,
    },
    /// No address of the host accepted the connection.
    #[error("could not connect to {address}: {source}")]
    Connect {
        /// The last address that was tried.
        address: String,
        /// Why it failed.
        source: io::Error,
    },
    /// The TLS handshake failed, for example on a certificate that is not trusted.
    #[error("TLS with {host} failed: {source}")]
    Tls {
        /// The host of the URL.
        host: String,
        /// Why the handshake failed.
        source: io::Error,
    },
    /// The TLS settings could not be made.
    #[error("TLS settings: {0}")]
    TlsConfig(#[from] rustls::Error),
    /// The peer broke the HTTP protocol or closed the connection early.
    #[error("HTTP: {0}")]
    Protocol(#[from] hyper::Error),
    /// The request could not be built from its parts.
    #[error("the request could not be built: {0}")]
    Request(#[from] http::Error),
    /// The whole call took longer than its limit.
    #[error("no complete answer within {0:?}")]
    Timeout(Duration),
    /// The body is larger than the limit of the request.
    #[error("the answer is larger than {0} bytes")]
    TooLarge(u64),
    /// More redirects than the request allows.
    #[error("more than {0} redirects")]
    TooManyRedirects(u8),
}

impl HttpError {
    /// The peer could not be reached or did not answer in time.
    pub fn is_unreachable(&self) -> bool {
        matches!(
            self,
            Self::Resolve { .. } | Self::Connect { .. } | Self::Tls { .. } | Self::Timeout(_)
        )
    }
}

impl From<HttpError> for FarscreenError {
    fn from(error: HttpError) -> Self {
        let (code, text) = match &error {
            HttpError::Timeout(_) => (ErrorCode::Unreachable, "There was no answer in time."),
            e if e.is_unreachable() => (ErrorCode::Unreachable, "The connection failed."),
            HttpError::TooLarge(_) => (ErrorCode::Rejected, "The answer was too large."),
            HttpError::Protocol(_) => (ErrorCode::Closed, "The connection was closed."),
            HttpError::TlsConfig(_) => (ErrorCode::Internal, "The connection could not be set up."),
            _ => (ErrorCode::Invalid, "This address cannot be used."),
        };
        FarscreenError::new(code, text).with_source(error)
    }
}

/// One call: what to send and its limits. Nothing is checked until it is sent.
#[derive(Debug, Clone)]
pub struct Request {
    method: Method,
    url: String,
    headers: HeaderMap,
    invalid_header: Option<String>,
    body: Bytes,
    max_body: u64,
    timeout: Duration,
    redirects: u8,
    https_only: bool,
    any_certificate: bool,
    bind: Option<IpAddr>,
}

impl Request {
    /// Limits: [`DEFAULT_MAX_BODY`], [`DEFAULT_TIMEOUT`] and no redirects.
    pub fn new(method: Method, url: impl Into<String>) -> Self {
        Self {
            method,
            url: url.into(),
            headers: HeaderMap::new(),
            invalid_header: None,
            body: Bytes::new(),
            max_body: DEFAULT_MAX_BODY,
            timeout: DEFAULT_TIMEOUT,
            redirects: 0,
            https_only: false,
            any_certificate: false,
            bind: None,
        }
    }

    /// A GET.
    pub fn get(url: impl Into<String>) -> Self {
        Self::new(Method::GET, url)
    }

    /// A POST with a body.
    pub fn post(url: impl Into<String>, body: impl Into<Bytes>) -> Self {
        Self::new(Method::POST, url).body(body)
    }

    /// Sets a header, replacing one of the same name. `Host`, `User-Agent` and `Connection` are
    /// set by the client unless given here.
    pub fn header(mut self, name: &str, value: &str) -> Self {
        match (HeaderName::try_from(name), HeaderValue::try_from(value)) {
            (Ok(name), Ok(value)) => {
                self.headers.insert(name, value);
            }
            _ => self.invalid_header = Some(name.to_string()),
        }
        self
    }

    /// The body to send.
    pub fn body(mut self, body: impl Into<Bytes>) -> Self {
        self.body = body.into();
        self
    }

    /// Largest body of the answer that is accepted.
    pub fn max_body(mut self, bytes: u64) -> Self {
        self.max_body = bytes;
        self
    }

    /// Limit for the whole call, from connecting to the last byte of the body, redirects
    /// included.
    pub fn timeout(mut self, limit: Duration) -> Self {
        self.timeout = limit;
        self
    }

    /// Redirects to follow. With 0 an answer 3xx is returned as it is; with more, one redirect
    /// too many is an error.
    pub fn redirects(mut self, most: u8) -> Self {
        self.redirects = most;
        self
    }

    /// Refuses plain http, also after redirects. For GitHub.
    pub fn https_only(mut self) -> Self {
        self.https_only = true;
        self
    }

    /// Accepts any certificate, see [`tls::AnyCertificate`]. **Only cast may use it.**
    pub fn any_certificate(mut self) -> Self {
        self.any_certificate = true;
        self
    }

    /// Connects from this address of ours. Addresses of the other family are skipped.
    pub fn bind(mut self, local: IpAddr) -> Self {
        self.bind = Some(local);
        self
    }
}

/// A whole answer.
#[derive(Debug, Clone)]
pub struct Response {
    /// Status of the last answer, after redirects.
    pub status: StatusCode,
    /// Headers of the last answer.
    pub headers: HeaderMap,
    /// The whole body, at most the limit of the request.
    pub body: Bytes,
    /// After redirects.
    pub url: Url,
    /// Our end of the connection: the address the peer can reach us on.
    pub local_address: SocketAddr,
    /// The peer end of the connection.
    pub remote_address: SocketAddr,
}

impl Response {
    /// The body as text, with invalid UTF-8 replaced.
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

type Conn = Connection<TokioIo<Stream>, Full<Bytes>>;

/// An answer whose body is read piece by piece, for downloads that must not sit in memory. The
/// limits of the request still apply.
pub struct Streaming {
    /// Status of the last answer, after redirects.
    pub status: StatusCode,
    /// Headers of the last answer.
    pub headers: HeaderMap,
    /// After redirects.
    pub url: Url,
    /// Our end of the connection.
    pub local_address: SocketAddr,
    /// The peer end of the connection.
    pub remote_address: SocketAddr,
    body: Incoming,
    /// Driven here, not in a task of its own, so dropping the answer closes the socket.
    conn: Option<Pin<Box<Conn>>>,
    _sender: SendRequest<Full<Bytes>>,
    deadline: Instant,
    timeout: Duration,
    max_body: u64,
    received: u64,
}

impl Streaming {
    /// `Content-Length` of the answer, when it has one.
    pub fn content_length(&self) -> Option<u64> {
        content_length(&self.headers)
    }

    /// The next piece of the body; `None` at its end.
    pub async fn chunk(&mut self) -> Result<Option<Bytes>, HttpError> {
        let limit = self.timeout;
        timeout_at(self.deadline, self.next())
            .await
            .unwrap_or(Err(HttpError::Timeout(limit)))
    }

    /// Reads the rest of the body into a [`Response`].
    pub async fn collect(mut self) -> Result<Response, HttpError> {
        let size = self.content_length().unwrap_or(0).min(self.max_body);
        let mut body = BytesMut::with_capacity(usize::try_from(size).unwrap_or(0));
        while let Some(piece) = self.chunk().await? {
            body.extend_from_slice(&piece);
        }
        Ok(Response {
            status: self.status,
            headers: std::mem::take(&mut self.headers),
            body: body.freeze(),
            url: self.url.clone(),
            local_address: self.local_address,
            remote_address: self.remote_address,
        })
    }

    async fn next(&mut self) -> Result<Option<Bytes>, HttpError> {
        loop {
            let Self { body, conn, .. } = self;
            tokio::select! {
                biased;
                frame = body.frame() => {
                    let Some(frame) = frame.transpose()? else {
                        return Ok(None);
                    };
                    let Ok(data) = frame.into_data() else {
                        continue; // trailers
                    };
                    self.received += data.len() as u64;
                    if self.received > self.max_body {
                        return Err(HttpError::TooLarge(self.max_body));
                    }
                    if !data.is_empty() {
                        return Ok(Some(data));
                    }
                }
                done = drive(conn) => {
                    *conn = None;
                    done?;
                }
            }
        }
    }
}

/// Runs the connection, or waits for ever once it has ended.
async fn drive(conn: &mut Option<Pin<Box<Conn>>>) -> hyper::Result<()> {
    match conn {
        Some(conn) => conn.as_mut().await,
        None => std::future::pending().await,
    }
}

fn content_length(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(header::CONTENT_LENGTH)?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// Makes calls. Cheap to clone; lives on one thread.
#[derive(Clone)]
pub struct Client {
    inner: Rc<Inner>,
}

struct Inner {
    user_agent: HeaderValue,
    verified: OnceCell<Arc<ClientConfig>>,
    any: OnceCell<Arc<ClientConfig>>,
}

impl Inner {
    fn tls(&self, any_certificate: bool) -> Result<Arc<ClientConfig>, HttpError> {
        let cell = if any_certificate {
            &self.any
        } else {
            &self.verified
        };
        if let Some(config) = cell.get() {
            return Ok(config.clone());
        }
        let config = if any_certificate {
            tls::any_certificate_config()?
        } else {
            tls::verified_config()?
        };
        Ok(cell.get_or_init(|| config).clone())
    }
}

impl Default for Client {
    fn default() -> Self {
        Self::new("Farscreen")
    }
}

impl Client {
    /// `user_agent` goes with every request that does not set its own (GitHub requires one).
    pub fn new(user_agent: &str) -> Self {
        let user_agent = HeaderValue::try_from(user_agent)
            .unwrap_or_else(|_| HeaderValue::from_static("Farscreen"));
        Self {
            inner: Rc::new(Inner {
                user_agent,
                verified: OnceCell::new(),
                any: OnceCell::new(),
            }),
        }
    }

    /// Sends `request` and reads the whole answer.
    pub fn send(&self, request: Request) -> impl Future<Output = Result<Response, HttpError>> {
        let opened = self.open(request);
        async move { opened.await?.collect().await }
    }

    /// Sends `request` and returns once the head of the answer is there.
    pub fn open(&self, request: Request) -> impl Future<Output = Result<Streaming, HttpError>> {
        let inner = self.inner.clone();
        async move {
            let deadline = Instant::now() + request.timeout;
            let limit = request.timeout;
            timeout_at(deadline, follow(inner, request, deadline))
                .await
                .unwrap_or(Err(HttpError::Timeout(limit)))
        }
    }
}

async fn follow(
    inner: Rc<Inner>,
    request: Request,
    deadline: Instant,
) -> Result<Streaming, HttpError> {
    if let Some(name) = &request.invalid_header {
        return Err(HttpError::InvalidHeader(name.clone()));
    }
    let mut url =
        Url::parse(&request.url).map_err(|_| HttpError::InvalidUrl(request.url.clone()))?;
    let mut method = request.method.clone();
    let mut headers = request.headers.clone();
    let mut body = request.body.clone();
    let mut followed = 0u8;
    loop {
        check(&url, request.https_only)?;
        let answer = exchange(&inner, &request, &url, &method, &headers, &body, deadline).await?;
        let location = answer
            .headers
            .get(header::LOCATION)
            .and_then(|l| l.to_str().ok())
            .filter(|_| is_redirect(answer.status) && request.redirects > 0);
        let Some(location) = location else {
            if answer
                .content_length()
                .is_some_and(|n| n > request.max_body)
            {
                return Err(HttpError::TooLarge(request.max_body));
            }
            return Ok(answer);
        };
        if followed == request.redirects {
            return Err(HttpError::TooManyRedirects(request.redirects));
        }
        let next = url
            .join(location)
            .map_err(|_| HttpError::InvalidUrl(location.to_string()))?;
        // What began encrypted stays encrypted.
        if url.scheme() == "https" && next.scheme() == "http" {
            return Err(HttpError::Refused(format!(
                "a redirect from https to {next}"
            )));
        }
        let status = answer.status;
        if status == StatusCode::SEE_OTHER
            || (matches!(status.as_u16(), 301 | 302) && method == Method::POST)
        {
            method = Method::GET;
            body = Bytes::new();
            headers.remove(header::CONTENT_TYPE);
            headers.remove(header::CONTENT_LENGTH);
        }
        if next.host_str() != url.host_str()
            || next.port_or_known_default() != url.port_or_known_default()
        {
            headers.remove(header::AUTHORIZATION);
            headers.remove(header::COOKIE);
        }
        tracing::debug!("redirect {} to {next}", status.as_u16());
        drop(answer);
        followed += 1;
        url = next;
    }
}

fn is_redirect(status: StatusCode) -> bool {
    matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308)
}

fn check(url: &Url, https_only: bool) -> Result<(), HttpError> {
    match url.scheme() {
        "https" => {}
        "http" if !https_only => {}
        "http" => return Err(HttpError::Refused(format!("plain http: {url}"))),
        other => return Err(HttpError::Refused(format!("the scheme {other}"))),
    }
    if url.host().is_none() {
        return Err(HttpError::InvalidUrl(url.to_string()));
    }
    Ok(())
}

/// One request on a new connection, up to the head of the answer.
async fn exchange(
    inner: &Inner,
    request: &Request,
    url: &Url,
    method: &Method,
    headers: &HeaderMap,
    body: &Bytes,
    deadline: Instant,
) -> Result<Streaming, HttpError> {
    let host = url
        .host()
        .ok_or_else(|| HttpError::InvalidUrl(url.to_string()))?;
    let port = url
        .port_or_known_default()
        .ok_or_else(|| HttpError::InvalidUrl(url.to_string()))?;
    let candidates: Vec<SocketAddr> = match &host {
        Host::Ipv4(ip) => vec![SocketAddr::new(IpAddr::V4(*ip), port)],
        Host::Ipv6(ip) => vec![SocketAddr::new(IpAddr::V6(*ip), port)],
        Host::Domain(name) => resolve(name, port)
            .await
            .map_err(|source| HttpError::Resolve {
                host: name.to_string(),
                source,
            })?,
    };
    let tcp = connect(&candidates, request.bind).await?;
    let _ = tcp.set_nodelay(true);
    let address = |source| HttpError::Connect {
        address: url.authority().to_string(),
        source,
    };
    let local_address = tcp.local_addr().map_err(address)?;
    let remote_address = tcp.peer_addr().map_err(address)?;

    let stream = if url.scheme() == "https" {
        let config = inner.tls(request.any_certificate)?;
        let name = match &host {
            Host::Domain(name) => ServerName::try_from(name.to_string())
                .map_err(|_| HttpError::InvalidUrl(url.to_string()))?,
            Host::Ipv4(ip) => ServerName::IpAddress(IpAddr::V4(*ip).into()),
            Host::Ipv6(ip) => ServerName::IpAddress(IpAddr::V6(*ip).into()),
        };
        let tls = TlsConnector::from(config)
            .connect(name, tcp)
            .await
            .map_err(|source| HttpError::Tls {
                host: host.to_string(),
                source,
            })?;
        Stream::Tls(Box::new(tls))
    } else {
        Stream::Plain(tcp)
    };

    let target = &url[Position::BeforePath..Position::AfterQuery];
    let mut outgoing = http::Request::builder()
        .method(method.clone())
        .uri(target)
        .body(Full::new(body.clone()))?;
    let sent = outgoing.headers_mut();
    sent.extend(headers.clone());
    if !sent.contains_key(header::HOST) {
        let authority = match url.port() {
            Some(port) => format!("{}:{port}", host),
            None => host.to_string(),
        };
        let value =
            HeaderValue::try_from(authority).map_err(|_| HttpError::InvalidUrl(url.to_string()))?;
        sent.insert(header::HOST, value);
    }
    if !sent.contains_key(header::USER_AGENT) {
        sent.insert(header::USER_AGENT, inner.user_agent.clone());
    }
    sent.insert(header::CONNECTION, HeaderValue::from_static("close"));

    // Header names as written, as Node sent them: some TVs do not read lower-case names.
    let (mut sender, conn) = http1::Builder::new()
        .title_case_headers(true)
        .handshake(TokioIo::new(stream))
        .await?;
    let mut conn = Box::pin(conn);
    let mut conn_done = false;
    let mut answer = std::pin::pin!(sender.send_request(outgoing));
    // The connection must run for the answer to arrive. It may also end first, with the answer
    // already waiting.
    let answer = loop {
        tokio::select! {
            biased;
            answer = &mut answer => break answer?,
            done = conn.as_mut(), if !conn_done => {
                done?;
                conn_done = true;
            }
        }
    };
    let (head, body) = answer.into_parts();
    Ok(Streaming {
        status: head.status,
        headers: head.headers,
        url: url.clone(),
        local_address,
        remote_address,
        body,
        conn: (!conn_done).then_some(conn),
        _sender: sender,
        deadline,
        timeout: request.timeout,
        max_body: request.max_body,
        received: 0,
    })
}

/// Looks a name up on a thread of its own: the resolver can hang for its whole timeout (a dead DNS
/// server, `.local` names) and cannot be cancelled, so it must not hold a thread of the blocking
/// pool. A caller that gives up just discards the answer.
async fn resolve(name: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
    let (sender, answer) = tokio::sync::oneshot::channel();
    let target = (name.to_string(), port);
    std::thread::Builder::new()
        .name("farscreen-dns".into())
        .spawn(move || {
            let found = target.to_socket_addrs().map(Iterator::collect);
            let _ = sender.send(found);
        })?;
    let mut found: Vec<SocketAddr> = answer
        .await
        .map_err(|_| io::Error::other("the lookup ended without an answer"))??;
    // IPv4 first: a v6 route that drops packets would use up the whole time limit.
    found.sort_by_key(SocketAddr::is_ipv6);
    Ok(found)
}

async fn connect(candidates: &[SocketAddr], bind: Option<IpAddr>) -> Result<TcpStream, HttpError> {
    let mut last = io::Error::new(io::ErrorKind::AddrNotAvailable, "no address to connect to");
    let mut tried = String::new();
    for address in candidates {
        tried = address.to_string();
        let attempt = async {
            let socket = match address {
                SocketAddr::V4(_) => TcpSocket::new_v4()?,
                SocketAddr::V6(_) => TcpSocket::new_v6()?,
            };
            if let Some(local) = bind {
                if local.is_ipv4() != address.is_ipv4() {
                    return Err(io::Error::new(
                        io::ErrorKind::AddrNotAvailable,
                        "the bound address is of the other family",
                    ));
                }
                socket.bind(SocketAddr::new(local, 0))?;
            }
            socket.connect(*address).await
        };
        match attempt.await {
            Ok(stream) => return Ok(stream),
            Err(error) => last = error,
        }
    }
    Err(HttpError::Connect {
        address: tried,
        source: last,
    })
}

/// A plain or a TLS connection.
enum Stream {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

impl AsyncRead for Stream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_flush(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
}
