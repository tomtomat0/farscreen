//! An AirPlay 2 media session on an authenticated, encrypted control connection: RTSP SETUP with a
//! timing port, the encrypted event channel, RECORD, the feedback keep-alive, and the
//! remote-control stream that carries the play-queue commands.

use crate::pairing::event_keys;
use crate::plist::{self, Dict, Value};
use crate::util::{error, hex, random_u31, uuid};
use crate::wire::{RequestOptions, Wire, WireReply, WireResponse};
use farscreen_core::{Lease, Result, spawn_scoped};
use farscreen_crypto::Random;
use farscreen_model::ErrorCode;
use std::cell::{Cell, RefCell};
use std::net::SocketAddr;
use std::rc::Rc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::net::UdpSocket;

/// The user agent of AirPlay 2 requests.
pub const AP2_UA: &str = "AirPlay/550.10";
const BPLIST: &str = "application/x-apple-binary-plist";
const FEEDBACK_EVERY: Duration = Duration::from_secs(2);
const MAX_FEEDBACK_FAILURES: u32 = 3;
/// NTP epoch (1900) to Unix epoch (1970), seconds.
const NTP_OFFSET: u64 = 0x83aa_7e80;

/// Who we are to receivers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SenderInfo {
    /// Pseudo MAC `AA:BB:CC:DD:EE:FF`, stable per installation.
    pub device_id: String,
    pub name: String,
}

/// Encodes `{params: {data: <bplist of command>}}` as the body of `/command`.
pub fn wrap_command(command: &Dict) -> Vec<u8> {
    let inner = plist::encode(&Value::Dict(command.clone()));
    plist::encode(&Value::Dict(
        Dict::new().with("params", Dict::new().with("data", inner)),
    ))
}

/// Decodes a `/command` body: the inner command, or the plain dictionary.
pub fn unwrap_command(body: &[u8]) -> Option<Dict> {
    let outer = plist::parse_dict(body)?;
    match outer.dict("params").and_then(|p| p.data("data")) {
        Some(data) => match plist::decode(data) {
            Ok(Value::Dict(d)) => Some(d),
            _ => None,
        },
        None => Some(outer),
    }
}

/// The answer to an NTP-style timing request of 32 bytes, or `None` for anything else.
pub fn timing_reply(request: &[u8], now_ms: u64) -> Option<[u8; 32]> {
    if request.len() < 32 || request[1] & 0x7f != 0x52 {
        return None;
    }
    let mut reply = [0u8; 32];
    reply[0] = request[0];
    reply[1] = 0xd3;
    reply[2..4].copy_from_slice(&7u16.to_be_bytes());
    reply[8..16].copy_from_slice(&request[24..32]);
    let seconds = (now_ms / 1000 + NTP_OFFSET) as u32;
    let fraction = (((now_ms % 1000) as f64 / 1000.0) * 4_294_967_296.0) as u32;
    for at in [16, 24] {
        reply[at..at + 4].copy_from_slice(&seconds.to_be_bytes());
        reply[at + 4..at + 8].copy_from_slice(&fraction.to_be_bytes());
    }
    Some(reply)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// What a session tells its owner.
pub type CommandHandler = Rc<dyn Fn(Dict)>;
/// The session died: feedback failed or the event channel closed.
pub type LostHandler = Rc<dyn Fn(String)>;

/// What a session needs.
pub struct Ap2Options {
    pub control: Rc<Wire>,
    pub secret: Vec<u8>,
    pub host: String,
    /// The receiver's device id as it advertises it, for the id of the remote-control channel.
    pub receiver_device_id: String,
    pub sender: SenderInfo,
    pub on_command: CommandHandler,
    pub on_lost: LostHandler,
    pub request_timeout: Duration,
    pub random: Random,
}

/// One media session. Closing it does not close the control connection.
pub struct Ap2Session {
    uri: String,
    o: Ap2Options,
    events: RefCell<Option<Rc<Wire>>>,
    tasks: RefCell<Vec<Lease>>,
    closed: Cell<bool>,
    stream_id: Cell<Option<i64>>,
    message_id: Cell<u32>,
}

impl Ap2Session {
    /// Sets the RTSP headers of the control connection.
    pub fn new(o: Ap2Options) -> Rc<Self> {
        let session_id = random_u31(o.random);
        let uri = format!("rtsp://{}/{session_id}", o.control.local_address());
        let mut id = [0u8; 8];
        (o.random)(&mut id);
        let dacp = hex(&id).to_uppercase();
        let dacp = match dacp.trim_start_matches('0') {
            "" => "1".to_owned(),
            rest => rest.to_owned(),
        };
        o.control.set_rtsp_headers(vec![
            ("DACP-ID".into(), dacp.clone()),
            ("Active-Remote".into(), random_u31(o.random).to_string()),
            ("Client-Instance".into(), dacp),
            ("User-Agent".into(), AP2_UA.into()),
        ]);
        Rc::new(Self {
            uri,
            o,
            events: RefCell::new(None),
            tasks: RefCell::new(Vec::new()),
            closed: Cell::new(false),
            stream_id: Cell::new(None),
            message_id: Cell::new(1),
        })
    }

    /// An RTSP request on the control connection, with a plist body when given.
    pub async fn rtsp(&self, method: &str, uri: &str, body: Option<Value>) -> Result<WireResponse> {
        let mut options = RequestOptions::rtsp(&[]).timeout(self.o.request_timeout);
        if let Some(body) = body {
            options.headers.push(("Content-Type".into(), BPLIST.into()));
            options.body = plist::encode(&body);
        }
        self.o.control.request(method, uri, options).await
    }

    fn refused(&self, what: &str, status: u16) -> farscreen_model::FarscreenError {
        let name = self.o.control.name();
        match status {
            403 | 470 => error(
                ErrorCode::AuthFailed,
                format!("{name} no longer accepts this computer. Pair again."),
            ),
            453 => error(
                ErrorCode::Busy,
                format!("{name} is in use by another device."),
            ),
            _ => error(
                ErrorCode::Rejected,
                format!("{name} refused to {what} (status {status})."),
            ),
        }
    }

    /// SETUP with timing and event channel, RECORD, then the feedback keep-alive.
    pub async fn start(self: &Rc<Self>) -> Result<()> {
        let timing_port = self.start_timing().await?;
        let sender = &self.o.sender;
        let body = Dict::new()
            .with("deviceID", sender.device_id.as_str())
            .with("macAddress", sender.device_id.as_str())
            .with("sessionUUID", uuid(self.o.random).to_uppercase())
            .with("timingPort", timing_port)
            .with("timingProtocol", "NTP")
            .with("isMultiSelectAirPlay", true)
            .with("groupContainsGroupLeader", false)
            .with("model", "iPhone14,3")
            .with("name", sender.name.as_str())
            .with("osBuildVersion", "20F66")
            .with("osName", "iPhone OS")
            .with("osVersion", "16.5")
            .with("senderSupportsRelay", false)
            .with("sourceVersion", "690.7.1")
            .with("statsCollectionEnabled", false);
        let setup = self
            .rtsp("SETUP", &self.uri, Some(Value::Dict(body)))
            .await?;
        if setup.status != 200 {
            return Err(self.refused("start a session", setup.status));
        }
        let event_port = plist::parse_dict(&setup.body)
            .and_then(|d| d.num("eventPort"))
            .filter(|p| (1.0..=65535.0).contains(p));
        let Some(event_port) = event_port else {
            let text = format!("{} did not open its event channel.", self.o.control.name());
            return Err(error(ErrorCode::Rejected, text));
        };
        self.open_events(event_port as u16).await?;
        let record = self.rtsp("RECORD", &self.uri, None).await?;
        if record.status != 200 {
            return Err(self.refused("start a session", record.status));
        }
        let me = Rc::downgrade(self);
        let feedback = spawn_scoped("airplay feedback", async move {
            let mut failures = 0;
            loop {
                tokio::time::sleep(FEEDBACK_EVERY).await;
                let Some(session) = me.upgrade() else { break };
                if session.closed.get() {
                    break;
                }
                match session.rtsp("POST", "/feedback", None).await {
                    Ok(res) if res.status == 200 => failures = 0,
                    outcome => {
                        if session.closed.get() {
                            break;
                        }
                        let why = match outcome {
                            Ok(res) => format!("status {}", res.status),
                            Err(e) => e.message,
                        };
                        tracing::debug!("feedback failed: {why}");
                        failures += 1;
                        if failures >= MAX_FEEDBACK_FAILURES {
                            let lost = session.o.on_lost.clone();
                            drop(session);
                            lost("the receiver stopped answering".into());
                            break;
                        }
                    }
                }
            }
            Ok(())
        });
        self.tasks.borrow_mut().push(feedback);
        Ok(())
    }

    async fn start_timing(&self) -> Result<u16> {
        let address = SocketAddr::new(self.o.control.local_address(), 0);
        let socket = UdpSocket::bind(address).await.map_err(|e| {
            tracing::debug!("timing socket: {e}");
            error(
                ErrorCode::Internal,
                "A network port for AirPlay could not be opened.",
            )
        })?;
        let port = socket.local_addr().map(|a| a.port()).unwrap_or(0);
        let task = spawn_scoped("airplay timing", async move {
            let mut buf = [0u8; 128];
            loop {
                let (n, from) = match socket.recv_from(&mut buf).await {
                    Ok(got) => got,
                    // Windows reports an ICMP answer to an earlier packet here; the socket works on.
                    Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => continue,
                    Err(_) => break,
                };
                if let Some(reply) = timing_reply(&buf[..n], now_ms()) {
                    let _ = socket.send_to(&reply, from).await;
                }
            }
            Ok(())
        });
        self.tasks.borrow_mut().push(task);
        Ok(port)
    }

    async fn open_events(self: &Rc<Self>, port: u16) -> Result<()> {
        let name = self.o.control.name().to_owned();
        let mut attempt = 0;
        let wire = loop {
            match Wire::connect(&self.o.host, port, &name, Duration::from_secs(3)).await {
                Ok(wire) => break wire,
                // Some receivers open the port a moment after they answered SETUP.
                Err(e) if attempt + 1 >= 5 || self.closed.get() => return Err(e),
                Err(_) => {
                    attempt += 1;
                    tokio::time::sleep(Duration::from_millis(300)).await;
                }
            }
        };
        if self.closed.get() {
            wire.close("cancelled");
            return Err(error(ErrorCode::Cancelled, "Cancelled."));
        }
        let (out, inn) = event_keys(&self.o.secret)?;
        wire.enable_encryption(out, inn);
        let on_command = self.o.on_command.clone();
        wire.set_on_request(Rc::new(move |request| {
            let command = if request.body.is_empty() {
                None
            } else {
                unwrap_command(&request.body)
            };
            if let Some(command) = command {
                on_command(command);
            }
            WireReply::default()
        }));
        let me = Rc::downgrade(self);
        let closed = wire.closed();
        let watch = spawn_scoped("airplay events", async move {
            let reason = closed.await;
            if let Some(session) = me.upgrade()
                && !session.closed.get()
            {
                let lost = session.o.on_lost.clone();
                drop(session);
                lost(format!("event channel closed: {reason}"));
            }
            Ok(())
        });
        self.tasks.borrow_mut().push(watch);
        *self.events.borrow_mut() = Some(wire);
        Ok(())
    }

    /// Opens the remote-control stream (type 130) that carries play-queue commands.
    pub async fn open_remote_control(&self) -> Result<()> {
        if self.stream_id.get().is_some() {
            return Ok(());
        }
        let stream = Dict::new()
            .with("type", 130)
            .with("controlType", 1)
            .with("channelID", format!("{}-RCS-2", self.o.receiver_device_id))
            .with("clientUUID", uuid(self.o.random).to_uppercase())
            .with("clientTypeUUID", "A6B27562-B43A-4F2D-B75F-82391E250194");
        let body = Dict::new().with("streams", vec![Value::Dict(stream)]);
        let res = self
            .rtsp("SETUP", &self.uri, Some(Value::Dict(body)))
            .await?;
        if res.status != 200 {
            return Err(self.refused("open a playback channel", res.status));
        }
        let id = plist::parse_dict(&res.body).and_then(|d| match d.get("streams") {
            Some(Value::Array(streams)) => streams.first()?.as_dict()?.num("streamID"),
            _ => None,
        });
        let Some(id) = id else {
            let text = format!("{} did not open a playback channel.", self.o.control.name());
            return Err(error(ErrorCode::Rejected, text));
        };
        self.stream_id.set(Some(id as i64));
        Ok(())
    }

    /// Sends a play-queue command. Fails on a status of 400 or more.
    pub async fn command(&self, command: Dict) -> Result<()> {
        let Some(stream) = self.stream_id.get() else {
            return Err(error(ErrorCode::Internal, "No playback channel."));
        };
        let options = RequestOptions::rtsp(&[("Content-Type", BPLIST)])
            .body(wrap_command(&command))
            .timeout(self.o.request_timeout);
        let mut options = options;
        options
            .headers
            .push(("X-Apple-StreamID".into(), stream.to_string()));
        let res = self.o.control.request("POST", "/command", options).await?;
        if res.status >= 400 {
            return Err(self.refused("play this", res.status));
        }
        Ok(())
    }

    /// The id of the next request for playback information.
    pub fn next_message_id(&self) -> u32 {
        let id = self.message_id.get();
        self.message_id.set(id + 1);
        id
    }

    /// Idempotent. Leaves the control connection open.
    pub fn close(&self) {
        if self.closed.replace(true) {
            return;
        }
        let tasks = std::mem::take(&mut *self.tasks.borrow_mut());
        drop(tasks);
        let events = self.events.borrow_mut().take();
        if let Some(events) = events {
            events.close("closed");
        }
    }
}

impl Drop for Ap2Session {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timing_replies_carry_the_origin_and_our_time() {
        let mut request = [0u8; 32];
        request[0] = 0x80;
        request[1] = 0xd2;
        request[24..28].copy_from_slice(&0x1122_3344u32.to_be_bytes());
        request[28..32].copy_from_slice(&0x5566_7788u32.to_be_bytes());
        let reply = timing_reply(&request, 1_700_000_000_500).unwrap_or([0; 32]);
        assert_eq!(reply[1], 0xd3);
        assert_eq!(reply[8..12], 0x1122_3344u32.to_be_bytes());
        assert_eq!(
            reply[16..20],
            (1_700_000_000u32 + 0x83aa_7e80).to_be_bytes()
        );
        assert!(timing_reply(&[0; 10], 0).is_none());
    }

    #[test]
    fn commands_are_wrapped_twice() {
        let command = Dict::new()
            .with("type", "setRate")
            .with("rate", Value::Real(1.0));
        assert_eq!(unwrap_command(&wrap_command(&command)), Some(command));
    }
}
