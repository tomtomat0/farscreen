use crate::{
    Body, EventSender, EventStream, HttpHandler, HttpReply, HttpRequest, HttpService, Lease,
    PublishOptions, Published, ReceiverPage, RemotePage, Result, WebClient, WebHub, WebOut, events,
};
use bytes::{Bytes, BytesMut};
use farscreen_model::{
    ErrorCode, FarscreenError, ReceiverHello, ReceiverToServer, RemoteHello, RemoteToServer,
    ServerToReceiver, ServerToRemote,
};
use futures_util::StreamExt;
use http::{HeaderMap, Method, StatusCode};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::io;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// Address that requests and pages come from.
pub const VISITOR: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 1, 50));

#[derive(Clone)]
pub enum FakeContent {
    File(PathBuf),
    Bytes(Bytes),
}

/// Routes requests without a network.
pub struct FakeHttp {
    pub port: Cell<u16>,
    inner: Rc<HttpInner>,
}

#[derive(Default)]
struct HttpInner {
    routes: RefCell<Vec<(String, HttpHandler)>>,
    published: RefCell<BTreeMap<String, (FakeContent, PublishOptions)>>,
    count: Cell<u32>,
}

impl FakeHttp {
    pub fn new() -> Rc<Self> {
        Rc::new(Self {
            port: Cell::new(4747),
            inner: Rc::default(),
        })
    }

    /// Sends a GET to the handler of the longest prefix that fits.
    pub async fn get(&self, uri: &str) -> Result<HttpReply> {
        self.request(Method::GET, uri, HeaderMap::new()).await
    }

    pub async fn request(
        &self,
        method: Method,
        uri: &str,
        headers: HeaderMap,
    ) -> Result<HttpReply> {
        let uri: http::Uri = uri.parse().map_err(|error| {
            FarscreenError::new(ErrorCode::Invalid, "Not a URI.").with_source(error)
        })?;
        let handler = {
            let routes = self.inner.routes.borrow();
            let fitting = routes.iter().filter(|r| uri.path().starts_with(&r.0));
            fitting.max_by_key(|r| r.0.len()).map(|r| r.1.clone())
        };
        let Some(handler) = handler else {
            return Ok(HttpReply::new(StatusCode::NOT_FOUND, Body::Empty));
        };
        handler(HttpRequest {
            method,
            uri,
            headers,
            remote: (VISITOR, 50_000).into(),
        })
        .await
    }

    /// Paths published now, with what is behind them.
    pub fn published(&self) -> BTreeMap<String, (FakeContent, PublishOptions)> {
        self.inner.published.borrow().clone()
    }

    fn publish(&self, content: FakeContent, options: PublishOptions) -> Published {
        let inner = self.inner.clone();
        inner.count.set(inner.count.get() + 1);
        let name = options.name.as_deref().unwrap_or("file");
        let path = format!("/media/{}/{name}", inner.count.get());
        let all = &inner.published;
        all.borrow_mut().insert(path.clone(), (content, options));
        let key = path.clone();
        Published {
            path,
            lease: Lease::new(move || drop(inner.published.borrow_mut().remove(&key))),
        }
    }
}

impl HttpService for FakeHttp {
    fn port(&self) -> u16 {
        self.port.get()
    }
    fn base_url_for(&self, _remote: Option<IpAddr>) -> String {
        format!("http://127.0.0.1:{}", self.port.get())
    }
    fn route(&self, prefix: &str, handler: HttpHandler) -> Lease {
        let (inner, prefix) = (self.inner.clone(), prefix.to_owned());
        let routes = &inner.routes;
        routes.borrow_mut().push((prefix, handler.clone()));
        Lease::new(move || {
            let mut routes = inner.routes.borrow_mut();
            routes.retain(|r| !Rc::ptr_eq(&r.1, &handler));
        })
    }
    fn publish_file(&self, path: &Path, options: PublishOptions) -> Published {
        self.publish(FakeContent::File(path.to_owned()), options)
    }
    fn publish_bytes(&self, data: Bytes, options: PublishOptions) -> Published {
        self.publish(FakeContent::Bytes(data), options)
    }
}

/// The whole body, for answers that end.
pub async fn read_body(body: Body) -> io::Result<Bytes> {
    let mut stream = match body {
        Body::Empty => return Ok(Bytes::new()),
        Body::Full(data) => return Ok(data),
        Body::Sized { data, .. } | Body::Live(data) => data,
    };
    let mut all = BytesMut::new();
    while let Some(part) = stream.next().await {
        all.extend_from_slice(&part?);
    }
    Ok(all.freeze())
}

/// A hub without sockets, where the test lets pages in.
pub struct FakeHub {
    receivers: EventSender<(ReceiverHello, ReceiverPage)>,
    remotes: EventSender<(RemoteHello, RemotePage)>,
    receiver_stream: Cell<Option<EventStream<(ReceiverHello, ReceiverPage)>>>,
    remote_stream: Cell<Option<EventStream<(RemoteHello, RemotePage)>>>,
    count: Cell<u32>,
}

impl FakeHub {
    pub fn new() -> Rc<Self> {
        let (receivers, receiver_stream) = events();
        let (remotes, remote_stream) = events();
        Rc::new(Self {
            receivers,
            remotes,
            receiver_stream: Cell::new(Some(receiver_stream)),
            remote_stream: Cell::new(Some(remote_stream)),
            count: Cell::new(0),
        })
    }

    /// A page connects that offers to be a receiver.
    pub fn receiver(
        &self,
        hello: ReceiverHello,
    ) -> Rc<FakePage<ReceiverToServer, ServerToReceiver>> {
        let (page, client) = self.page();
        self.receivers.send((hello, client));
        page
    }

    /// A phone connects.
    pub fn remote(&self, hello: RemoteHello) -> Rc<FakePage<RemoteToServer, ServerToRemote>> {
        let (page, client) = self.page();
        self.remotes.send((hello, client));
        page
    }

    fn page<In: crate::Event, Out: 'static>(&self) -> (Rc<FakePage<In, Out>>, WebClient<In, Out>) {
        self.count.set(self.count.get() + 1);
        let (say, incoming) = events();
        let page = Rc::new(FakePage {
            sent: RefCell::default(),
            closed: RefCell::default(),
            say: RefCell::new(Some(say)),
        });
        let client = WebClient {
            id: format!("page-{}", self.count.get()),
            remote: VISITOR,
            user_agent: "test".into(),
            out: page.clone(),
            incoming,
        };
        (page, client)
    }
}

impl WebHub for FakeHub {
    fn receivers(&self) -> Option<EventStream<(ReceiverHello, ReceiverPage)>> {
        self.receiver_stream.take()
    }
    fn remotes(&self) -> Option<EventStream<(RemoteHello, RemotePage)>> {
        self.remote_stream.take()
    }
}

/// The far end of a connected page.
pub struct FakePage<In: crate::Event, Out> {
    /// What the app sent to the page.
    pub sent: RefCell<Vec<Out>>,
    /// Why the app closed the connection.
    pub closed: RefCell<Option<String>>,
    say: RefCell<Option<EventSender<In>>>,
}

impl<In: crate::Event, Out> FakePage<In, Out> {
    pub fn say(&self, message: In) {
        if let Some(say) = &*self.say.borrow() {
            say.send(message);
        }
    }

    /// The page goes away.
    pub fn leave(&self) {
        let say = self.say.borrow_mut().take();
        drop(say);
    }
}

impl<In: crate::Event, Out> WebOut<Out> for FakePage<In, Out> {
    fn send(&self, message: Out) {
        if self.is_open() {
            self.sent.borrow_mut().push(message);
        }
    }
    fn close(&self, reason: &str) {
        if self.is_open() {
            *self.closed.borrow_mut() = Some(reason.to_owned());
            self.leave();
        }
    }
    fn is_open(&self) -> bool {
        self.say.borrow().is_some()
    }
}
