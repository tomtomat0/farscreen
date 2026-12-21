//! Fan-out of one endless stream to HTTP clients, each starting at a key frame.
//!
//! Every client reads from its own queue, which counts the bytes the server has not taken yet.
//! A client further behind than about six seconds of the stream is dropped: queueing more would
//! only add delay and memory.

use crate::packets::Packet;
use crate::web::{other_method, peer_address, put, resume_offset, status};
use bytes::Bytes;
use farscreen_core::{Body, EventSender, HttpReply, HttpRequest, LiveStreamEvent};
use futures_util::Stream;
use http::header::{self, HeaderValue};
use http::{Method, StatusCode};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::io;
use std::net::IpAddr;
use std::pin::Pin;
use std::rc::{Rc, Weak};
use std::task::{Context, Poll, Waker};

/// A kept group of pictures larger than this is given up; new clients wait for the next key frame.
const MAX_GOP_BYTES: usize = 32 * 1024 * 1024;
/// Smallest backlog that makes a client too slow.
const MIN_BACKLOG: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QueueState {
    Open,
    /// Ends after what is queued.
    Ending,
    /// Ends with an error at once.
    Failed,
    Done,
}

struct Queue {
    parts: VecDeque<Bytes>,
    bytes: usize,
    state: QueueState,
    waker: Option<Waker>,
    /// The server dropped the body.
    gone: bool,
}

impl Queue {
    fn push(&mut self, data: Bytes) {
        if self.state != QueueState::Open || data.is_empty() {
            return;
        }
        self.bytes += data.len();
        self.parts.push_back(data);
        self.wake();
    }

    fn end(&mut self, state: QueueState) {
        if self.state == QueueState::Open {
            self.state = state;
        }
        if state == QueueState::Failed {
            self.parts.clear();
            self.bytes = 0;
        }
        self.wake();
    }

    fn wake(&mut self) {
        if let Some(waker) = self.waker.take() {
            waker.wake();
        }
    }
}

struct Client {
    id: u64,
    address: IpAddr,
    /// Header and first group of pictures were queued.
    started: bool,
    queue: Rc<RefCell<Queue>>,
}

struct Inner {
    clients: Vec<Client>,
    header: Option<Bytes>,
    gop: Vec<Bytes>,
    gop_bytes: usize,
    have_start: bool,
    closed: bool,
    backlog_limit: usize,
    next_id: u64,
    events: EventSender<LiveStreamEvent>,
}

/// The live endpoint of one stream.
#[derive(Clone)]
pub struct Broadcaster(Rc<RefCell<Inner>>);

impl Broadcaster {
    /// Reports clients, fetches and reloads through `events`.
    pub fn new(events: EventSender<LiveStreamEvent>) -> Self {
        Self(Rc::new(RefCell::new(Inner {
            clients: Vec::new(),
            header: None,
            gop: Vec::new(),
            gop_bytes: 0,
            have_start: false,
            closed: false,
            backlog_limit: MIN_BACKLOG,
            next_id: 0,
            events,
        })))
    }

    /// Clients now.
    pub fn count(&self) -> usize {
        self.0.borrow().clients.len()
    }

    /// Receivers that fall this far behind are disconnected: about six seconds of the stream.
    pub fn set_bitrate(&self, kbps: u32) {
        let six_seconds = u64::from(kbps) * 1000 * 6 / 8;
        let limit = usize::try_from(six_seconds).unwrap_or(usize::MAX);
        self.0.borrow_mut().backlog_limit = limit.max(MIN_BACKLOG);
    }

    /// A new stream header. Unless `compatible`, clients that already play end and are told to
    /// load again.
    pub fn set_header(&self, header: Option<Bytes>, compatible: bool) {
        let mut inner = self.0.borrow_mut();
        inner.header = header;
        inner.gop.clear();
        inner.gop_bytes = 0;
        inner.have_start = false;
        if compatible {
            return;
        }
        // Clients still waiting for their first picture get the new stream.
        let started: Vec<u64> = (inner.clients.iter())
            .filter(|c| c.started)
            .map(|c| c.id)
            .collect();
        for id in &started {
            inner.drop_client(*id, false);
        }
        if !started.is_empty() {
            inner.events.send(LiveStreamEvent::Reload(None));
        }
    }

    /// Sends a packet to every client that has begun; a packet that starts a group of pictures
    /// begins those that wait.
    pub fn push(&self, packet: &Packet) {
        let mut inner = self.0.borrow_mut();
        if inner.closed {
            return;
        }
        inner.prune();
        if packet.start {
            inner.gop.clear();
            inner.gop_bytes = 0;
            inner.have_start = true;
        }
        if inner.have_start {
            inner.gop.push(packet.data.clone());
            inner.gop_bytes += packet.data.len();
            if inner.gop_bytes > MAX_GOP_BYTES {
                inner.gop.clear();
                inner.gop_bytes = 0;
                inner.have_start = false;
            }
        }
        let limit = inner.backlog_limit + inner.gop_bytes;
        let mut slow = Vec::new();
        let mut begin = Vec::new();
        for client in &inner.clients {
            if !client.started {
                if packet.start {
                    begin.push(client.id);
                }
                continue;
            }
            let mut queue = client.queue.borrow_mut();
            if queue.bytes > limit {
                slow.push((client.id, client.address));
                continue;
            }
            queue.push(packet.data.clone());
        }
        for id in begin {
            inner.begin(id);
        }
        for (id, address) in slow {
            inner.drop_client(id, true);
            inner.events.send(LiveStreamEvent::Reload(Some(address)));
        }
    }

    /// Answers a request for the stream.
    pub fn handle(&self, request: &HttpRequest, mime: &str) -> HttpReply {
        if let Some(reply) = other_method(request) {
            return reply;
        }
        let address = peer_address(request);
        let mut inner = self.0.borrow_mut();
        inner.events.send(LiveStreamEvent::Fetched(address));
        if resume_offset(request).is_some_and(|from| from > 0) {
            // Resuming in the middle is impossible; a fresh stream would be taken for the
            // missing part.
            let mut reply = status(request, StatusCode::RANGE_NOT_SATISFIABLE);
            put(&mut reply.headers, header::CONTENT_RANGE, "bytes */*");
            put(&mut reply.headers, header::CONNECTION, "close");
            return reply;
        }
        if inner.closed {
            return status(request, StatusCode::NOT_FOUND);
        }
        let mut reply = status(request, StatusCode::OK);
        put(&mut reply.headers, header::CONTENT_TYPE, mime);
        put(&mut reply.headers, header::ACCEPT_RANGES, "none");
        // The end of the body is the end of the connection: some TVs cannot read chunked
        // encoding. The server writes the head accordingly for `Body::Live`.
        reply
            .headers
            .insert(header::CONNECTION, HeaderValue::from_static("close"));
        if request.method == Method::HEAD {
            return reply;
        }
        let id = inner.next_id;
        inner.next_id += 1;
        let queue = Rc::new(RefCell::new(Queue {
            parts: VecDeque::new(),
            bytes: 0,
            state: QueueState::Open,
            waker: None,
            gone: false,
        }));
        inner.clients.push(Client {
            id,
            address,
            started: false,
            queue: queue.clone(),
        });
        let count = inner.clients.len();
        inner.events.send(LiveStreamEvent::Clients(count));
        if inner.have_start {
            inner.begin(id);
        }
        reply.body = Body::Live(Box::pin(ClientBody {
            queue,
            owner: Rc::downgrade(&self.0),
            id,
        }));
        reply
    }

    /// Ends every client after what it has queued. Nothing is served afterwards.
    pub fn close(&self) {
        let mut inner = self.0.borrow_mut();
        if inner.closed {
            return;
        }
        inner.closed = true;
        let ids: Vec<u64> = inner.clients.iter().map(|c| c.id).collect();
        for id in ids {
            inner.drop_client(id, false);
        }
        inner.gop.clear();
        inner.gop_bytes = 0;
        inner.header = None;
    }
}

impl Inner {
    fn begin(&mut self, id: u64) {
        let Some(client) = self.clients.iter_mut().find(|c| c.id == id) else {
            return;
        };
        client.started = true;
        let mut queue = client.queue.borrow_mut();
        if let Some(header) = &self.header {
            queue.push(header.clone());
        }
        for part in &self.gop {
            queue.push(part.clone());
        }
    }

    /// `hard`: at once, with an error. Otherwise after what is queued.
    fn drop_client(&mut self, id: u64, hard: bool) {
        let Some(index) = self.clients.iter().position(|c| c.id == id) else {
            return;
        };
        let client = self.clients.remove(index);
        let state = if hard {
            QueueState::Failed
        } else {
            QueueState::Ending
        };
        client.queue.borrow_mut().end(state);
        self.events
            .send(LiveStreamEvent::Clients(self.clients.len()));
    }

    /// Forgets clients whose body went while the broadcaster was busy.
    fn prune(&mut self) {
        let before = self.clients.len();
        self.clients.retain(|c| !c.queue.borrow().gone);
        if self.clients.len() != before {
            self.events
                .send(LiveStreamEvent::Clients(self.clients.len()));
        }
    }
}

/// What the server reads for one client.
struct ClientBody {
    queue: Rc<RefCell<Queue>>,
    owner: Weak<RefCell<Inner>>,
    id: u64,
}

impl Stream for ClientBody {
    type Item = io::Result<Bytes>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let mut queue = self.queue.borrow_mut();
        if let Some(part) = queue.parts.pop_front() {
            queue.bytes -= part.len();
            return Poll::Ready(Some(Ok(part)));
        }
        match queue.state {
            QueueState::Open => {
                queue.waker = Some(cx.waker().clone());
                Poll::Pending
            }
            QueueState::Ending | QueueState::Done => {
                queue.state = QueueState::Done;
                Poll::Ready(None)
            }
            QueueState::Failed => {
                queue.state = QueueState::Done;
                let error = io::Error::other("the receiver fell too far behind");
                Poll::Ready(Some(Err(error)))
            }
        }
    }
}

impl Drop for ClientBody {
    fn drop(&mut self) {
        let mut queue = self.queue.borrow_mut();
        queue.gone = true;
        queue.parts.clear();
        queue.bytes = 0;
        drop(queue);
        let Some(owner) = self.owner.upgrade() else {
            return;
        };
        // Busy only if dropped from inside the broadcaster; then the next push forgets it.
        if let Ok(mut inner) = owner.try_borrow_mut()
            && let Some(index) = inner.clients.iter().position(|c| c.id == self.id)
        {
            inner.clients.remove(index);
            let count = inner.clients.len();
            inner.events.send(LiveStreamEvent::Clients(count));
        }
    }
}
