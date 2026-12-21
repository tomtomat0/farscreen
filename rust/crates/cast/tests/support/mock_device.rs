use crate::channel::{PLATFORM, SENDER, kind};
use crate::codec::{CONNECTION, Frames, HEARTBEAT, MEDIA, Message, RECEIVER, encode};
use farscreen_net::{Client, Request, tls};
use rustls::ServerConfig;
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::collections::{BTreeSet, VecDeque};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_rustls::{TlsAcceptor, server::TlsStream};
use url::Url;

const APP: &str = "CC1AD845";
const TRANSPORT: &str = "media-1";
const SESSION: &str = "session-1";
const LOOPBACK: &str = "127.0.0.1";

#[derive(Default)]
pub(super) struct Options {
    pub(super) running: bool,
    pub(super) hold_load: bool,
    pub(super) fixed_volume: bool,
    pub(super) launch_after_poll: bool,
    pub(super) hold_pause: bool,
}

pub(super) enum Hook {
    Drop,
    Silent,
    FailLoad,
    Release,
    StopApp,
    OtherApp,
    Takeover { interrupt: bool },
    Player(&'static str, Value),
    CloseTransport,
}

#[derive(Clone, Debug)]
pub(super) struct Received {
    pub(super) ns: String,
    pub(super) dest: String,
    pub(super) body: Value,
}

#[derive(Clone, Debug)]
pub(super) struct Fetch {
    pub(super) url: String,
    pub(super) status: u16,
    pub(super) boxes: Vec<[u8; 4]>,
}

enum Resource {
    File,
    Live,
    Subtitle,
}

#[derive(Clone, Debug)]
pub(super) struct State {
    pub(super) app: Option<&'static str>,
    pub(super) media: Value,
    pub(super) level: f64,
    pub(super) muted: bool,
    pub(super) received: Vec<Received>,
    pub(super) fetched: Vec<Fetch>,
    pub(super) protocol_errors: Vec<&'static str>,
    pub(super) deferred: usize,
    pub(super) disconnected: bool,
}

pub(super) struct MockDevice {
    pub(super) port: u16,
    state: Rc<RefCell<State>>,
    hooks: mpsc::UnboundedSender<Hook>,
    task: JoinHandle<()>,
}

impl MockDevice {
    pub(super) async fn start(options: Options) -> Self {
        let listener = TcpListener::bind((LOOPBACK, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let cert = CertificateDer::from(include_bytes!("../data/cert.der").to_vec());
        let key = PrivatePkcs8KeyDer::from(include_bytes!("../data/key.der").to_vec());
        let server = ServerConfig::builder_with_provider(tls::provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert], key.into())
            .unwrap();
        let accept = TlsAcceptor::from(Arc::new(server));
        let (hooks, incoming) = mpsc::unbounded_channel();
        let state = Rc::new(RefCell::new(State {
            app: options.running.then_some(APP),
            media: Value::Null,
            level: 0.4,
            muted: false,
            received: Vec::new(),
            fetched: Vec::new(),
            protocol_errors: Vec::new(),
            deferred: 0,
            disconnected: false,
        }));
        let peer_state = state.clone();
        let task = tokio::task::spawn_local(async move {
            let (socket, addr) = listener.accept().await.unwrap();
            assert!(addr.ip().is_loopback());
            socket.set_nodelay(true).unwrap();
            if let Ok(socket) = accept.accept(socket).await {
                let mut peer = Peer {
                    socket,
                    options,
                    connected: BTreeSet::new(),
                    state: peer_state.clone(),
                    next_media_id: 1,
                    deferred: VecDeque::new(),
                    silent: false,
                    fail_load: false,
                    launch_pending: false,
                };
                peer.run(incoming).await;
            }
            peer_state.borrow_mut().disconnected = true;
        });
        Self {
            port,
            state,
            hooks,
            task,
        }
    }

    pub(super) fn set(&self, hook: Hook) {
        self.hooks.send(hook).unwrap();
    }

    pub(super) fn state(&self) -> State {
        self.state.borrow().clone()
    }
}

impl Drop for MockDevice {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Peer {
    socket: TlsStream<TcpStream>,
    options: Options,
    connected: BTreeSet<String>,
    state: Rc<RefCell<State>>,
    next_media_id: u64,
    deferred: VecDeque<(Value, u64)>,
    silent: bool,
    fail_load: bool,
    launch_pending: bool,
}

impl Peer {
    async fn run(&mut self, mut hooks: mpsc::UnboundedReceiver<Hook>) {
        let mut frames = Frames::default();
        loop {
            let result = tokio::select! {
                biased;
                hook = hooks.recv() => match hook {
                    None | Some(Hook::Drop) => break,
                    Some(hook) => self.hook(hook).await,
                },
                message = frames.read(&mut self.socket) => match message {
                    Ok(message) => self.receive(message).await,
                    Err(_) => break,
                },
            };
            if result.is_err() {
                break;
            }
        }
    }

    async fn send(
        &mut self,
        source: &str,
        dest: &str,
        ns: &str,
        body: Value,
        split: bool,
    ) -> std::io::Result<()> {
        let frame = encode(source, dest, ns, &body.to_string()).unwrap();
        if split {
            for piece in frame.chunks(7) {
                self.socket.write_all(piece).await?;
                self.socket.flush().await?;
                tokio::task::yield_now().await;
            }
            Ok(())
        } else {
            self.socket.write_all(&frame).await?;
            self.socket.flush().await
        }
    }

    async fn reply(&mut self, ns: &str, id: &Value, mut body: Value) -> std::io::Result<()> {
        body["requestId"] = id.clone();
        let source = if ns == RECEIVER { PLATFORM } else { TRANSPORT };
        self.send(source, SENDER, ns, body, false).await
    }

    fn receiver_status(&self) -> Value {
        let state = self.state.borrow();
        let app = state.app.map_or_else(
            || json!({"appId": "E8C28D3C", "isIdleScreen": true, "sessionId": "idle", "transportId": "idle"}),
            |id| json!({"appId": id, "sessionId": SESSION, "transportId": TRANSPORT}),
        );
        let control = if self.options.fixed_volume {
            "fixed"
        } else {
            "attenuation"
        };
        json!({
            "type": "RECEIVER_STATUS", "status": {
                "volume": {"level": state.level, "muted": state.muted, "controlType": control},
                "applications": [app]
            }
        })
    }

    fn media_status(&self) -> Value {
        let state = self.state.borrow();
        let entries = if state.media.is_null() {
            Vec::new()
        } else {
            vec![state.media.clone()]
        };
        json!({"type": "MEDIA_STATUS", "status": entries})
    }

    fn record_error(&self, reason: &'static str) {
        self.state.borrow_mut().protocol_errors.push(reason);
    }

    async fn receive(&mut self, message: Message) -> std::io::Result<()> {
        let Some(body) = message
            .text
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
        else {
            self.record_error("invalid payload");
            return Ok(());
        };
        if message.source != SENDER {
            self.record_error("wrong sender");
        }
        self.state.borrow_mut().received.push(Received {
            ns: message.namespace.clone(),
            dest: message.destination.clone(),
            body: body.clone(),
        });
        if self.silent {
            return Ok(());
        }
        let dest = &message.destination;
        match (message.namespace.as_str(), kind(&body)) {
            (CONNECTION, "CONNECT") => {
                if !body["senderInfo"].is_object() || body["userAgent"] != "Farscreen" {
                    self.record_error("bare CONNECT");
                }
                self.connected.insert(dest.clone());
                if dest == PLATFORM {
                    self.send(PLATFORM, SENDER, HEARTBEAT, json!({"type": "PING"}), false)
                        .await?;
                }
            }
            (CONNECTION, "CLOSE") => {
                self.connected.remove(dest);
            }
            (HEARTBEAT, "PING") => {
                self.send(PLATFORM, SENDER, HEARTBEAT, json!({"type": "PONG"}), false)
                    .await?
            }
            (HEARTBEAT, _) => {}
            _ if !self.connected.contains(dest) => self.record_error("missing CONNECT"),
            (RECEIVER, _) if dest == PLATFORM => self.receiver_request(&body).await?,
            (MEDIA, _) if dest == TRANSPORT => self.media_request(&body).await?,
            _ => self.record_error("wrong namespace or destination"),
        }
        Ok(())
    }

    async fn receiver_request(&mut self, body: &Value) -> std::io::Result<()> {
        match kind(body) {
            "GET_STATUS" => {
                if self.launch_pending {
                    self.state.borrow_mut().app = Some(APP);
                    self.launch_pending = false;
                }
            }
            "LAUNCH" if body["appId"] == APP => {
                if self.options.launch_after_poll {
                    self.launch_pending = true;
                } else {
                    self.state.borrow_mut().app = Some(APP);
                }
            }
            "STOP" if body["sessionId"] == SESSION => {
                let mut state = self.state.borrow_mut();
                state.app = None;
                state.media = Value::Null;
            }
            "SET_VOLUME" => {
                let mut state = self.state.borrow_mut();
                state.level = body["volume"]["level"].as_f64().unwrap_or(state.level);
                state.muted = body["volume"]["muted"].as_bool().unwrap_or(state.muted);
            }
            _ => {
                return self
                    .reply(
                        RECEIVER,
                        &body["requestId"],
                        json!({"type": "INVALID_REQUEST"}),
                    )
                    .await;
            }
        }
        let status = self.receiver_status();
        self.reply(RECEIVER, &body["requestId"], status).await
    }

    async fn media_request(&mut self, body: &Value) -> std::io::Result<()> {
        let reply_id = &body["requestId"];
        match kind(body) {
            "LOAD" => return self.load(body).await,
            "PAUSE" if self.options.hold_pause => return Ok(()),
            "GET_STATUS" => {}
            _ => {
                let valid = {
                    let state = self.state.borrow();
                    !state.media.is_null()
                        && state.media["mediaSessionId"] == body["mediaSessionId"]
                };
                if !valid {
                    return self
                        .reply(MEDIA, reply_id, json!({"type": "INVALID_REQUEST"}))
                        .await;
                }
                {
                    let mut state = self.state.borrow_mut();
                    match kind(body) {
                        "PLAY" => state.media["playerState"] = json!("PLAYING"),
                        "PAUSE" => state.media["playerState"] = json!("PAUSED"),
                        "SEEK" => state.media["currentTime"] = body["currentTime"].clone(),
                        "EDIT_TRACKS_INFO" => {
                            state.media["activeTrackIds"] = body["activeTrackIds"].clone()
                        }
                        "STOP" => {
                            state.media = Value::Null;
                        }
                        _ => state.protocol_errors.push("unknown media command"),
                    }
                }
            }
        }
        let status = self.media_status();
        self.reply(MEDIA, reply_id, status).await
    }

    async fn load(&mut self, body: &Value) -> std::io::Result<()> {
        let id = &body["requestId"];
        let media = &body["media"];
        let live = media["streamType"] == "LIVE";
        if body["sessionId"] != SESSION || !media["contentId"].is_string() {
            return self
                .reply(MEDIA, id, json!({"type": "INVALID_REQUEST"}))
                .await;
        }
        let resource = if live { Resource::Live } else { Resource::File };
        let result = self.fetch(&media["contentId"], resource).await;
        for track in media["tracks"].as_array().into_iter().flatten() {
            if self
                .fetch(&track["trackContentId"], Resource::Subtitle)
                .await
                .is_none_or(|(bytes, content_type)| {
                    !content_type.starts_with("text/vtt") || !bytes.starts_with(b"WEBVTT")
                })
            {
                self.record_error("unusable subtitle");
            }
        }
        let playable = result.is_some_and(|(bytes, content_type)| {
            if !content_type.starts_with("video/mp4") {
                return false;
            }
            let boxes = mp4_boxes(&bytes);
            [*b"ftyp", *b"moov", *b"mdat"]
                .iter()
                .all(|atom| boxes.contains(atom))
                && (!live || boxes.contains(b"moof"))
        });
        if !playable || std::mem::take(&mut self.fail_load) {
            return self
                .reply(
                    MEDIA,
                    id,
                    json!({"type": "LOAD_FAILED", "detailedErrorCode": 104}),
                )
                .await;
        }
        let media_id = self.next_media_id;
        self.next_media_id += 1;
        self.state.borrow_mut().media = json!({
            "mediaSessionId": media_id, "media": media, "playerState": "BUFFERING",
            "playbackRate": 1, "currentTime": body["currentTime"],
            "activeTrackIds": body["activeTrackIds"].as_array().cloned().unwrap_or_default()
        });
        if self.options.hold_load {
            self.deferred.push_back((id.clone(), media_id));
            self.state.borrow_mut().deferred = self.deferred.len();
            Ok(())
        } else {
            self.broadcast_media().await?;
            self.finish_load(id.clone(), media_id).await
        }
    }

    async fn finish_load(&mut self, request: Value, media_id: u64) -> std::io::Result<()> {
        if self.state.borrow().media["mediaSessionId"] != media_id {
            return self
                .reply(MEDIA, &request, json!({"type": "LOAD_CANCELLED"}))
                .await;
        }
        self.state.borrow_mut().media["playerState"] = json!("PLAYING");
        let mut status = self.media_status();
        status["requestId"] = request;
        self.send(TRANSPORT, SENDER, MEDIA, status, true).await
    }

    async fn broadcast_media(&mut self) -> std::io::Result<()> {
        let mut status = self.media_status();
        status["requestId"] = json!(0);
        self.send(TRANSPORT, "*", MEDIA, status, false).await
    }

    async fn hook(&mut self, hook: Hook) -> std::io::Result<()> {
        match hook {
            Hook::Silent => self.silent = true,
            Hook::FailLoad => self.fail_load = true,
            Hook::Release => {
                while let Some((id, session)) = self.deferred.pop_front() {
                    self.state.borrow_mut().deferred = self.deferred.len();
                    self.finish_load(id, session).await?;
                }
            }
            Hook::Drop => {}
            Hook::CloseTransport => {
                self.connected.remove(TRANSPORT);
                self.send(
                    TRANSPORT,
                    SENDER,
                    CONNECTION,
                    json!({"type": "CLOSE"}),
                    false,
                )
                .await?;
            }
            Hook::StopApp | Hook::OtherApp => {
                let mut status = self.receiver_status();
                if matches!(hook, Hook::StopApp) {
                    self.state.borrow_mut().app = None;
                    self.send(
                        TRANSPORT,
                        SENDER,
                        CONNECTION,
                        json!({"type": "CLOSE"}),
                        false,
                    )
                    .await?;
                    status = self.receiver_status();
                    status["status"]
                        .as_object_mut()
                        .unwrap()
                        .remove("applications");
                } else {
                    self.state.borrow_mut().app = Some("233637DE");
                    status["status"]["applications"] = json!([{"appId": "233637DE", "sessionId": "other", "transportId": "other-t"}]);
                }
                status["requestId"] = json!(0);
                self.send(PLATFORM, "*", RECEIVER, status, false).await?;
            }
            Hook::Player(state, extra) => {
                {
                    let mut state_ref = self.state.borrow_mut();
                    state_ref.media["playerState"] = json!(state);
                    for (key, value) in extra.as_object().unwrap() {
                        state_ref.media[key] = value.clone();
                    }
                }
                self.broadcast_media().await?;
            }
            Hook::Takeover { interrupt } => {
                if interrupt {
                    {
                        let mut state = self.state.borrow_mut();
                        state.media["playerState"] = json!("IDLE");
                        state.media["idleReason"] = json!("INTERRUPTED");
                    }
                    self.broadcast_media().await?;
                }
                self.state.borrow_mut().media = json!({
                    "mediaSessionId": self.next_media_id, "playerState": "PLAYING",
                    "media": {"contentId": "http://127.0.0.1/other.mp4"}
                });
                self.next_media_id += 1;
                self.broadcast_media().await?;
            }
        }
        Ok(())
    }

    async fn fetch(&self, url: &Value, resource: Resource) -> Option<(bytes::Bytes, String)> {
        let url = url.as_str()?;
        let parsed = Url::parse(url).ok()?;
        assert_eq!(parsed.host_str(), Some(LOOPBACK));
        assert_eq!(parsed.scheme(), "http");
        let mut request = Request::get(url)
            .redirects(0)
            .timeout(Duration::from_secs(2));
        if matches!(resource, Resource::File) {
            request = request
                .header("Range", "bytes=0-")
                .header("User-Agent", "Mozilla/5.0 CrKey/1.56.500000");
        }
        let mut response = Client::default().open(request).await.ok()?;
        let mut bytes = bytes::BytesMut::new();
        while let Some(piece) = response.chunk().await.ok()? {
            bytes.extend_from_slice(&piece);
            if matches!(resource, Resource::Live) {
                let boxes = mp4_boxes(&bytes);
                if boxes.contains(b"moof") && boxes.contains(b"mdat") {
                    break;
                }
            }
        }
        self.state.borrow_mut().fetched.push(Fetch {
            url: url.into(),
            status: response.status.as_u16(),
            boxes: mp4_boxes(&bytes),
        });
        if !matches!(response.status.as_u16(), 200 | 206) {
            return None;
        }
        let content_type = response
            .headers
            .get("content-type")?
            .to_str()
            .ok()?
            .to_owned();
        if matches!(resource, Resource::Subtitle)
            && response
                .headers
                .get("access-control-allow-origin")
                .is_none_or(|value| value != "*")
        {
            return None;
        }
        Some((bytes.freeze(), content_type))
    }
}

fn mp4_boxes(mut data: &[u8]) -> Vec<[u8; 4]> {
    let mut boxes = Vec::new();
    while let Some(header) = data.first_chunk::<8>() {
        let size = u32::from_be_bytes(header[..4].try_into().unwrap()) as usize;
        if size < 8 {
            return Vec::new();
        }
        if size > data.len() {
            break;
        }
        boxes.push(header[4..].try_into().unwrap());
        data = &data[size..];
    }
    boxes
}
