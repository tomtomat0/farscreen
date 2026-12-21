//! The HTTP server: port choice, connections and their limits, the route table, published files,
//! the pages for other devices and `/api/info`.

use crate::files::{
    PublishedFiles, cors_headers, headers, method_not_allowed, options_reply, text_reply,
};
use crate::hub::{HubLimits, SocketHub};
use crate::origin::{is_loopback, is_trusted_host, normalize_address};
use crate::pages::{Assets, page, serve_page};
use crate::socket::{Shared, Slot, Socket};
use crate::spelling::spellings;
use crate::wire::{Asked, WireBody, connection_has, finish};
use bytes::Bytes;
use farscreen_core::{
    BaseDeps, Body, HttpHandler, HttpReply, HttpRequest, HttpService, Lease, NetworkInfo,
    PublishOptions, Published, Result, Task, spawn_logged, spawn_scoped,
};
use farscreen_model::{APP_NAME, ErrorCode, FarscreenError, NoticeLevel};
use futures_util::FutureExt;
use http::header::{self, HeaderValue};
use http::{Extensions, HeaderMap, Method, StatusCode, Uri};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashMap;
use std::convert::Infallible;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

/// The port of a release build when the setting names none.
pub const FIRST_PORT: u16 = 4747;
/// Ports tried from the first one on, before any free port.
pub const PORT_ATTEMPTS: u16 = 20;
/// How long connections may finish their answer after [`HttpServer::stop`].
const CLOSE_AFTER: Duration = Duration::from_millis(300);

/// The numbers of `server/index.ts`.
#[derive(Debug, Clone, PartialEq)]
pub struct HttpLimits {
    /// Open TCP connections in total (WebSockets included).
    pub max_connections: usize,
    /// Open TCP connections of one address, so that one device cannot take them all.
    pub max_per_address: usize,
    /// This computer's own programs (the player in the engine, the panel) are not limited per
    /// address.
    pub exempt_loopback: bool,
    /// For the request line and headers, and also for an idle connection between requests.
    pub header_timeout: Duration,
    /// Request line and headers together; more gets 431.
    pub max_header_bytes: usize,
    /// Longer targets get 414.
    pub max_url: usize,
    /// hyper's buffer per connection. One value for all connections (ARCHITECTURE 4.2).
    pub buffer: usize,
    /// A live answer whose writes make no progress this long is cut: its reader stopped reading,
    /// and hyper would otherwise keep the socket for ever. Not for files and pages, which a
    /// paused TV may stop reading for minutes.
    pub live_stall: Duration,
}

impl Default for HttpLimits {
    fn default() -> Self {
        Self {
            max_connections: 400,
            max_per_address: 64,
            exempt_loopback: true,
            header_timeout: Duration::from_secs(15),
            max_header_bytes: 16 * 1024,
            max_url: 4096,
            buffer: 64 * 1024,
            live_stall: Duration::from_secs(10),
        }
    }
}

/// Where and how the server listens.
#[derive(Debug, Clone, PartialEq)]
pub struct ServerOptions {
    /// 0.0.0.0 for a release build, 127.0.0.1 for development copies and tests (section 8).
    pub bind: IpAddr,
    /// The first port tried when the setting names none. 0 means any free port right away.
    pub first_port: u16,
    /// How many ports from `first_port` on are tried before any free one.
    pub port_attempts: u16,
    /// Limits of connections and requests.
    pub http: HttpLimits,
    /// Limits of the WebSocket hub.
    pub hub: HubLimits,
}

impl ServerOptions {
    /// The numbers of a release build, listening on `bind` from `first_port` on.
    pub fn new(bind: IpAddr, first_port: u16) -> Self {
        Self {
            bind,
            first_port,
            port_attempts: PORT_ATTEMPTS,
            http: HttpLimits::default(),
            hub: HubLimits::default(),
        }
    }
}

/// What the server is made with.
pub struct ServerDeps {
    /// Store, state, notices and the app's name and version.
    pub base: BaseDeps,
    /// Our address as other devices reach it.
    pub net: Rc<dyn NetworkInfo>,
    /// The files of `dist/`.
    pub assets: Rc<dyn Assets>,
    /// Where and how to listen.
    pub options: ServerOptions,
}

struct Route {
    prefix: String,
    handler: HttpHandler,
    id: u64,
}

enum State {
    Stopped,
    /// A start with this generation is on its way.
    Starting(u64),
    Running(Running),
}

struct Running {
    port: u16,
    _accepting: Lease,
    connections: Rc<Connections>,
}

/// Connections that are being served, so that [`HttpServer::stop`] can end them.
#[derive(Default)]
struct Connections {
    stop: CancellationToken,
    open: Cell<usize>,
    ended: Notify,
}

/// The HTTP server with its WebSocket hub. Implements [`HttpService`].
pub struct HttpServer {
    me: Weak<HttpServer>,
    deps: ServerDeps,
    hub: Rc<SocketHub>,
    files: Rc<PublishedFiles>,
    routes: RefCell<Vec<Route>>,
    next_route: Cell<u64>,
    state: RefCell<State>,
    /// Bumped by [`stop`](Self::stop), so that a start on its way notices it lost the race.
    generation: Cell<u64>,
    changed: Notify,
    spellings: OnceCell<Extensions>,
}

impl HttpServer {
    /// A stopped server.
    pub fn new(deps: ServerDeps) -> Rc<Self> {
        let hub = SocketHub::new(deps.options.hub.clone());
        Rc::new_cyclic(|me| Self {
            me: me.clone(),
            deps,
            hub,
            files: Rc::default(),
            routes: RefCell::default(),
            next_route: Cell::new(0),
            state: RefCell::new(State::Stopped),
            generation: Cell::new(0),
            changed: Notify::new(),
            spellings: OnceCell::new(),
        })
    }

    /// The WebSocket hub, also as [`farscreen_core::WebHub`].
    pub fn hub(&self) -> Rc<SocketHub> {
        self.hub.clone()
    }

    /// Listens on the port of the settings, else on the first free one of the automatic ports,
    /// else on any. Does nothing while running; a start already on its way is joined.
    pub fn start(&self) -> Task<Result<()>> {
        let me = self.me.clone();
        Box::pin(async move {
            loop {
                let Some(server) = me.upgrade() else {
                    return Err(cancelled());
                };
                let current = match &*server.state.borrow() {
                    State::Running(_) => return Ok(()),
                    State::Starting(generation) => Some(*generation),
                    State::Stopped => None,
                };
                if current == Some(server.generation.get()) {
                    // Somebody else is starting the server: wait for the outcome.
                    server.changed.notified().await;
                    continue;
                }
                let generation = server.generation.get();
                *server.state.borrow_mut() = State::Starting(generation);
                let result = server.listen(generation).await;
                if result.is_err() && server.generation.get() == generation {
                    *server.state.borrow_mut() = State::Stopped;
                }
                server.changed.notify_waiters();
                return result;
            }
        })
    }

    /// Stops listening, says goodbye to pages and cuts answers that are still running after a
    /// moment. A start on its way fails with `Cancelled`.
    pub fn stop(&self) -> Task<()> {
        self.generation.set(self.generation.get() + 1);
        let old = std::mem::replace(&mut *self.state.borrow_mut(), State::Stopped);
        self.changed.notify_waiters();
        let hub_stopped = self.hub.stop();
        let me = self.me.clone();
        Box::pin(async move {
            let State::Running(running) = old else {
                hub_stopped.await;
                return;
            };
            let Running {
                _accepting,
                connections,
                ..
            } = running;
            drop(_accepting);
            connections.stop.cancel();
            let ended = async {
                while connections.open.get() > 0 {
                    connections.ended.notified().await;
                }
            };
            let limit = CLOSE_AFTER + Duration::from_millis(500);
            let (_, _) = tokio::join!(tokio::time::timeout(limit, ended), hub_stopped);
            if let Some(server) = me.upgrade() {
                server.deps.base.state.invalidate();
            }
        })
    }

    async fn listen(&self, generation: u64) -> Result<()> {
        if self.spellings.get().is_none() {
            let found = spellings().await;
            let _ = self.spellings.set(found);
        }
        let options = &self.deps.options;
        let wanted = self.deps.base.store.settings().server_port;
        let mut candidates = Vec::new();
        if wanted > 0 {
            candidates.push(wanted);
        }
        if options.first_port > 0 {
            let last = options.first_port.saturating_add(options.port_attempts);
            candidates.extend(options.first_port..last);
        }
        candidates.push(0);
        let mut last_error = None;
        for port in candidates {
            if self.generation.get() != generation {
                return Err(cancelled());
            }
            let listener = match TcpListener::bind(SocketAddr::new(options.bind, port)).await {
                Ok(listener) => listener,
                // Taken, or inside a range Windows reserves: try the next one.
                Err(error) => {
                    last_error = Some(error);
                    continue;
                }
            };
            if self.generation.get() != generation {
                return Err(cancelled());
            }
            let port = listener.local_addr().map_or(port, |a| a.port());
            let connections = Rc::new(Connections::default());
            let accepting = self.accept(listener, connections.clone());
            *self.state.borrow_mut() = State::Running(Running {
                port,
                _accepting: accepting,
                connections,
            });
            self.hub.start();
            tracing::info!("listening on port {port}");
            if wanted > 0 && port != wanted {
                let text = format!(
                    "Port {wanted} is in use by another program, so Farscreen uses port {port} for now."
                );
                self.deps.base.notices.add(NoticeLevel::Warning, text, None);
            }
            self.deps.base.state.invalidate();
            return Ok(());
        }
        let text = "Farscreen could not open a network port for other devices.";
        let error = FarscreenError::new(ErrorCode::Internal, text);
        Err(match last_error {
            Some(cause) => error.with_source(cause),
            None => error,
        })
    }

    fn accept(&self, listener: TcpListener, connections: Rc<Connections>) -> Lease {
        let me = self.me.clone();
        let limits = self.deps.options.http.clone();
        let total = Arc::new(AtomicUsize::new(0));
        let per_address: RefCell<HashMap<IpAddr, Arc<AtomicUsize>>> = RefCell::default();
        spawn_scoped("accepting connections", async move {
            loop {
                let (stream, remote) = match listener.accept().await {
                    Ok(accepted) => accepted,
                    Err(error) => {
                        // Windows reports connections reset before they were taken.
                        tracing::debug!("accept failed: {error}");
                        continue;
                    }
                };
                let address = normalize_address(remote.ip());
                let counted = !(limits.exempt_loopback && is_loopback(address));
                let count = counted.then(|| {
                    let mut all = per_address.borrow_mut();
                    all.retain(|_, c| c.load(std::sync::atomic::Ordering::Acquire) > 0);
                    all.entry(address).or_default().clone()
                });
                let limit = count.as_ref().map(|c| (c, limits.max_per_address));
                let Some(slot) = Slot::take(&total, limits.max_connections, limit) else {
                    tracing::warn!("refused a connection from {address}: too many connections");
                    continue;
                };
                let Some(server) = me.upgrade() else { break };
                server.serve_connection(
                    stream,
                    SocketAddr::new(address, remote.port()),
                    slot,
                    &connections,
                );
            }
            Ok(())
        })
    }

    fn serve_connection(
        &self,
        stream: tokio::net::TcpStream,
        remote: SocketAddr,
        slot: Slot,
        connections: &Rc<Connections>,
    ) {
        let _ = stream.set_nodelay(true);
        let shared = Arc::new(Shared::default());
        let limits = &self.deps.options.http;
        let socket = Socket::new(stream, shared.clone(), slot, limits.live_stall);
        let mut builder = http1::Builder::new();
        builder
            .timer(TokioTimer::new())
            .header_read_timeout(limits.header_timeout)
            .max_header_size(limits.max_header_bytes)
            .max_buf_size(limits.buffer.max(8192))
            .title_case_headers(true)
            .auto_date_header(false)
            .keep_alive(true);
        let me = self.me.clone();
        let service = service_fn(move |request| {
            let (me, shared) = (me.clone(), shared.clone());
            async move {
                let Some(server) = me.upgrade() else {
                    return Ok::<_, Infallible>(hyper::Response::new(WireBody::empty()));
                };
                Ok(server.respond(request, remote, &shared).await)
            }
        });
        let connection = builder
            .serve_connection(TokioIo::new(socket), service)
            .with_upgrades();
        let connections = connections.clone();
        connections.open.set(connections.open.get() + 1);
        spawn_logged("connection", async move {
            let _open = Open(connections.clone());
            tokio::pin!(connection);
            let served = tokio::select! {
                served = connection.as_mut() => served,
                () = connections.stop.cancelled() => {
                    connection.as_mut().graceful_shutdown();
                    match tokio::time::timeout(CLOSE_AFTER, connection.as_mut()).await {
                        Ok(served) => served,
                        Err(_) => Ok(()),
                    }
                }
            };
            if let Err(error) = served {
                tracing::debug!("a connection from {} ended: {error}", remote.ip());
            }
            Ok(())
        });
    }

    async fn respond(
        &self,
        mut request: hyper::Request<Incoming>,
        remote: SocketAddr,
        shared: &Shared,
    ) -> hyper::Response<WireBody> {
        let spellings = self.spellings.get().cloned().unwrap_or_default();
        // As in Node: an upgrade needs both headers; `Upgrade` alone is an ordinary request.
        let headers = request.headers();
        if headers.contains_key(header::UPGRADE) && connection_has(headers, "upgrade") {
            return self.hub.upgrade(&mut request, remote.ip(), &spellings);
        }
        let mut asked = Asked::of(request.method(), request.version(), request.headers());
        let (reply, first) = match self.check(&request) {
            Err(reply) => {
                if reply.status == StatusCode::PAYLOAD_TOO_LARGE {
                    asked.close = true;
                }
                (reply, HeaderMap::new())
            }
            Ok((path, uri)) => {
                let first = match is_media(&path) {
                    true => cors_headers(),
                    false => HeaderMap::new(),
                };
                let (parts, _body) = request.into_parts();
                let request = HttpRequest {
                    method: parts.method,
                    uri,
                    headers: parts.headers,
                    remote,
                };
                (self.dispatch(request, &path).await, first)
            }
        };
        let live = matches!(reply.body, Body::Live(_)) && !asked.method_is_head;
        let wire = finish(reply, asked, &first, &spellings);
        if wire.patch {
            shared.patch_next_head().await;
        }
        if live {
            shared.mark_live();
        }
        wire.response
    }

    /// The path, with dot segments removed as a URL parser would, and the request target in
    /// origin form. Or the refusal.
    fn check(
        &self,
        request: &hyper::Request<Incoming>,
    ) -> std::result::Result<(String, Uri), HttpReply> {
        let limits = &self.deps.options.http;
        let uri = request.uri();
        let target_length = uri.to_string().len();
        if target_length > limits.max_url {
            return Err(text_reply(
                StatusCode::URI_TOO_LONG,
                "Bad request",
                HeaderMap::new(),
            ));
        }
        let bad = || text_reply(StatusCode::BAD_REQUEST, "Bad request", HeaderMap::new());
        // Absolute-form targets (proxies, a few TVs) are allowed; anything else must be a path.
        match uri.scheme_str() {
            None if uri.path().starts_with('/') => {}
            Some(scheme) if scheme.eq_ignore_ascii_case("http") => {}
            _ => return Err(bad()),
        }
        let length = request.headers().get(header::CONTENT_LENGTH);
        let has_body = request.headers().contains_key(header::TRANSFER_ENCODING)
            || length.is_some_and(|l| l.as_bytes() != b"0");
        if has_body {
            return Err(text_reply(
                StatusCode::PAYLOAD_TOO_LARGE,
                "Request bodies are not accepted",
                HeaderMap::new(),
            ));
        }
        let path = normalize_path(uri.path());
        let target = match uri.query() {
            Some(query) => format!("{path}?{query}"),
            None => path.clone(),
        };
        let uri = target.parse::<Uri>().map_err(|_| bad())?;
        Ok((path, uri))
    }

    async fn dispatch(&self, request: HttpRequest, path: &str) -> HttpReply {
        let host = request
            .headers
            .get(header::HOST)
            .and_then(|h| h.to_str().ok());
        // Control endpoints refuse foreign host names (DNS rebinding). Media URLs carry a secret
        // token instead, because some TVs send unusual Host headers.
        if path.starts_with("/api/") && !is_trusted_host(host) {
            return text_reply(StatusCode::FORBIDDEN, "Forbidden", HeaderMap::new());
        }
        let handler = {
            let routes = self.routes.borrow();
            let fits = |r: &&Route| {
                path == r.prefix || (r.prefix.ends_with('/') && path.starts_with(&r.prefix))
            };
            routes.iter().find(fits).map(|r| r.handler.clone())
        };
        if let Some(handler) = handler {
            let (method, target) = (request.method.clone(), request.uri.path().to_owned());
            let called = AssertUnwindSafe(async move { handler(request).await }).catch_unwind();
            return match called.await {
                Ok(Ok(reply)) => reply,
                Ok(Err(error)) => {
                    tracing::error!("request failed: {method} {target}: {error}");
                    text_reply(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Something went wrong",
                        HeaderMap::new(),
                    )
                }
                Err(_) => {
                    tracing::error!("request failed: {method} {target}: the handler broke");
                    text_reply(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Something went wrong",
                        HeaderMap::new(),
                    )
                }
            };
        }
        if path.starts_with("/media/") || path.starts_with("/sub/") {
            return self.files.handle(&request, path).await;
        }
        if path == "/api/info" {
            return self.info(&request);
        }
        let path = if path == "/remote/" { "/remote" } else { path };
        let Some(page) = page(path) else {
            return text_reply(StatusCode::NOT_FOUND, "Not found", HeaderMap::new());
        };
        if page.document && !is_trusted_host(host) {
            // Opened by computer name: the page would load but its WebSocket would be refused,
            // so send the browser to the address form of the same page.
            let location = self.base_url_for(Some(request.remote.ip())) + path;
            let mut extra = HeaderMap::new();
            if let Ok(value) = HeaderValue::from_str(&location) {
                extra.insert(header::LOCATION, value);
            }
            return text_reply(StatusCode::FOUND, &format!("See {location}"), extra);
        }
        let asset = self.deps.assets.get(page.file).await;
        serve_page(&request, &page, asset)
    }

    fn info(&self, request: &HttpRequest) -> HttpReply {
        if request.method == Method::OPTIONS {
            return options_reply();
        }
        if request.method != Method::GET && request.method != Method::HEAD {
            return method_not_allowed();
        }
        let base = &self.deps.base;
        let body = serde_json::json!({
            "app": APP_NAME,
            "name": base.device_name(),
            "version": base.app.version,
        });
        let body = Bytes::from(body.to_string());
        let mut reply = HttpReply::new(StatusCode::OK, Body::Full(body.clone()));
        reply.headers = headers(&[
            ("content-type", "application/json; charset=utf-8"),
            ("content-length", "0"),
            ("cache-control", "no-store"),
        ]);
        reply
            .headers
            .insert(header::CONTENT_LENGTH, HeaderValue::from(body.len()));
        reply
    }
}

impl HttpService for HttpServer {
    fn port(&self) -> u16 {
        match &*self.state.borrow() {
            State::Running(running) => running.port,
            _ => 0,
        }
    }

    fn base_url_for(&self, remote: Option<IpAddr>) -> String {
        let address = match remote.map(normalize_address) {
            None => Ipv4Addr::LOCALHOST,
            // A program on this computer reaches us where it is.
            Some(remote) if remote.is_loopback() => Ipv4Addr::LOCALHOST,
            Some(remote) => self.deps.net.local_address_for(Some(remote)),
        };
        format!("http://{address}:{}", self.port())
    }

    fn route(&self, prefix: &str, handler: HttpHandler) -> Lease {
        let id = self.next_route.get();
        self.next_route.set(id + 1);
        let route = Route {
            prefix: prefix.to_owned(),
            handler,
            id,
        };
        {
            let mut routes = self.routes.borrow_mut();
            routes.insert(0, route);
            // Stable: among equal lengths the newest stays first.
            routes.sort_by_key(|r| std::cmp::Reverse(r.prefix.len()));
        }
        let me = self.me.clone();
        Lease::new(move || {
            if let Some(server) = me.upgrade() {
                server.routes.borrow_mut().retain(|r| r.id != id);
            }
        })
    }

    fn publish_file(&self, path: &Path, options: PublishOptions) -> Published {
        self.files.add_file(path, options)
    }

    fn publish_bytes(&self, data: Bytes, options: PublishOptions) -> Published {
        self.files.add_bytes(data, options)
    }
}

/// Counts a connection task, and wakes [`HttpServer::stop`] when it ends.
struct Open(Rc<Connections>);

impl Drop for Open {
    fn drop(&mut self) {
        self.0.open.set(self.0.open.get().saturating_sub(1));
        self.0.ended.notify_waiters();
    }
}

fn cancelled() -> FarscreenError {
    FarscreenError::new(ErrorCode::Cancelled, "The server was stopped.")
}

/// `/media/ /sub/ /live/ /hls/` get CORS headers. Not `/api/info`: other web sites have no
/// business reading this computer's name.
fn is_media(path: &str) -> bool {
    ["/media/", "/sub/", "/live/", "/hls/"]
        .iter()
        .any(|p| path.starts_with(p))
}

/// Removes `.` and `..` segments, also percent-encoded ones, and reads `\` as `/`, as the WHATWG
/// URL parser does for http.
pub fn normalize_path(path: &str) -> String {
    let path = path.replace('\\', "/");
    let mut out: Vec<&str> = Vec::new();
    let segments: Vec<&str> = path.split('/').skip(1).collect();
    let count = segments.len();
    for (i, segment) in segments.into_iter().enumerate() {
        let last = i + 1 == count;
        let lower = segment.to_ascii_lowercase();
        match lower.as_str() {
            "." | "%2e" => {
                if last {
                    out.push("");
                }
            }
            ".." | ".%2e" | "%2e." | "%2e%2e" => {
                out.pop();
                if last {
                    out.push("");
                }
            }
            _ => out.push(segment),
        }
    }
    format!("/{}", out.join("/"))
}

#[cfg(test)]
mod tests {
    use super::normalize_path;

    #[test]
    fn dot_segments_go() {
        assert_eq!(normalize_path("/../secret.txt"), "/secret.txt");
        assert_eq!(normalize_path("/%2e%2e/secret.txt"), "/secret.txt");
        assert_eq!(
            normalize_path("/web/..%2fsecret.txt"),
            "/web/..%2fsecret.txt"
        );
        assert_eq!(normalize_path("//x/secret.txt"), "//x/secret.txt");
        assert_eq!(normalize_path("/a/./b/../c/"), "/a/c/");
        assert_eq!(normalize_path("/a/.."), "/");
        assert_eq!(normalize_path("/"), "/");
        assert_eq!(normalize_path("/remote/"), "/remote/");
    }
}
