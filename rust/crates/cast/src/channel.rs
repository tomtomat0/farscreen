use crate::codec::{CONNECTION, Frames, HEARTBEAT, Message, WireError, encode};
use crate::{CastTimings, error};
use farscreen_core::Result;
use farscreen_model::ErrorCode;
use rustls::pki_types::ServerName;
use serde_json::{Value, json};
use std::io;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::time::{Instant, timeout, timeout_at};
use tokio_rustls::{TlsConnector, client::TlsStream};

pub(crate) const SENDER: &str = "sender-0";
pub(crate) const PLATFORM: &str = "receiver-0";
const WRITE_LIMIT: Duration = Duration::from_secs(2);

pub(crate) struct Incoming {
    pub(crate) source: String,
    pub(crate) namespace: String,
    pub(crate) body: Value,
}

impl Incoming {
    pub(crate) fn kind(&self) -> &str {
        kind(&self.body)
    }

    pub(crate) fn request_id(&self) -> Option<u32> {
        if self.kind() == "LAUNCH_STATUS" {
            return None;
        }
        self.body["requestId"]
            .as_u64()
            .or_else(|| self.body["launchRequestId"].as_u64())
            .and_then(|id| u32::try_from(id).ok())
            .filter(|&id| id > 0)
    }

    pub(crate) fn addressed_from(&self, source: &str, namespace: &str) -> bool {
        self.source == source && self.namespace == namespace
    }
}

pub(crate) fn kind(body: &Value) -> &str {
    body["type"].as_str().unwrap_or_default()
}

pub(crate) struct Channel {
    socket: TlsStream<TcpStream>,
    frames: Frames,
    next_id: u32,
    last_seen: Instant,
    next_ping: Instant,
    ping: Duration,
    dead: Duration,
}

impl Channel {
    pub(crate) async fn open(host: &str, port: u16, timings: CastTimings) -> Result<Self> {
        let open = async {
            let config = farscreen_net::tls::any_certificate_config().map_err(io::Error::other)?;
            let host = host
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .unwrap_or(host);
            let name = ServerName::try_from(host.to_owned()).map_err(io::Error::other)?;
            let tcp = TcpStream::connect((host, port)).await?;
            tcp.set_nodelay(true)?;
            TlsConnector::from(config).connect(name, tcp).await
        };
        let socket = timeout(timings.connect, open)
            .await
            .map_err(|e| {
                error(
                    ErrorCode::Unreachable,
                    "The Cast device did not answer in time.",
                )
                .with_source(e)
            })?
            .map_err(|e| {
                error(
                    ErrorCode::Unreachable,
                    "The Cast device could not be reached.",
                )
                .with_source(e)
            })?;

        let now = Instant::now();
        let ping = timings.ping.min(timings.dead / 2);
        Ok(Self {
            socket,
            frames: Frames::default(),
            next_id: 1,
            last_seen: now,
            next_ping: now + ping,
            ping,
            dead: timings.dead,
        })
    }

    pub(crate) async fn connect_to(&mut self, destination: &str) -> Result<(), WireError> {
        self.send(
            destination,
            CONNECTION,
            json!({
                "type": "CONNECT",
                "origin": {},
                "userAgent": "Farscreen",
                "senderInfo": {
                    "sdkType": 2, "version": "1.0.0", "browserVersion": "1.0.0",
                    "platform": 3, "connectionType": 1
                }
            }),
        )
        .await
    }

    pub(crate) async fn disconnect(&mut self, destination: &str) -> Result<(), WireError> {
        self.send(destination, CONNECTION, json!({"type": "CLOSE"}))
            .await
    }

    pub(crate) async fn send(
        &mut self,
        destination: &str,
        namespace: &str,
        body: Value,
    ) -> Result<(), WireError> {
        let frame = encode(SENDER, destination, namespace, &body.to_string())?;
        timeout(WRITE_LIMIT, async {
            self.socket.write_all(&frame).await?;
            self.socket.flush().await
        })
        .await
        .map_err(|_| WireError::Timeout)??;
        Ok(())
    }

    pub(crate) async fn send_request(
        &mut self,
        destination: &str,
        namespace: &str,
        mut body: Value,
    ) -> Result<u32, WireError> {
        let id = self.next_id;
        self.next_id = if id == 0x7fff_ffff { 1 } else { id + 1 };
        body["requestId"] = json!(id);
        self.send(destination, namespace, body).await?;
        Ok(id)
    }

    pub(crate) fn deadline(&self) -> Instant {
        self.next_ping.min(self.last_seen + self.dead)
    }

    pub(crate) async fn heartbeat(&mut self) -> Result<(), WireError> {
        let now = Instant::now();
        if now >= self.last_seen + self.dead {
            return Err(WireError::Heartbeat);
        }
        if now >= self.next_ping {
            self.next_ping = now + self.ping;
            self.send(PLATFORM, HEARTBEAT, json!({"type": "PING"}))
                .await?;
        }
        Ok(())
    }

    pub(crate) async fn read(&mut self) -> Result<Message, WireError> {
        self.frames.read(&mut self.socket).await
    }

    pub(crate) async fn accept(&mut self, message: Message) -> Result<Option<Incoming>, WireError> {
        self.last_seen = Instant::now();
        if message.destination != SENDER && message.destination != "*" {
            return Ok(None);
        }
        let Some(body) = message
            .text
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .filter(Value::is_object)
        else {
            return Ok(None);
        };
        if message.namespace == HEARTBEAT {
            if kind(&body) == "PING" {
                self.send(&message.source, HEARTBEAT, json!({"type": "PONG"}))
                    .await?;
            }
            return Ok(None);
        }
        Ok(Some(Incoming {
            source: message.source,
            namespace: message.namespace,
            body,
        }))
    }

    // Used while the connecting task owns the socket, including launch-status polling.
    pub(crate) async fn receive_until(
        &mut self,
        limit: Instant,
    ) -> Result<Option<Incoming>, WireError> {
        loop {
            if Instant::now() >= limit {
                return Ok(None);
            }
            self.heartbeat().await?;
            let wake = limit.min(self.deadline());
            if let Ok(frame) = timeout_at(wake, self.read()).await
                && let Some(incoming) = self.accept(frame?).await?
            {
                return Ok(Some(incoming));
            }
        }
    }

    pub(crate) async fn exchange(
        &mut self,
        destination: &str,
        namespace: &str,
        body: Value,
        limit: Instant,
    ) -> Result<Incoming, WireError> {
        let id = self.send_request(destination, namespace, body).await?;
        while let Some(incoming) = self.receive_until(limit).await? {
            if incoming.addressed_from(destination, namespace) && incoming.request_id() == Some(id)
            {
                return Ok(incoming);
            }
            if incoming.addressed_from(PLATFORM, CONNECTION) && incoming.kind() == "CLOSE" {
                return Err(WireError::Eof);
            }
        }
        Err(WireError::Timeout)
    }
}
