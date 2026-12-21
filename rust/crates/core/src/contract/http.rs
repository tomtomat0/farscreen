//! The HTTP server and the pages connected to it.

use crate::{Event, EventStream, Lease, Result, Task};
use bytes::Bytes;
use farscreen_model::{
    ReceiverHello, ReceiverToServer, RemoteHello, RemoteToServer, ServerToReceiver, ServerToRemote,
};
use futures_util::Stream;
use http::{HeaderMap, Method, StatusCode, Uri};
use std::fmt;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::pin::Pin;
use std::rc::Rc;

/// Request bodies are never read: a request with one gets 413 before any handler sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct HttpRequest {
    pub method: Method,
    pub uri: Uri,
    pub headers: HeaderMap,
    pub remote: SocketAddr,
}

/// `HeaderMap` keeps names in lower case. How they are written on the wire is up to the server.
#[derive(Debug)]
pub struct HttpReply {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Body,
}

impl HttpReply {
    pub fn new(status: StatusCode, body: Body) -> Self {
        Self {
            status,
            headers: HeaderMap::new(),
            body,
        }
    }
}

pub type ByteStream = Pin<Box<dyn Stream<Item = io::Result<Bytes>>>>;

pub enum Body {
    Empty,
    Full(Bytes),
    /// A known length: files and ranges.
    Sized {
        length: u64,
        data: ByteStream,
    },
    /// No `Content-Length` and no chunked encoding; the connection closes at the end.
    Live(ByteStream),
}

impl fmt::Debug for Body {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("Empty"),
            Self::Full(data) => write!(f, "Full({} bytes)", data.len()),
            Self::Sized { length, .. } => write!(f, "Sized({length} bytes)"),
            Self::Live(_) => f.write_str("Live"),
        }
    }
}

/// Dropping the returned task means that the client is gone.
pub type HttpHandler = Rc<dyn Fn(HttpRequest) -> Task<Result<HttpReply>>>;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct PublishOptions {
    pub mime: String,
    /// File name in the URL. Some receivers look at its extension.
    pub name: Option<String>,
    /// Sent with every answer for this file, for example `contentFeatures.dlna.org`.
    pub headers: HeaderMap,
}

/// Dropping it withdraws the URL and cuts running transfers.
#[derive(Debug)]
pub struct Published {
    /// Begins with a slash. Goes behind [`HttpService::base_url_for`].
    pub path: String,
    pub lease: Lease,
}

pub trait HttpService {
    /// 0 while the server is stopped.
    fn port(&self) -> u16;
    /// The server as `remote` reaches it, without a slash at the end.
    fn base_url_for(&self, remote: Option<IpAddr>) -> String;
    /// The longest prefix that fits a path gets the request.
    fn route(&self, prefix: &str, handler: HttpHandler) -> Lease;
    fn publish_file(&self, path: &Path, options: PublishOptions) -> Published;
    fn publish_bytes(&self, data: Bytes, options: PublishOptions) -> Published;
}

/// A page that said hello over its WebSocket.
pub struct WebClient<In: Event, Out> {
    pub id: String,
    pub remote: IpAddr,
    pub user_agent: String,
    pub out: Rc<dyn WebOut<Out>>,
    /// Ends when the page is gone. The hub answers pings itself and limits the rate. Pongs are
    /// passed on: browser tells by them which tab is alive, and the remote service ignores them.
    pub incoming: EventStream<In>,
}

pub trait WebOut<Out> {
    /// Goes nowhere when the page is gone.
    fn send(&self, message: Out);
    fn close(&self, reason: &str);
    fn is_open(&self) -> bool;
}

pub type ReceiverPage = WebClient<ReceiverToServer, ServerToReceiver>;
pub type RemotePage = WebClient<RemoteToServer, ServerToRemote>;

impl Event for ReceiverToServer {}
impl Event for RemoteToServer {}

/// Hands over every page that connects. Origin and hello are checked by then; whether a phone may
/// come in is for the remote service to decide.
pub trait WebHub {
    /// Pages that offer to be a receiver. `None` when somebody has taken them already.
    fn receivers(&self) -> Option<EventStream<(ReceiverHello, ReceiverPage)>>;
    /// Phones. `None` when somebody has taken them already.
    fn remotes(&self) -> Option<EventStream<(RemoteHello, RemotePage)>>;
}
