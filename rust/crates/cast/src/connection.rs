use crate::channel::{Channel, Incoming, PLATFORM};
use crate::codec::{CONNECTION, MEDIA, RECEIVER, WireError};
use crate::playback::{Media, Reply, Update, build_load, finite, number};
use crate::{CastTimings, error};
use farscreen_core::{
    ConnectionEvent, ConnectionFeatures, EventSender, Lease, LoadRequest, Opened,
    ReceiverConnection, Result, Task, WallClock, events, spawn_scoped,
};
use farscreen_model::{ErrorCode, PlaybackState, PlaybackStatus, Receiver};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::rc::Rc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, sleep_until, timeout};

const DMR: &str = "CC1AD845";
const CLOSE_LIMIT: Duration = Duration::from_secs(3);
const MAX_PENDING: usize = 128;
type OpenConnection = Opened<dyn ReceiverConnection, ConnectionEvent>;

struct App {
    id: String,
    session: String,
    transport: String,
}

fn apps(status: &Value) -> impl Iterator<Item = App> {
    status["applications"]
        .as_array()
        .into_iter()
        .flatten()
        .take(32)
        .filter_map(|value| {
            let id = bounded_text(&value["appId"], 64)?;
            let session = bounded_text(&value["sessionId"], 256)?;
            let transport = bounded_text(&value["transportId"], 256)?;
            if id == "E8C28D3C" || value["isIdleScreen"] == true {
                return None;
            }
            Some(App {
                id: id.into(),
                session: session.into(),
                transport: transport.into(),
            })
        })
}

pub(crate) fn bounded_text(value: &Value, max: usize) -> Option<&str> {
    value
        .as_str()
        .filter(|s| !s.is_empty() && s.chars().count() <= max)
}

#[derive(Default)]
struct Volume {
    level: Option<f64>,
    muted: bool,
    fixed: bool,
}

impl Volume {
    fn apply(&mut self, status: &Value) -> Option<ConnectionEvent> {
        let value = &status["volume"];
        value.as_object()?;
        self.fixed = value["controlType"] == "fixed";
        let level = number(&value["level"])
            .map(|v| v.clamp(0.0, 1.0))
            .or(self.level);
        let muted = value["muted"].as_bool().unwrap_or(self.muted);
        let changed = self.level != level || self.muted != muted;
        self.level = level;
        self.muted = muted;
        changed.then(|| self.event()).flatten()
    }

    fn event(&self) -> Option<ConnectionEvent> {
        self.level.map(|level| ConnectionEvent::Volume {
            level: Some(level),
            muted: self.muted,
        })
    }
}

fn wire_error(name: &str, cause: WireError) -> farscreen_model::FarscreenError {
    error(
        ErrorCode::Unreachable,
        format!("{name} did not answer in time."),
    )
    .with_source(cause)
}

fn closed(name: &str) -> farscreen_model::FarscreenError {
    error(
        ErrorCode::Closed,
        format!("The connection to {name} is closed."),
    )
}

pub(crate) async fn open(
    receiver: Receiver,
    timings: CastTimings,
    clock: Rc<dyn WallClock>,
) -> Result<OpenConnection> {
    let name = receiver.name;
    let mut channel = Channel::open(&receiver.host, receiver.port, timings)
        .await
        .map_err(|e| {
            error(
                ErrorCode::Unreachable,
                format!("{name} could not be reached."),
            )
            .with_source(e)
        })?;
    channel
        .connect_to(PLATFORM)
        .await
        .map_err(|e| wire_error(&name, e))?;
    let incoming = channel
        .exchange(
            PLATFORM,
            RECEIVER,
            json!({"type": "GET_STATUS"}),
            Instant::now() + timings.request,
        )
        .await
        .map_err(|e| wire_error(&name, e))?;
    if incoming.kind() != "RECEIVER_STATUS" {
        return Err(error(
            ErrorCode::Unsupported,
            format!("{name} did not answer like a Cast device."),
        ));
    }
    let mut volume = Volume::default();
    volume.apply(&incoming.body["status"]);
    let (app, launched) = match apps(&incoming.body["status"]).find(|app| app.id == DMR) {
        Some(app) => (app, false),
        None => (
            launch(&mut channel, &name, &mut volume, timings).await?,
            true,
        ),
    };
    channel
        .connect_to(&app.transport)
        .await
        .map_err(|e| wire_error(&name, e))?;

    let subtitle = receiver.capabilities.subtitles == Some(true);
    let (send, commands) = mpsc::channel(64);
    let (emit, events) = events();
    if let Some(event) = volume.event() {
        emit.send(event);
    }
    let connection = Connection {
        channel,
        timings,
        clock,
        emit,
        name: name.clone(),
        app,
        volume,
        launched,
        loaded: false,
        media: None,
        last_adopted: 0,
        late_stop: None,
        pending: BTreeMap::new(),
    };
    let running = spawn_scoped("Cast connection", async move {
        connection.run(commands).await;
        Ok(())
    });
    let handle: Rc<dyn ReceiverConnection> = Rc::new(Handle {
        send,
        name,
        subtitle,
        _running: running,
    });
    Ok(Opened { handle, events })
}

async fn launch(
    channel: &mut Channel,
    name: &str,
    volume: &mut Volume,
    timings: CastTimings,
) -> Result<App> {
    let rejected = || {
        error(
            ErrorCode::Rejected,
            format!("{name} could not start its media player."),
        )
    };
    let unreachable = || {
        error(
            ErrorCode::Unreachable,
            format!("{name} did not start its media player in time."),
        )
    };
    let deadline = Instant::now() + timings.launch;
    for attempt in 0..2 {
        let reply = channel
            .exchange(
                PLATFORM,
                RECEIVER,
                json!({"type": "LAUNCH", "appId": DMR}),
                deadline,
            )
            .await
            .map_err(|e| unreachable().with_source(e))?;
        if attempt == 0 && reply.kind() == "LAUNCH_ERROR" && reply.body["reason"] == "CANCELLED" {
            continue;
        }
        if reply.kind() != "RECEIVER_STATUS" {
            return Err(rejected());
        }
        let mut status = reply.body;
        loop {
            volume.apply(&status["status"]);
            if let Some(app) = apps(&status["status"]).find(|app| app.id == DMR) {
                return Ok(app);
            }
            let poll = (Instant::now() + timings.launch_poll).min(deadline);
            while let Some(incoming) = channel
                .receive_until(poll)
                .await
                .map_err(|e| unreachable().with_source(e))?
            {
                if incoming.addressed_from(PLATFORM, RECEIVER)
                    && incoming.kind() == "RECEIVER_STATUS"
                {
                    volume.apply(&incoming.body["status"]);
                    if let Some(app) = apps(&incoming.body["status"]).find(|app| app.id == DMR) {
                        return Ok(app);
                    }
                }
                if incoming.addressed_from(PLATFORM, CONNECTION) && incoming.kind() == "CLOSE" {
                    return Err(closed(name));
                }
            }
            if Instant::now() >= deadline {
                return Err(unreachable());
            }
            status = channel
                .exchange(
                    PLATFORM,
                    RECEIVER,
                    json!({"type": "GET_STATUS"}),
                    deadline.min(Instant::now() + timings.request),
                )
                .await
                .map_err(|e| unreachable().with_source(e))?
                .body;
        }
    }
    Err(rejected())
}

enum Action {
    Load(Box<LoadRequest>),
    Media(&'static str),
    Seek(f64),
    Subtitle(Option<usize>),
    Volume(Value),
    Stop,
    Close,
}

struct Handle {
    send: mpsc::Sender<(Action, Reply)>,
    name: String,
    subtitle: bool,
    _running: Lease,
}

impl Handle {
    fn ask(&self, action: Action) -> Task<Result<()>> {
        let (send, name) = (self.send.clone(), self.name.clone());
        Box::pin(async move {
            let (reply, result) = oneshot::channel();
            send.send((action, reply))
                .await
                .map_err(|_| closed(&name))?;
            result.await.map_err(|_| closed(&name))?
        })
    }
}

impl ReceiverConnection for Handle {
    fn features(&self) -> ConnectionFeatures {
        ConnectionFeatures {
            subtitle: self.subtitle,
            ..ConnectionFeatures::default()
        }
    }

    fn load(&self, request: LoadRequest) -> Task<Result<()>> {
        self.ask(Action::Load(Box::new(request)))
    }

    fn play(&self) -> Task<Result<()>> {
        self.ask(Action::Media("PLAY"))
    }

    fn pause(&self) -> Task<Result<()>> {
        self.ask(Action::Media("PAUSE"))
    }

    fn seek(&self, position_sec: f64) -> Task<Result<()>> {
        self.ask(Action::Seek(position_sec))
    }

    fn stop(&self) -> Task<Result<()>> {
        self.ask(Action::Stop)
    }

    fn set_volume(&self, level: f64) -> Task<Result<()>> {
        let level = finite(level).unwrap_or_default().clamp(0.0, 1.0);
        self.ask(Action::Volume(
            json!({"level": (level * 1000.0).round() / 1000.0}),
        ))
    }

    fn set_muted(&self, muted: bool) -> Task<Result<()>> {
        self.ask(Action::Volume(json!({"muted": muted})))
    }

    fn set_subtitle(&self, index: Option<usize>) -> Task<Result<()>> {
        self.ask(Action::Subtitle(index))
    }

    fn close(&self) -> Task<()> {
        let close = self.ask(Action::Close);
        Box::pin(async move {
            let _ = close.await;
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Request {
    Control,
    Volume,
    Stop,
    Poll,
    Reconnect,
}

impl Request {
    fn platform(self) -> bool {
        matches!(self, Self::Volume | Self::Reconnect)
    }
}

struct Pending {
    request: Request,
    reply: Option<Reply>,
    generation: Option<u32>,
    deadline: Instant,
}

struct End {
    by_receiver: bool,
    reason: String,
}

struct Connection {
    channel: Channel,
    timings: CastTimings,
    clock: Rc<dyn WallClock>,
    emit: EventSender<ConnectionEvent>,
    name: String,
    app: App,
    volume: Volume,
    launched: bool,
    loaded: bool,
    media: Option<Media>,
    last_adopted: u64,
    // STOP may need the media session ID from a LOAD that has yet to reply.
    late_stop: Option<(u32, Option<u64>)>,
    pending: BTreeMap<u32, Pending>,
}

impl Connection {
    async fn run(mut self, mut commands: mpsc::Receiver<(Action, Reply)>) {
        let (end, close_reply) = match self.run_loop(&mut commands).await {
            Ok(result) => result,
            Err(error) => {
                tracing::debug!(target: "farscreen_cast", %error, "Cast channel lost");
                (
                    End {
                        by_receiver: false,
                        reason: format!("The connection to {} was lost.", self.name),
                    },
                    None,
                )
            }
        };
        if let Some(loading) = self.media.as_mut().and_then(|m| m.loading.as_mut()) {
            loading.fail(ErrorCode::Closed, end.reason.clone());
        }
        self.emit.send(ConnectionEvent::Closed {
            by_receiver: end.by_receiver,
            reason: end.reason,
        });
        if let Some(reply) = close_reply {
            let _ = reply.send(Ok(()));
        }
    }

    async fn run_loop(
        &mut self,
        commands: &mut mpsc::Receiver<(Action, Reply)>,
    ) -> Result<(End, Option<Reply>), WireError> {
        loop {
            let wake = self.deadline();
            tokio::select! {
                result = self.channel.read() => {
                    if let Some(incoming) = self.channel.accept(result?).await?
                        && let Some(end) = self.incoming(incoming).await?
                    {
                        return Ok((end, None));
                    }
                }
                command = commands.recv() => {
                    let Some((action, reply)) = command else { return Err(WireError::Eof) };
                    if reply.is_closed() { continue; }
                    if matches!(action, Action::Close) {
                        // The caller of a pending load learns at once, as in the TypeScript.
                        self.cancel_load("The connection was closed.");
                        let _ = timeout(CLOSE_LIMIT, self.goodbye()).await;
                        return Ok((End { by_receiver: false, reason: "closed".into() }, Some(reply)));
                    }
                    self.command(action, reply).await?;
                }
                () = sleep_until(wake) => self.on_timer().await?,
            }
        }
    }

    fn deadline(&self) -> Instant {
        let mut wake = self.channel.deadline();
        if let Some(media) = &self.media {
            wake = wake.min(media.tick).min(media.sync);
            if let Some(load) = &media.loading {
                wake = wake.min(load.hard);
                if load.reply.is_some() {
                    wake = wake.min(load.soft);
                }
            }
        }
        for pending in self.pending.values() {
            wake = wake.min(pending.deadline);
        }
        wake
    }

    async fn on_timer(&mut self) -> Result<(), WireError> {
        self.channel.heartbeat().await?;
        let now = Instant::now();
        self.pending.retain(|_, pending| {
            if now < pending.deadline {
                return true;
            }
            if let Some(reply) = pending.reply.take() {
                let _ = reply.send(Err(error(
                    ErrorCode::Unreachable,
                    "The Cast device did not answer in time.",
                )));
            }
            false
        });
        if self
            .media
            .as_ref()
            .and_then(|m| m.loading.as_ref())
            .is_some_and(|load| now >= load.hard)
        {
            self.load_error(
                ErrorCode::Unreachable,
                format!("{} did not start playing.", self.name),
                0.0,
            );
        }
        if let Some(media) = &mut self.media {
            if let Some(load) = &mut media.loading
                && now >= load.soft
            {
                load.accept();
            }
            if now >= media.tick {
                media.tick = now + self.timings.tick;
                if let Some(status) = media.progress(&*self.clock) {
                    self.emit.send(ConnectionEvent::Playback(status));
                }
            }
            if now >= media.sync {
                media.sync = now + self.timings.sync;
                if let Some(id) = media.id
                    && !self.pending.values().any(|p| p.request == Request::Poll)
                {
                    self.request(
                        Request::Poll,
                        json!({"type": "GET_STATUS", "mediaSessionId": id}),
                        None,
                    )
                    .await?;
                }
            }
        }
        Ok(())
    }

    async fn goodbye(&mut self) -> Result<(), WireError> {
        if self.launched || self.loaded {
            let _ = self
                .channel
                .exchange(
                    PLATFORM,
                    RECEIVER,
                    json!({"type": "STOP", "sessionId": self.app.session}),
                    Instant::now() + Duration::from_secs(2),
                )
                .await;
        }
        self.channel.disconnect(&self.app.transport).await?;
        self.channel.disconnect(PLATFORM).await
    }

    async fn command(&mut self, action: Action, reply: Reply) -> Result<(), WireError> {
        match action {
            Action::Load(request) => self.load(*request, reply).await,
            Action::Stop => self.stop(reply).await,
            Action::Volume(volume) => {
                if self.volume.fixed {
                    let _ = reply.send(Err(error(
                        ErrorCode::Unsupported,
                        format!("The volume of {} cannot be changed remotely.", self.name),
                    )));
                    return Ok(());
                }
                self.request(
                    Request::Volume,
                    json!({"type": "SET_VOLUME", "volume": volume}),
                    Some(reply),
                )
                .await
            }
            Action::Close => Ok(()),
            control => {
                let body = self.control(control);
                match body {
                    Ok(body) => self.request(Request::Control, body, Some(reply)).await,
                    Err(error) => {
                        let _ = reply.send(Err(error));
                        Ok(())
                    }
                }
            }
        }
    }

    fn control(&self, action: Action) -> Result<Value> {
        let mut body = match action {
            Action::Media(kind) => json!({"type": kind}),
            Action::Seek(position) => {
                if self
                    .media
                    .as_ref()
                    .is_none_or(|m| m.request.live || !m.request.seekable)
                {
                    return Err(error(
                        ErrorCode::Unsupported,
                        "This stream cannot be rewound or skipped.",
                    ));
                }
                json!({"type": "SEEK", "currentTime": finite(position).unwrap_or_default().max(0.0)})
            }
            Action::Subtitle(index) => {
                let tracks = match index {
                    None => Vec::new(),
                    Some(index)
                        if self
                            .media
                            .as_ref()
                            .is_some_and(|m| index < m.request.subtitles.len().min(32)) =>
                    {
                        vec![index + 1]
                    }
                    Some(_) => {
                        return Err(error(
                            ErrorCode::Unsupported,
                            "This subtitle was not sent with the video.",
                        ));
                    }
                };
                json!({"type": "EDIT_TRACKS_INFO", "activeTrackIds": tracks})
            }
            _ => return Err(error(ErrorCode::Internal, "Invalid Cast media command.")),
        };
        let id = self.media.as_ref().and_then(|m| m.id).ok_or_else(|| {
            error(
                ErrorCode::Invalid,
                format!("Nothing is playing on {}.", self.name),
            )
        })?;
        body["mediaSessionId"] = json!(id);
        Ok(body)
    }

    async fn request(
        &mut self,
        request: Request,
        body: Value,
        reply: Option<Reply>,
    ) -> Result<(), WireError> {
        if self.pending.len() >= MAX_PENDING {
            let busy = || error(ErrorCode::Busy, "The Cast device is busy.");
            if !matches!(request, Request::Stop | Request::Reconnect) {
                if let Some(reply) = reply {
                    let _ = reply.send(Err(busy()));
                }
                return Ok(());
            }
            // stop() has already cleared the media, so STOP must still go out: drop the oldest wait.
            if let Some((_, displaced)) = self.pending.pop_first()
                && let Some(reply) = displaced.reply
            {
                let _ = reply.send(Err(busy()));
            }
        }
        let (destination, namespace) = if request.platform() {
            (PLATFORM, RECEIVER)
        } else {
            (&*self.app.transport, MEDIA)
        };
        let id = self
            .channel
            .send_request(destination, namespace, body)
            .await?;
        self.pending.insert(
            id,
            Pending {
                request,
                reply,
                generation: self.media.as_ref().map(|m| m.generation),
                deadline: Instant::now() + self.timings.request,
            },
        );
        Ok(())
    }

    async fn load(&mut self, request: LoadRequest, reply: Reply) -> Result<(), WireError> {
        let body = build_load(&request, &self.app.session);
        let id = match self
            .channel
            .send_request(&self.app.transport, MEDIA, body)
            .await
        {
            Ok(id) => id,
            Err(err @ WireError::Length(_)) => {
                let _ = reply.send(Err(error(
                    ErrorCode::Invalid,
                    "The request is too large for the Cast device.",
                )
                .with_source(err)));
                return Ok(());
            }
            Err(err) => return Err(err),
        };
        self.cancel_load("Replaced by a newer request.");
        self.late_stop = None;
        self.loaded = true;
        let mut media = Media::new(request, id, reply, self.timings);
        let initial = media.initial(&*self.clock);
        self.media = Some(media);
        self.emit.send(ConnectionEvent::Playback(initial));
        Ok(())
    }

    fn cancel_load(&mut self, reason: &str) {
        if let Some(loading) = self.media.as_mut().and_then(|m| m.loading.as_mut()) {
            loading.fail(ErrorCode::Cancelled, reason);
        }
    }

    async fn stop(&mut self, reply: Reply) -> Result<(), WireError> {
        self.cancel_load("Stopped.");
        let media = self.media.take();
        let id = media.as_ref().and_then(|m| m.id);
        if let Some(media) = media.filter(|m| m.loading.is_some()) {
            self.late_stop = Some((media.generation, id));
        }
        self.emit.send(ConnectionEvent::Playback(PlaybackStatus {
            at: self.clock.now_ms(),
            ..PlaybackStatus::IDLE
        }));
        if let Some(id) = id {
            self.request(
                Request::Stop,
                json!({"type": "STOP", "mediaSessionId": id}),
                Some(reply),
            )
            .await
        } else {
            let _ = reply.send(Ok(()));
            Ok(())
        }
    }

    async fn incoming(&mut self, incoming: Incoming) -> Result<Option<End>, WireError> {
        if incoming.namespace == CONNECTION && incoming.kind() == "CLOSE" {
            if incoming.source == PLATFORM {
                return Ok(Some(End {
                    by_receiver: false,
                    reason: format!("{} closed the connection.", self.name),
                }));
            }
            if incoming.source == self.app.transport
                && !self
                    .pending
                    .values()
                    .any(|p| p.request == Request::Reconnect)
            {
                self.request(Request::Reconnect, json!({"type": "GET_STATUS"}), None)
                    .await?;
            }
            return Ok(None);
        }
        let request_id = incoming.request_id();
        let platform = incoming.addressed_from(PLATFORM, RECEIVER);
        let media = incoming.addressed_from(&self.app.transport, MEDIA);
        let pending = request_id
            .filter(|id| {
                self.pending.get(id).is_some_and(|p| {
                    if p.request.platform() {
                        platform
                    } else {
                        media
                    }
                })
            })
            .and_then(|id| self.pending.remove(&id));

        if platform && incoming.kind() == "RECEIVER_STATUS" {
            if let Some(end) = self.receiver_status(&incoming.body["status"]) {
                return Ok(Some(end));
            }
        } else if media
            && let Some(end) = self
                .media_message(&incoming, request_id, pending.as_ref())
                .await?
        {
            return Ok(Some(end));
        }
        self.complete(pending, incoming.kind()).await?;
        Ok(None)
    }

    async fn complete(
        &mut self,
        pending: Option<Pending>,
        reply_type: &str,
    ) -> Result<(), WireError> {
        let Some(pending) = pending else {
            return Ok(());
        };
        if pending.request == Request::Reconnect && reply_type == "RECEIVER_STATUS" {
            return self.channel.connect_to(&self.app.transport).await;
        }
        if let Some(reply) = pending.reply {
            let refused = match pending.request {
                Request::Volume if reply_type != "RECEIVER_STATUS" => {
                    Some("refused the volume change.")
                }
                Request::Control
                    if matches!(
                        reply_type,
                        "LOAD_FAILED"
                            | "LOAD_CANCELLED"
                            | "INVALID_PLAYER_STATE"
                            | "INVALID_REQUEST"
                            | "ERROR"
                    ) =>
                {
                    Some("refused the request.")
                }
                _ => None,
            };
            let _ = reply.send(refused.map_or(Ok(()), |text| {
                Err(error(ErrorCode::Rejected, format!("{} {text}", self.name)))
            }));
        }
        Ok(())
    }

    fn receiver_status(&mut self, status: &Value) -> Option<End> {
        status.as_object()?;
        if let Some(volume) = self.volume.apply(status) {
            self.emit.send(volume);
        }
        let mut other = false;
        for app in apps(status) {
            if app.session == self.app.session {
                return None;
            }
            other = true;
        }
        let reason = if other {
            format!("{} switched to another app.", self.name)
        } else {
            format!("Casting was stopped on {}.", self.name)
        };
        Some(End {
            by_receiver: true,
            reason,
        })
    }

    async fn media_message(
        &mut self,
        incoming: &Incoming,
        id: Option<u32>,
        pending: Option<&Pending>,
    ) -> Result<Option<End>, WireError> {
        let status = incoming.kind() == "MEDIA_STATUS";
        let entries = incoming.body["status"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let entries: Vec<_> = entries
            .iter()
            .filter(|entry| entry.is_object())
            .take(8)
            .collect();
        let first = entries
            .iter()
            .find_map(|entry| entry["mediaSessionId"].as_u64());
        if let Some((stopped, prior)) = self.late_stop
            && id == Some(stopped)
        {
            self.late_stop = None;
            if status && let Some(session) = first.filter(|session| Some(*session) != prior) {
                self.last_adopted = self.last_adopted.max(session);
                self.request(
                    Request::Stop,
                    json!({"type": "STOP", "mediaSessionId": session}),
                    None,
                )
                .await?;
            }
            return Ok(None);
        }
        let Some(media) = self.media.as_mut() else {
            return Ok(None);
        };
        let load_reply = media.loading.is_some() && id == Some(media.generation);
        // A reply to a superseded LOAD or control cannot update the current media.
        if !load_reply
            && id.is_some()
            && pending.is_none_or(|p| p.generation != Some(media.generation))
        {
            return Ok(None);
        }
        if !status {
            if load_reply {
                let message = if incoming.kind() == "LOAD_CANCELLED" {
                    self.takeover().reason
                } else {
                    self.cannot_play(false)
                };
                self.load_error(ErrorCode::Rejected, message, 0.0);
            }
            return Ok(None);
        }
        if load_reply && let Some(session) = first {
            // The LOAD reply takes precedence over a provisional ID from a broadcast.
            media.id = Some(session);
            self.last_adopted = self.last_adopted.max(session);
        }
        let end = self.apply_entries(&entries);
        if load_reply && let Some(load) = self.media.as_mut().and_then(|media| media.loading.take())
        {
            let mut load = load;
            load.accept();
        }
        Ok(end)
    }

    fn apply_entries(&mut self, entries: &[&Value]) -> Option<End> {
        let media = self.media.as_mut()?;
        for entry in entries {
            let Some(id) = entry["mediaSessionId"].as_u64() else {
                continue;
            };
            if media.id.is_none()
                && media.loading.is_some()
                && id > self.last_adopted
                && entry["media"]["contentId"] == media.request.url
                && entry["playerState"] != "IDLE"
            {
                media.id = Some(id);
                self.last_adopted = id;
            }
            match media.id {
                Some(ours) if ours == id => {}
                Some(ours) if id > ours && media.loading.is_none() => return Some(self.takeover()),
                _ => continue,
            }
            match media.apply(entry) {
                Update::Ignore => {}
                Update::Status(state, pos) => {
                    self.emit.send(ConnectionEvent::Playback(media.status(
                        state,
                        pos,
                        None,
                        &*self.clock,
                    )));
                }
                Update::End(state, pos) => {
                    self.end_media(state, pos, None);
                    return None;
                }
                Update::Error(pos) => {
                    self.load_error(ErrorCode::Rejected, self.cannot_play(true), pos);
                    return None;
                }
                Update::Takeover => return Some(self.takeover()),
            }
            if let Some(loading) = media.loading.as_mut() {
                loading.accept();
            }
        }
        if entries.is_empty() && media.id.is_some() && media.loading.is_none() {
            let pos = media.position();
            self.end_media(PlaybackState::Idle, pos, None);
        }
        None
    }

    fn cannot_play(&self, after_start: bool) -> String {
        let Some(media) = &self.media else {
            return String::new();
        };
        let verb = if after_start {
            "could not play"
        } else {
            "cannot play"
        };
        if media.request.live {
            format!("{} {verb} the live stream.", self.name)
        } else {
            format!("{} {verb} \"{}\".", self.name, media.request.title)
        }
    }

    fn takeover(&self) -> End {
        End {
            by_receiver: true,
            reason: format!("Another device started playing on {}.", self.name),
        }
    }

    fn load_error(&mut self, code: ErrorCode, message: String, pos: f64) {
        if let Some(load) = self.media.as_mut().and_then(|m| m.loading.as_mut())
            && load.reply.is_some()
        {
            if let Some(mut load) = self.media.take().and_then(|m| m.loading) {
                load.fail(code, message);
            }
        } else {
            self.end_media(PlaybackState::Error, pos, Some(message));
        }
    }

    fn end_media(&mut self, state: PlaybackState, pos: f64, error: Option<String>) {
        if let Some(mut media) = self.media.take() {
            self.emit.send(ConnectionEvent::Playback(media.status(
                state,
                pos,
                error,
                &*self.clock,
            )));
            if let Some(mut load) = media.loading {
                load.accept();
            }
        }
    }
}
