//! One device that opened the receiver page, while it is open or within its grace period.

use crate::connection::Conn;
use farscreen_core::{HttpService, Lease, NetworkInfo, WallClock, WebOut};
use farscreen_model::{ReceiverHello, ReceiverPageCaps, ServerToReceiver};
use std::cell::{Cell, RefCell};
use std::net::IpAddr;
use std::rc::Rc;
use tokio::sync::oneshot;

/// The volume of a page, from 0 to 1.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Volume {
    pub level: f64,
    pub muted: bool,
}

/// The socket of a page that is attached now.
pub(crate) struct Client {
    /// Tells this socket from earlier and later ones of the same device.
    pub generation: u64,
    pub out: Rc<dyn WebOut<ServerToReceiver>>,
    /// Ends the task that reads what the page sends.
    pub reader: Lease,
}

/// A second socket presents the id of a page that is open: the open one gets a ping to answer.
/// Stays until the newcomer was let in or sent away, also after the decision.
pub(crate) struct Challenge {
    /// True lets the newcomer in.
    pub decide: Option<oneshot::Sender<bool>>,
    pub token: u64,
}

/// What a device needs from the rest of the program.
#[derive(Clone)]
pub(crate) struct Services {
    pub net: Rc<dyn NetworkInfo>,
    pub http: Rc<dyn HttpService>,
    pub clock: Rc<dyn WallClock>,
}

pub(crate) struct Device {
    /// The page's secret. Never leaves the driver.
    pub id: String,
    pub receiver_id: String,
    name: RefCell<String>,
    pub caps: RefCell<ReceiverPageCaps>,
    pub user_agent: RefCell<String>,
    pub client: RefCell<Option<Client>>,
    /// Of the latest socket; counts against the limit per address.
    pub address: Cell<Option<IpAddr>>,
    pub connection: RefCell<Option<Rc<Conn>>>,
    volume: Cell<Volume>,
    pub grace: RefCell<Option<Lease>>,
    pub challenge: RefCell<Option<Challenge>>,
    /// `connect` calls that wait for the page to come back; told false when it did not.
    pub waiting: RefCell<Vec<oneshot::Sender<bool>>>,
    services: Services,
}

impl Device {
    pub fn new(hello: &ReceiverHello, receiver_id: String, services: Services) -> Self {
        Self {
            id: hello.device_id.clone(),
            receiver_id,
            name: RefCell::new(hello.name.clone()),
            caps: RefCell::new(hello.caps.clone()),
            user_agent: RefCell::new(hello.user_agent.clone()),
            client: RefCell::default(),
            address: Cell::new(None),
            connection: RefCell::default(),
            volume: Cell::new(Volume {
                level: 1.0,
                muted: false,
            }),
            grace: RefCell::default(),
            challenge: RefCell::default(),
            waiting: RefCell::default(),
            services,
        }
    }

    pub fn name(&self) -> String {
        self.name.borrow().clone()
    }

    pub fn set_name(&self, name: String) {
        *self.name.borrow_mut() = name;
    }

    pub fn now_ms(&self) -> u64 {
        self.services.clock.now_ms()
    }

    /// The socket of the page, if one is attached.
    pub fn out(&self) -> Option<Rc<dyn WebOut<ServerToReceiver>>> {
        self.client.borrow().as_ref().map(|c| c.out.clone())
    }

    pub fn generation(&self) -> Option<u64> {
        self.client.borrow().as_ref().map(|c| c.generation)
    }

    pub fn connected(&self) -> bool {
        self.out().is_some_and(|out| out.is_open())
    }

    pub fn webrtc(&self) -> bool {
        self.caps.borrow().webrtc
    }

    pub fn volume(&self) -> Volume {
        self.volume.get()
    }

    pub fn set_volume(&self, volume: Volume) {
        self.volume.set(volume);
    }

    pub fn connection(&self) -> Option<Rc<Conn>> {
        self.connection.borrow().clone()
    }

    /// Goes nowhere while the page is away.
    pub fn send(&self, message: ServerToReceiver) {
        if let Some(out) = self.out() {
            out.send(message);
        }
    }

    /// The connection ended.
    pub fn released(&self, connection: &Conn) {
        let mine = self
            .connection
            .borrow()
            .as_ref()
            .is_some_and(|c| std::ptr::eq(Rc::as_ptr(c), connection));
        if mine {
            let gone = self.connection.borrow_mut().take();
            drop(gone);
        }
    }

    /// Turns a URL of our own server into a path, so the page uses the address it reached us at.
    pub fn local_url(&self, url: &str) -> String {
        let port = self.services.http.port();
        let ours = |host: &str| {
            host == "127.0.0.1"
                || host == "localhost"
                || self
                    .services
                    .net
                    .addresses()
                    .iter()
                    .any(|a| a.address.to_string() == host)
        };
        match split_http_url(url) {
            Some((host, url_port, rest)) if url_port == port && port != 0 && ours(&host) => rest,
            _ => url.to_owned(),
        }
    }
}

/// Host in lower case, port and path with query of an `http:` URL. `None` for anything else.
fn split_http_url(url: &str) -> Option<(String, u16, String)> {
    let scheme = url.get(..7)?;
    if !scheme.eq_ignore_ascii_case("http://") {
        return None;
    }
    let after = &url[7..];
    let end = after.find(['/', '?', '#']).unwrap_or(after.len());
    let (authority, rest) = after.split_at(end);
    // Without user and password.
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let (host, port) = if host_port.starts_with('[') {
        let close = host_port.find(']')?;
        let port = host_port[close + 1..].strip_prefix(':');
        (&host_port[..=close], port)
    } else {
        match host_port.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (host_port, None),
        }
    };
    let port = match port {
        None | Some("") => 80,
        Some(port) => port.parse().ok()?,
    };
    if host.is_empty() {
        return None;
    }
    let rest = rest.split('#').next().unwrap_or("");
    let path = if rest.starts_with('/') {
        rest.to_owned()
    } else {
        format!("/{rest}")
    };
    Some((host.to_ascii_lowercase(), port, path))
}

#[cfg(test)]
mod tests {
    use super::split_http_url;

    #[test]
    fn splits_urls_of_our_server() {
        let split = split_http_url;
        assert_eq!(
            split("http://127.0.0.1:4747/media/1/a.mp4?x=1#t"),
            Some(("127.0.0.1".into(), 4747, "/media/1/a.mp4?x=1".into()))
        );
        assert_eq!(
            split("HTTP://LocalHost/x"),
            Some(("localhost".into(), 80, "/x".into()))
        );
        assert_eq!(
            split("http://u:p@10.0.0.2:81?q"),
            Some(("10.0.0.2".into(), 81, "/?q".into()))
        );
        assert_eq!(
            split("http://[::1]:4747/a"),
            Some(("[::1]".into(), 4747, "/a".into()))
        );
        assert_eq!(split("https://127.0.0.1:4747/a"), None);
        assert_eq!(split("/media/1/a.mp4"), None);
        assert_eq!(split("http://127.0.0.1:x/a"), None);
    }
}
