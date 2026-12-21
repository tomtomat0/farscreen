//! WebSocket endpoint: handshake checks, limits, keep-alive and hand-over of checked messages.

use crate::origin::{is_allowed_origin, normalize_address};
use crate::wire::{WireBody, bare};
use farscreen_core::{
    EventSender, EventStream, ReceiverPage, RemotePage, Task, WebClient, WebHub, WebOut, events,
    ids, spawn_logged,
};
use farscreen_model::validate::{Hello, parse_hello, parse_receiver_message, parse_remote_message};
use farscreen_model::{
    BYE_RELOAD, BYE_SHUTDOWN, ReceiverHello, ReceiverToServer, RemoteHello, RemoteToServer,
    ServerToReceiver, ServerToRemote, WEB_PROTOCOL_VERSION,
};
use futures_util::stream::SplitSink;
use futures_util::{SinkExt, StreamExt};
use http::header::{self, HeaderValue};
use http::{Extensions, HeaderMap, Response, StatusCode};
use hyper::body::Incoming;
use hyper::upgrade::Upgraded;
use hyper_util::rt::TokioIo;
use serde::Serialize;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::marker::PhantomData;
use std::net::IpAddr;
use std::rc::{Rc, Weak};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::{Instant, MissedTickBehavior};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Role, WebSocketConfig};
use tokio_tungstenite::tungstenite::{Message, Utf8Bytes};

/// Time a peer gets to finish the closing handshake.
const CLOSE_GRACE: Duration = Duration::from_millis(1500);
const PING: &str = r#"{"t":"ping"}"#;

/// The numbers of `server/hub.ts`.
#[derive(Debug, Clone, PartialEq)]
pub struct HubLimits {
    /// A client that does not say hello in time is dropped.
    pub hello: Duration,
    /// Interval of the pings sent to pages that said hello.
    pub ping: Duration,
    /// Pings without any message in between after which a page is cut.
    pub max_missed_pings: u32,
    /// Largest accepted message (an SDP offer is at most a few tens of kB).
    pub max_payload: usize,
    /// Open pages in total, also before their hello.
    pub max_clients: usize,
    /// Open pages of one address.
    pub max_per_address: usize,
    /// Sustained and burst message rate of one client.
    pub messages_per_sec: f64,
    /// Messages a page may send at once before the sustained rate applies.
    pub message_burst: f64,
    /// Unsent data at which a stalled client is dropped.
    pub max_buffered: usize,
    /// Invalid messages after which a page is sent away.
    pub max_invalid: u32,
}

impl Default for HubLimits {
    fn default() -> Self {
        Self {
            hello: Duration::from_secs(10),
            ping: Duration::from_secs(6),
            max_missed_pings: 3,
            max_payload: 256 * 1024,
            max_clients: 64,
            max_per_address: 16,
            messages_per_sec: 250.0,
            message_burst: 500.0,
            max_buffered: 4 * 1024 * 1024,
            max_invalid: 20,
        }
    }
}

/// Hands over every page that connects over `/ws`.
pub struct SocketHub {
    limits: HubLimits,
    me: Weak<SocketHub>,
    accepting: Cell<bool>,
    /// Pages that are open, also before their hello.
    clients: RefCell<Vec<Rc<ClientShared>>>,
    /// Connection tasks that still run, closing ones included.
    running: Cell<usize>,
    ended: Notify,
    receivers: EventSender<(ReceiverHello, ReceiverPage)>,
    receiver_stream: Cell<Option<EventStream<(ReceiverHello, ReceiverPage)>>>,
    remotes: EventSender<(RemoteHello, RemotePage)>,
    remote_stream: Cell<Option<EventStream<(RemoteHello, RemotePage)>>>,
}

impl SocketHub {
    /// A hub that refuses connections until [`start`](Self::start).
    pub fn new(limits: HubLimits) -> Rc<Self> {
        let (receivers, receiver_stream) = events();
        let (remotes, remote_stream) = events();
        Rc::new_cyclic(|me| Self {
            limits,
            me: me.clone(),
            accepting: Cell::new(false),
            clients: RefCell::default(),
            running: Cell::new(0),
            ended: Notify::new(),
            receivers,
            receiver_stream: Cell::new(Some(receiver_stream)),
            remotes,
            remote_stream: Cell::new(Some(remote_stream)),
        })
    }

    /// Lets pages in.
    pub fn start(&self) {
        self.accepting.set(true);
    }

    /// Refuses new pages and says goodbye to the open ones. The task ends when they are gone, at
    /// the latest after the closing handshake had its time.
    pub fn stop(&self) -> Task<()> {
        self.accepting.set(false);
        let open = self.clients.borrow().clone();
        for client in open {
            client.close(BYE_SHUTDOWN);
        }
        let hub = self.me.upgrade();
        Box::pin(async move {
            let Some(hub) = hub else { return };
            let wait = async {
                while hub.running.get() > 0 {
                    hub.ended.notified().await;
                }
            };
            let _ = tokio::time::timeout(CLOSE_GRACE + Duration::from_millis(200), wait).await;
        })
    }

    /// Pages that are connected, also those that have not said hello yet.
    pub fn connected(&self) -> usize {
        self.clients.borrow().len()
    }

    /// Answers a request with an `Upgrade` header: 101 and a page task, or a refusal.
    pub(crate) fn upgrade(
        &self,
        request: &mut hyper::Request<Incoming>,
        remote: IpAddr,
        spellings: &Extensions,
    ) -> Response<WireBody> {
        let address = normalize_address(remote);
        let refuse = |status| {
            let mut headers = HeaderMap::new();
            headers.insert(header::CONNECTION, HeaderValue::from_static("close"));
            headers.insert(header::CONTENT_LENGTH, HeaderValue::from_static("0"));
            bare(status, headers, spellings)
        };
        if !self.accepting.get() {
            return refuse(StatusCode::SERVICE_UNAVAILABLE);
        }
        if request.uri().path() != "/ws" {
            return refuse(StatusCode::NOT_FOUND);
        }
        let text = |name| {
            request
                .headers()
                .get(name)
                .and_then(|v: &HeaderValue| v.to_str().ok())
        };
        if !is_allowed_origin(text(header::ORIGIN), text(header::HOST)) {
            tracing::warn!("refused a connection from {address}: foreign origin or host name");
            return refuse(StatusCode::FORBIDDEN);
        }
        let (all, same) = {
            let clients = self.clients.borrow();
            let same = clients.iter().filter(|c| c.address == address).count();
            (clients.len(), same)
        };
        if all >= self.limits.max_clients || same >= self.limits.max_per_address {
            tracing::warn!("refused a connection from {address}: too many connections");
            return refuse(StatusCode::SERVICE_UNAVAILABLE);
        }
        let websocket = text(header::UPGRADE).is_some_and(|u| u.eq_ignore_ascii_case("websocket"));
        let version = text(header::SEC_WEBSOCKET_VERSION) == Some("13");
        let key = text(header::SEC_WEBSOCKET_KEY)
            .map(str::trim)
            .unwrap_or_default();
        if request.method() != http::Method::GET || !websocket || !version || key.len() != 24 {
            return refuse(StatusCode::BAD_REQUEST);
        }
        let accept = derive_accept_key(key.as_bytes());
        let user_agent: String = text(header::USER_AGENT)
            .unwrap_or_default()
            .chars()
            .take(400)
            .collect();
        let upgrading = hyper::upgrade::on(&mut *request);
        let Some(hub) = self.me.upgrade() else {
            return refuse(StatusCode::SERVICE_UNAVAILABLE);
        };
        let config = WebSocketConfig::default()
            .max_message_size(Some(self.limits.max_payload))
            .max_frame_size(Some(self.limits.max_payload));
        // Counted from now on, as `ws` did: the page is served only after this answer went out,
        // and a burst of upgrades must not pass the limits in the meantime.
        let shared = Rc::new(ClientShared {
            address,
            hub: self.me.clone(),
            queue: RefCell::default(),
            buffered: Cell::new(0),
            max_buffered: self.limits.max_buffered,
            ended: Cell::new(false),
            terminated: Cell::new(false),
            wake: Notify::new(),
            kill: Notify::new(),
            leaving: Notify::new(),
            incoming: RefCell::new(None),
        });
        self.clients.borrow_mut().push(shared.clone());
        hub.running.set(hub.running.get() + 1);
        spawn_logged("web page", async move {
            let _running = Running(hub.clone());
            match upgrading.await {
                Ok(upgraded) => {
                    let io = TokioIo::new(upgraded);
                    let ws = WebSocketStream::from_raw_socket(io, Role::Server, Some(config)).await;
                    hub.serve(ws, shared, user_agent).await;
                }
                Err(error) => {
                    shared.finish();
                    tracing::debug!("an upgrade from {address} failed: {error}");
                }
            }
            Ok(())
        });
        let mut headers = HeaderMap::new();
        headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
        headers.insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
        if let Ok(accept) = HeaderValue::from_str(&accept) {
            headers.insert(header::SEC_WEBSOCKET_ACCEPT, accept);
        }
        bare(StatusCode::SWITCHING_PROTOCOLS, headers, spellings)
    }

    async fn serve(self: &Rc<Self>, ws: Socket, shared: Rc<ClientShared>, user_agent: String) {
        let (mut sink, mut stream) = ws.split();
        let writer = write_queue(shared.clone(), &mut sink);
        tokio::pin!(writer);
        let mut client = Client {
            hub: self.clone(),
            shared: shared.clone(),
            user_agent,
            role: None,
            hello_due: true,
            missed: 0,
            invalid: 0,
            tokens: self.limits.message_burst,
            refilled: Instant::now(),
        };
        let hello = tokio::time::sleep(self.limits.hello);
        tokio::pin!(hello);
        // From the goodbye on, a page that does not read its last messages is cut after this.
        let grace = tokio::time::sleep(CLOSE_GRACE);
        tokio::pin!(grace);
        let mut leaving = false;
        let start = Instant::now() + self.limits.ping;
        let mut ping = tokio::time::interval_at(start, self.limits.ping);
        ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let closing = loop {
            if shared.terminated.get() {
                break false;
            }
            tokio::select! {
                sent_close = &mut writer => break sent_close,
                () = shared.kill.notified() => break false,
                frame = stream.next() => match frame {
                    Some(Ok(Message::Text(text))) => client.on_text(text.as_str()),
                    Some(Ok(Message::Binary(_))) => shared.close("Binary messages are not supported."),
                    Some(Ok(Message::Close(_)) | Err(_)) | None => {
                        shared.finish();
                        break false;
                    }
                    Some(Ok(_)) => {}
                },
                () = &mut hello, if client.hello_due => {
                    client.hello_due = false;
                    shared.close("No greeting received.");
                }
                _ = ping.tick(), if client.role.is_some() => client.ping(),
                () = shared.leaving.notified(), if !leaving => {
                    leaving = true;
                    grace.as_mut().reset(Instant::now() + CLOSE_GRACE);
                }
                () = &mut grace, if leaving => break false,
            }
        };
        shared.finish();
        if closing {
            // Give the page its time to answer the close frame, as `ws` did.
            let answered = async {
                while let Some(Ok(message)) = stream.next().await {
                    if matches!(message, Message::Close(_)) {
                        break;
                    }
                }
            };
            let _ = tokio::time::timeout(CLOSE_GRACE, answered).await;
        }
    }

    fn remove(&self, client: &ClientShared) {
        self.clients
            .borrow_mut()
            .retain(|c| !std::ptr::eq(&**c, client));
    }

    /// Hands a page to whoever took [`WebHub::receivers`]. False when nobody did yet.
    fn offer_receiver(
        &self,
        hello: ReceiverHello,
        shared: &Rc<ClientShared>,
        user_agent: &str,
    ) -> bool {
        let (incoming, stream) = events();
        let client = web_client::<ReceiverToServer, ServerToReceiver>(shared, user_agent, stream);
        *shared.incoming.borrow_mut() = Some(Inbox::Receiver(incoming));
        let taken = self.receiver_stream.with_taken();
        if !taken || !self.receivers.send((hello, client)) {
            shared.incoming.borrow_mut().take();
            return false;
        }
        true
    }

    /// Hands a phone to whoever took [`WebHub::remotes`]. False when nobody did yet.
    fn offer_remote(
        &self,
        hello: RemoteHello,
        shared: &Rc<ClientShared>,
        user_agent: &str,
    ) -> bool {
        let (incoming, stream) = events();
        let client = web_client::<RemoteToServer, ServerToRemote>(shared, user_agent, stream);
        *shared.incoming.borrow_mut() = Some(Inbox::Remote(incoming));
        let taken = self.remote_stream.with_taken();
        if !taken || !self.remotes.send((hello, client)) {
            shared.incoming.borrow_mut().take();
            return false;
        }
        true
    }
}

impl WebHub for SocketHub {
    fn receivers(&self) -> Option<EventStream<(ReceiverHello, ReceiverPage)>> {
        self.receiver_stream.take()
    }
    fn remotes(&self) -> Option<EventStream<(RemoteHello, RemotePage)>> {
        self.remote_stream.take()
    }
}

/// Whether the stream of a [`Cell`] has been taken, without taking it.
trait Taken {
    fn with_taken(&self) -> bool;
}

impl<T> Taken for Cell<Option<T>> {
    fn with_taken(&self) -> bool {
        let value = self.take();
        let taken = value.is_none();
        self.set(value);
        taken
    }
}

/// Counts a page task, and wakes [`SocketHub::stop`] when it ends.
struct Running(Rc<SocketHub>);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.running.set(self.0.running.get().saturating_sub(1));
        self.0.ended.notify_waiters();
    }
}

type Socket = WebSocketStream<TokioIo<Upgraded>>;

fn web_client<In: farscreen_core::Event, Out: Serialize + 'static>(
    shared: &Rc<ClientShared>,
    user_agent: &str,
    incoming: EventStream<In>,
) -> WebClient<In, Out> {
    WebClient {
        id: ids::random_id(9),
        remote: shared.address,
        user_agent: user_agent.to_owned(),
        out: Rc::new(PageOut::<Out> {
            shared: shared.clone(),
            _out: PhantomData,
        }),
        incoming,
    }
}

/// Where checked messages of a page go.
enum Inbox {
    Receiver(EventSender<ReceiverToServer>),
    Remote(EventSender<RemoteToServer>),
}

enum Outgoing {
    Text(String),
    Close,
}

/// What a page's task and its [`PageOut`] share.
struct ClientShared {
    address: IpAddr,
    hub: Weak<SocketHub>,
    queue: RefCell<VecDeque<Outgoing>>,
    /// Bytes in the queue and in the frame being written.
    buffered: Cell<usize>,
    max_buffered: usize,
    /// Closed or terminated: nothing more goes out or comes in.
    ended: Cell<bool>,
    /// Cut without goodbye.
    terminated: Cell<bool>,
    /// Wakes the writer when the queue grows.
    wake: Notify,
    /// Wakes the page's task when the page is cut, also while a write waits for the peer.
    kill: Notify,
    /// Wakes the page's task when the page is sent away, also while a write waits for the peer.
    leaving: Notify,
    incoming: RefCell<Option<Inbox>>,
}

impl ClientShared {
    fn send_text(&self, text: String) {
        if self.ended.get() {
            return;
        }
        if self.buffered.get() > self.max_buffered {
            tracing::info!("dropping stalled client {}", self.address);
            self.terminate();
            return;
        }
        self.buffered.set(self.buffered.get() + text.len());
        self.queue.borrow_mut().push_back(Outgoing::Text(text));
        self.wake.notify_one();
    }

    /// Says goodbye with `reason`, sends a close frame and waits a little for the page's.
    fn close(&self, reason: &str) {
        if self.ended.get() {
            return;
        }
        let bye = serde_json::json!({ "t": "bye", "reason": reason });
        self.send_text(bye.to_string());
        if self.ended.get() {
            return;
        }
        self.queue.borrow_mut().push_back(Outgoing::Close);
        self.finish();
        self.wake.notify_one();
        self.leaving.notify_one();
    }

    fn terminate(&self) {
        self.terminated.set(true);
        self.finish();
        self.kill.notify_one();
    }

    /// Ends the page's stream of messages and frees its place, once.
    fn finish(&self) {
        if self.ended.replace(true) {
            return;
        }
        let incoming = self.incoming.borrow_mut().take();
        drop(incoming);
        if let Some(hub) = self.hub.upgrade() {
            hub.remove(self);
        }
    }
}

/// Writes the queue of a page. True when it ended with a close frame.
async fn write_queue(shared: Rc<ClientShared>, sink: &mut SplitSink<Socket, Message>) -> bool {
    loop {
        if shared.terminated.get() {
            return false;
        }
        let next = shared.queue.borrow_mut().pop_front();
        match next {
            Some(Outgoing::Text(text)) => {
                let length = text.len();
                let sent = sink.send(Message::text(text)).await;
                shared
                    .buffered
                    .set(shared.buffered.get().saturating_sub(length));
                if sent.is_err() {
                    shared.finish();
                    return false;
                }
            }
            Some(Outgoing::Close) => {
                let frame = CloseFrame {
                    code: CloseCode::Normal,
                    reason: Utf8Bytes::from_static(""),
                };
                return sink.send(Message::Close(Some(frame))).await.is_ok();
            }
            None => shared.wake.notified().await,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PageRole {
    Receiver,
    Remote,
}

/// The state of one page that only its task touches.
struct Client {
    hub: Rc<SocketHub>,
    shared: Rc<ClientShared>,
    user_agent: String,
    role: Option<PageRole>,
    hello_due: bool,
    missed: u32,
    invalid: u32,
    tokens: f64,
    refilled: Instant,
}

impl Client {
    fn on_text(&mut self, text: &str) {
        if self.shared.ended.get() {
            return;
        }
        if !self.admit() {
            tracing::warn!("client {} exceeded the message rate", self.shared.address);
            self.shared.close("Too many messages.");
            return;
        }
        match self.role {
            Some(role) => self.receive(role, text),
            None => {
                self.hello_due = false;
                self.greet(text);
            }
        }
    }

    /// Token bucket; false when the page sends faster than any sane page would.
    fn admit(&mut self) -> bool {
        let limits = &self.hub.limits;
        let now = Instant::now();
        let refill = (now - self.refilled).as_secs_f64() * limits.messages_per_sec;
        self.tokens = (self.tokens + refill).min(limits.message_burst);
        self.refilled = now;
        if self.tokens < 1.0 {
            return false;
        }
        self.tokens -= 1.0;
        true
    }

    fn greet(&mut self, text: &str) {
        let address = self.shared.address;
        let hello = match parse_hello(text) {
            Ok(hello) => hello,
            Err(error) => {
                tracing::info!("invalid greeting from {address}: {error}");
                return self.shared.close("The greeting was not understood.");
            }
        };
        let (version, role) = match &hello {
            Hello::Receiver(hello) => (hello.v, PageRole::Receiver),
            Hello::Remote(hello) => (hello.v, PageRole::Remote),
        };
        if version != WEB_PROTOCOL_VERSION {
            return self.shared.close(BYE_RELOAD);
        }
        let taken = match hello {
            Hello::Receiver(hello) => {
                self.hub
                    .offer_receiver(hello, &self.shared, &self.user_agent)
            }
            Hello::Remote(hello) => self.hub.offer_remote(hello, &self.shared, &self.user_agent),
        };
        if !taken {
            return self.shared.close("Farscreen is still starting.");
        }
        self.role = Some(role);
    }

    fn receive(&mut self, role: PageRole, text: &str) {
        let parsed = match role {
            PageRole::Receiver => parse_receiver_message(text).map(|m| self.deliver_receiver(m)),
            PageRole::Remote => parse_remote_message(text).map(|m| self.deliver_remote(m)),
        };
        let Err(error) = parsed else {
            self.missed = 0;
            return;
        };
        tracing::info!("invalid message from {}: {error}", self.shared.address);
        self.invalid += 1;
        if self.invalid > self.hub.limits.max_invalid {
            return self.shared.close("Too many invalid messages.");
        }
        if role == PageRole::Remote
            && let Some(reply) = error.reply()
            && let Ok(text) = serde_json::to_string(&reply)
        {
            self.shared.send_text(text);
        }
    }

    /// Every checked message goes on, pongs included: the browser driver takes any message as a
    /// sign of life when a page's id shows up twice, as the TypeScript hub allowed.
    fn deliver_receiver(&self, message: ReceiverToServer) {
        if let Some(Inbox::Receiver(incoming)) = &*self.shared.incoming.borrow() {
            incoming.send(message);
        }
    }

    fn deliver_remote(&self, message: RemoteToServer) {
        if let Some(Inbox::Remote(incoming)) = &*self.shared.incoming.borrow() {
            incoming.send(message);
        }
    }

    fn ping(&mut self) {
        if self.missed >= self.hub.limits.max_missed_pings {
            tracing::info!("client {} stopped answering", self.shared.address);
            return self.shared.terminate();
        }
        self.missed += 1;
        self.shared.send_text(PING.to_owned());
    }
}

/// The sending side of a page, as the rest of the app sees it.
struct PageOut<Out> {
    shared: Rc<ClientShared>,
    _out: PhantomData<fn(Out)>,
}

impl<Out: Serialize> WebOut<Out> for PageOut<Out> {
    fn send(&self, message: Out) {
        if self.shared.ended.get() {
            return;
        }
        match serde_json::to_string(&message) {
            Ok(text) => self.shared.send_text(text),
            Err(error) => tracing::error!("a message for a page could not be written: {error}"),
        }
    }
    fn close(&self, reason: &str) {
        self.shared.close(reason);
    }
    fn is_open(&self) -> bool {
        !self.shared.ended.get()
    }
}
