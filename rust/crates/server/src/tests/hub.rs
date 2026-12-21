//! Ported from test/server/hub.test.ts. "host and origin rules" is in `origin.rs`. "message
//! validation rebuilds known fields and rejects the rest" tests model's validation, which is
//! model's own (`farscreen_model::validate`), so it is not repeated here.

use super::{LOOPBACK, Rig, until};
use crate::HubLimits;
use farscreen_core::testing::{receiver_hello, remote_hello};
use farscreen_core::{Lease, WebHub, spawn_logged, spawn_scoped};
use farscreen_model::{BYE_RELOAD, BYE_SHUTDOWN, ReceiverToServer};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

const DEVICE: &str = "device-0123456789abcdef";

/// A scripted web page: collects messages and answers pings unless told not to.
struct Page {
    out: mpsc::UnboundedSender<Message>,
    messages: Rc<RefCell<Vec<Value>>>,
    closed: Rc<Cell<bool>>,
    answer_pings: Rc<Cell<bool>>,
    /// Dropping the page cuts its connection, like `terminate()` in `ws`.
    _task: Lease,
}

impl Page {
    /// Connects; `Err` holds the status of a refused upgrade.
    async fn open(port: u16, origin: Option<&str>, host: Option<&str>) -> Result<Self, u16> {
        let mut request = format!("ws://127.0.0.1:{port}/ws")
            .into_client_request()
            .unwrap();
        if let Some(origin) = origin {
            request
                .headers_mut()
                .insert("origin", origin.parse().unwrap());
        }
        if let Some(host) = host {
            request.headers_mut().insert("host", host.parse().unwrap());
        }
        let stream = TcpStream::connect((LOOPBACK, port)).await.unwrap();
        let ws = match tokio_tungstenite::client_async(request, stream).await {
            Ok((ws, _)) => ws,
            Err(tokio_tungstenite::tungstenite::Error::Http(answer)) => {
                return Err(answer.status().as_u16());
            }
            Err(error) => panic!("{error}"),
        };
        let (out, mut outgoing) = mpsc::unbounded_channel::<Message>();
        let messages: Rc<RefCell<Vec<Value>>> = Rc::default();
        let closed: Rc<Cell<bool>> = Rc::default();
        let answer = Rc::new(Cell::new(true));
        let (pings, seen, ended) = (answer.clone(), messages.clone(), closed.clone());
        let sender = out.clone();
        let task = spawn_scoped("test page", async move {
            let (mut sink, mut stream) = ws.split();
            loop {
                tokio::select! {
                    message = outgoing.recv() => match message {
                        Some(message) => {
                            if sink.send(message).await.is_err() {
                                break;
                            }
                        }
                        None => {
                            let _ = sink.close().await;
                            break;
                        }
                    },
                    frame = stream.next() => match frame {
                        Some(Ok(Message::Text(text))) => {
                            let value: Value = serde_json::from_str(text.as_str()).unwrap();
                            if value["t"] == "ping" && answer.get() {
                                let _ = out.send(Message::text(json!({ "t": "pong" }).to_string()));
                            } else {
                                messages.borrow_mut().push(value);
                            }
                        }
                        Some(Ok(_)) => {}
                        Some(Err(_)) | None => break,
                    },
                }
            }
            closed.set(true);
            Ok(())
        });
        Ok(Self {
            out: sender,
            messages: seen,
            closed: ended,
            answer_pings: pings,
            _task: task,
        })
    }

    fn send(&self, value: Value) {
        let _ = self.out.send(Message::text(value.to_string()));
    }

    fn send_raw(&self, message: Message) {
        let _ = self.out.send(message);
    }

    /// Waits for the next message of type `t` and takes it.
    async fn next(&self, t: &str) -> Value {
        let mut found = None;
        until(|| {
            let mut messages = self.messages.borrow_mut();
            if let Some(i) = messages.iter().position(|m| m["t"] == t) {
                found = Some(messages.remove(i));
            }
            found.is_some()
        })
        .await;
        found.unwrap()
    }

    async fn closed(&self) {
        until(|| self.closed.get()).await;
    }
}

fn hello(v: u32) -> Value {
    let mut hello = serde_json::to_value(receiver_hello(DEVICE)).unwrap();
    hello["t"] = json!("hello");
    hello["v"] = json!(v);
    hello
}

#[tokio::test(flavor = "local")]
async fn upgrades_from_foreign_origins_or_names_are_refused() {
    let rig = Rig::start(|_| {}).await;
    let _receivers = rig.server.hub().receivers();
    let port = rig.port();
    let foreign_host = format!("evil.example:{port}");
    let foreign_origin = format!("http://evil.example:{port}");
    for (origin, host) in [
        (Some("http://evil.example"), None),
        (Some("null"), None),
        (Some(foreign_origin.as_str()), Some(foreign_host.as_str())),
    ] {
        let refused = Page::open(port, origin, host).await;
        assert_eq!(refused.err(), Some(403), "{origin:?} {host:?}");
    }
    let own = format!("http://127.0.0.1:{port}");
    let good = Page::open(port, Some(&own), None).await.ok().unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!good.closed.get());
}

#[tokio::test(flavor = "local")]
async fn greeting_rules_version_check_and_dispatch() {
    let rig = Rig::start(|o| o.hub.hello = Duration::from_millis(100)).await;
    let port = rig.port();
    let hub = rig.server.hub();
    let mut receivers = hub.receivers().unwrap();
    assert!(hub.receivers().is_none(), "taken once");
    let seen = Rc::new(RefCell::new(Vec::<String>::new()));
    let closes = Rc::new(Cell::new(0));
    let (seen2, closes2) = (seen.clone(), closes.clone());
    spawn_logged("test receivers", async move {
        while let Some((hello, mut page)) = receivers.recv().await {
            seen2.borrow_mut().push(hello.device_id.clone());
            page.out.send(farscreen_model::ServerToReceiver::Idle);
            let (seen, closes) = (seen2.clone(), closes2.clone());
            spawn_logged("test page messages", async move {
                while let Some(message) = page.incoming.recv().await {
                    let name = match message {
                        ReceiverToServer::Leave { .. } => "leave",
                        ReceiverToServer::Pong => "pong",
                        _ => "other",
                    };
                    seen.borrow_mut().push(name.into());
                }
                closes.set(closes.get() + 1);
                Ok(())
            });
        }
        Ok(())
    });

    let silent = Page::open(port, None, None).await.ok().unwrap();
    silent.closed().await;

    // Nobody took the phones.
    let no_handler = Page::open(port, None, None).await.ok().unwrap();
    no_handler.send(json!({ "t": "hello", "role": "remote", "v": 1, "name": "Phone" }));
    let bye = no_handler.next("bye").await;
    assert!(
        bye["reason"].as_str().unwrap().contains("still starting"),
        "{bye}"
    );

    let old = Page::open(port, None, None).await.ok().unwrap();
    old.send(hello(0));
    assert_eq!(old.next("bye").await["reason"], BYE_RELOAD);

    let page = Page::open(port, None, None).await.ok().unwrap();
    page.send(hello(1));
    page.next("idle").await;
    // The greeting deadline no longer applies.
    tokio::time::sleep(Duration::from_millis(150)).await;
    page.send_raw(Message::text("garbage"));
    page.send(json!({ "t": "pong" }));
    page.send(json!({ "t": "leave", "sessionId": "s" }));
    until(|| seen.borrow().iter().any(|s| s == "leave")).await;
    drop(page);
    until(|| closes.get() == 1).await;
    // Pongs go on like any message: the browser driver takes them as a sign of life.
    assert_eq!(*seen.borrow(), [DEVICE, "pong", "leave"]);
}

#[tokio::test(flavor = "local")]
async fn limits_size_rate_invalid_messages_binary_connections_per_address() {
    let rig = Rig::start(|o| {
        o.hub = HubLimits {
            max_payload: 2000,
            message_burst: 30.0,
            messages_per_sec: 1.0,
            max_invalid: 3,
            max_per_address: 2,
            ..HubLimits::default()
        }
    })
    .await;
    let port = rig.port();
    let _receivers = rig.server.hub().receivers();
    let join = || async {
        let page = Page::open(port, None, None).await.ok().unwrap();
        page.send(hello(1));
        page
    };
    let big = join().await;
    big.send(json!({ "t": "rename", "name": "x".repeat(5000) }));
    big.closed().await;

    let fast = join().await;
    for _ in 0..40 {
        fast.send(json!({ "t": "pong" }));
    }
    let bye = fast.next("bye").await;
    assert!(
        bye["reason"]
            .as_str()
            .unwrap()
            .contains("Too many messages"),
        "{bye}"
    );

    let junk = join().await;
    for _ in 0..5 {
        junk.send(json!({ "t": "nope" }));
    }
    let bye = junk.next("bye").await;
    assert!(bye["reason"].as_str().unwrap().contains("invalid"), "{bye}");

    let binary = join().await;
    binary.send_raw(Message::binary(vec![1, 2, 3]));
    let bye = binary.next("bye").await;
    assert!(bye["reason"].as_str().unwrap().contains("Binary"), "{bye}");
    for page in [&fast, &junk, &binary] {
        page.closed().await;
    }

    let a = join().await;
    let b = join().await;
    until(|| rig.server.hub().connected() == 2).await;
    assert_eq!(Page::open(port, None, None).await.err(), Some(503));
    drop((a, b));
}

#[tokio::test(flavor = "local")]
async fn pings_keep_live_pages_and_drop_dead_ones_stop_says_goodbye() {
    let rig = Rig::start(|o| {
        o.hub.ping = Duration::from_millis(30);
        o.hub.max_missed_pings = 3;
    })
    .await;
    let mut receivers = rig.server.hub().receivers().unwrap();
    let closed = Rc::new(Cell::new(0));
    let counter = closed.clone();
    spawn_logged("test receivers", async move {
        while let Some((_hello, mut page)) = receivers.recv().await {
            let counter = counter.clone();
            spawn_logged("test page", async move {
                while page.incoming.recv().await.is_some() {}
                counter.set(counter.get() + 1);
                Ok(())
            });
        }
        Ok(())
    });
    let live = Page::open(rig.port(), None, None).await.ok().unwrap();
    live.send(hello(1));
    let dead = Page::open(rig.port(), None, None).await.ok().unwrap();
    dead.answer_pings.set(false);
    dead.send(hello(1));
    dead.closed().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!live.closed.get());
    until(|| closed.get() == 1).await;
    rig.server.stop().await;
    assert_eq!(live.next("bye").await["reason"], BYE_SHUTDOWN);
    until(|| closed.get() == 2).await;
}

#[tokio::test(flavor = "local")]
async fn a_phone_gets_an_answer_to_a_command_it_may_not_send() {
    let rig = Rig::start(|_| {}).await;
    let mut remotes = rig.server.hub().remotes().unwrap();
    let held = Rc::new(RefCell::new(Vec::new()));
    let keep = held.clone();
    spawn_logged("test remotes", async move {
        while let Some((_hello, page)) = remotes.recv().await {
            keep.borrow_mut().push(page);
        }
        Ok(())
    });
    let phone = Page::open(rig.port(), None, None).await.ok().unwrap();
    let mut hello = serde_json::to_value(remote_hello(Some("key"), None)).unwrap();
    hello["t"] = json!("hello");
    phone.send(hello);
    until(|| held.borrow().len() == 1).await;
    phone.send(json!({ "t": "command", "id": 7, "command": { "type": "app.quit" } }));
    let result = phone.next("result").await;
    assert_eq!(result["id"], 7);
    assert_eq!(result["result"]["ok"], false);
    assert_eq!(result["result"]["errorCode"], "invalid");
    let page = held.borrow_mut().remove(0);
    page.out.close("bye now");
    assert_eq!(phone.next("bye").await["reason"], "bye now");
    phone.closed().await;
}

#[tokio::test(flavor = "local")]
async fn the_upgrade_answer_is_spelled_as_ws_wrote_it() {
    let rig = Rig::start(|_| {}).await;
    let request = "GET /ws HTTP/1.1\r\nHost: 127.0.0.1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
                   Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n";
    let mut stream = TcpStream::connect((LOOPBACK, rig.port())).await.unwrap();
    tokio::io::AsyncWriteExt::write_all(&mut stream, request.as_bytes())
        .await
        .unwrap();
    let mut head = vec![0; 1024];
    let n = tokio::io::AsyncReadExt::read(&mut stream, &mut head)
        .await
        .unwrap();
    let head = String::from_utf8_lossy(&head[..n]);
    let expected = "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
                    Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\r\n";
    assert_eq!(head, expected);
    let refused = super::exchange(rig.port(), b"GET /other HTTP/1.1\r\nHost: 127.0.0.1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n").await;
    let expected = "HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n";
    assert_eq!(String::from_utf8_lossy(&refused), expected);
}

/// The hub's half of "over a real WebSocket" in `test/server/browser-driver.test.ts`: what the
/// browser driver relies on, with a real page connection. The driver itself is not a dependency
/// of this crate.
#[tokio::test(flavor = "local")]
async fn over_a_real_websocket() {
    let rig = Rig::start(|o| o.hub.ping = Duration::from_millis(100)).await;
    let port = rig.port();
    let mut receivers = rig.server.hub().receivers().unwrap();
    let own = format!("http://127.0.0.1:{port}");
    let page = Page::open(port, Some(&own), None).await.ok().unwrap();
    page.send(hello(1));
    let (hello, mut client) = receivers.recv().await.unwrap();
    assert_eq!(hello.device_id, DEVICE);
    assert_eq!(client.remote, LOOPBACK);
    assert!(client.out.is_open());

    client.out.send(farscreen_model::ServerToReceiver::Idle);
    page.next("idle").await;
    page.send(json!({ "t": "leave", "sessionId": "s1" }));
    let mut pongs = 0;
    let mut left = false;
    while pongs < 2 || !left {
        match tokio::time::timeout(Duration::from_secs(3), client.incoming.recv()).await {
            Ok(Some(ReceiverToServer::Pong)) => pongs += 1,
            Ok(Some(ReceiverToServer::Leave { session_id })) => {
                assert_eq!(session_id, "s1");
                left = true;
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    client.out.close("Replaced by another page.");
    assert_eq!(
        page.next("bye").await["reason"],
        "Replaced by another page."
    );
    page.closed().await;
    assert!(!client.out.is_open());
    let ended = tokio::time::timeout(Duration::from_secs(3), async {
        while client.incoming.recv().await.is_some() {}
    });
    ended.await.expect("incoming ends with the page");
}

/// Review of wave B2: pages are counted from the moment their upgrade is accepted, so that a
/// burst of upgrades cannot pass the limits before the first of them is served.
#[tokio::test(flavor = "local")]
async fn a_burst_of_upgrades_stays_within_the_limits() {
    let rig = Rig::start(|o| o.hub.max_per_address = 2).await;
    let port = rig.port();
    let request = format!(
        "GET /ws HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    let mut sockets = Vec::new();
    for _ in 0..6 {
        let mut stream = TcpStream::connect((LOOPBACK, port)).await.unwrap();
        tokio::io::AsyncWriteExt::write_all(&mut stream, request.as_bytes())
            .await
            .unwrap();
        sockets.push(stream);
    }
    let mut statuses = Vec::new();
    for stream in &mut sockets {
        let mut head = vec![0; 1024];
        let read = tokio::io::AsyncReadExt::read(stream, &mut head);
        let n = tokio::time::timeout(Duration::from_secs(3), read)
            .await
            .unwrap()
            .unwrap();
        let line = String::from_utf8_lossy(&head[..n]).into_owned();
        statuses.push(line.split(' ').nth(1).unwrap_or_default().to_owned());
    }
    let accepted = statuses.iter().filter(|s| *s == "101").count();
    assert_eq!(accepted, 2, "{statuses:?}");
    until(|| rig.server.hub().connected() == 2).await;
}

/// Review of wave B2: a page that stopped reading is cut soon after it is sent away, as `ws`
/// terminated it after the closing handshake had its time, and its connection is free again.
#[tokio::test(flavor = "local")]
async fn a_page_that_stopped_reading_is_cut_after_its_goodbye() {
    let rig = Rig::start(|o| o.http.max_connections = 1).await;
    let port = rig.port();
    let mut receivers = rig.server.hub().receivers().unwrap();
    let socket = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
    socket.set_recv_buffer_size(8 * 1024).unwrap();
    socket
        .connect(&std::net::SocketAddr::new(LOOPBACK, port).into())
        .unwrap();
    socket.set_nonblocking(true).unwrap();
    let stream = TcpStream::from_std(socket.into()).unwrap();
    let request = format!("ws://127.0.0.1:{port}/ws")
        .into_client_request()
        .unwrap();
    let (mut ws, _) = tokio_tungstenite::client_async(request, stream)
        .await
        .unwrap();
    ws.send(Message::text(hello(1).to_string())).await.unwrap();
    let (_hello, client) = receivers.recv().await.unwrap();
    // Far more than the socket takes, far less than the limit for stalled pages.
    let id = "x".repeat(100_000);
    for _ in 0..30 {
        let message = farscreen_model::ServerToReceiver::RtcStop {
            session_id: id.clone(),
        };
        client.out.send(message);
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(client.out.is_open(), "not dropped as stalled");
    client.out.close("Replaced by another page.");
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let answer = super::exchange(
        port,
        b"GET /api/info HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(
        answer.starts_with(b"HTTP/1.1 200 "),
        "the page still holds its connection"
    );
    drop(ws);
}
