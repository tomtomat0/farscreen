use crate::describe::{didl_for, format_time, parse_time, volume_max};
use crate::formats::{bare_mime, match_mime, sink_of};
use crate::soap::{Arguments, Endpoint, SOAP_TIMEOUT, WireError, checked_url, send};
use farscreen_core::{
    ConnectionEvent, EventSender, Lease, LoadRequest, Opened, ReceiverConnection, Result, Task,
    WallClock, events, spawn_scoped,
};
use farscreen_model::{
    ErrorCode, FarscreenError, MediaKind, PlaybackState, PlaybackStatus, Receiver,
};
use farscreen_net::{Client, Request};
use http::StatusCode;
use std::net::IpAddr;
use std::rc::Rc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, sleep, sleep_until};

const RETRY_DELAY: Duration = Duration::from_millis(400);
const MAX_POLL_FAILURES: u8 = 5;
const MAX_START_POLLS: u8 = 12;

enum Control {
    Load(Box<LoadRequest>),
    Play,
    Pause,
    Seek(f64),
    Stop,
}

enum Volume {
    Level(f64),
    Mute(bool),
}

type Reply = oneshot::Sender<Result<()>>;
type Call<T> = (T, Reply);

struct Connection {
    transport: mpsc::Sender<Call<Control>>,
    volume: mpsc::Sender<Call<Volume>>,
    close: mpsc::Sender<()>,
    _running: Lease,
}

impl ReceiverConnection for Connection {
    fn load(&self, request: LoadRequest) -> Task<Result<()>> {
        ask(&self.transport, Control::Load(Box::new(request)))
    }

    fn play(&self) -> Task<Result<()>> {
        ask(&self.transport, Control::Play)
    }

    fn pause(&self) -> Task<Result<()>> {
        ask(&self.transport, Control::Pause)
    }

    fn seek(&self, position_sec: f64) -> Task<Result<()>> {
        ask(&self.transport, Control::Seek(position_sec))
    }

    fn stop(&self) -> Task<Result<()>> {
        ask(&self.transport, Control::Stop)
    }

    fn set_volume(&self, level: f64) -> Task<Result<()>> {
        ask(&self.volume, Volume::Level(level))
    }

    fn set_muted(&self, muted: bool) -> Task<Result<()>> {
        ask(&self.volume, Volume::Mute(muted))
    }

    fn close(&self) -> Task<()> {
        let close = self.close.clone();
        let transport = self.transport.clone();
        Box::pin(async move {
            let _ = close.try_send(());
            transport.closed().await;
        })
    }
}

fn ask<T: 'static>(queue: &mpsc::Sender<Call<T>>, command: T) -> Task<Result<()>> {
    let queue = queue.clone();
    Box::pin(async move {
        let (reply, result) = oneshot::channel();
        queue.send((command, reply)).await.map_err(|_| closed())?;
        result.await.map_err(|_| closed())?
    })
}

fn closed() -> FarscreenError {
    FarscreenError::new(ErrorCode::Closed, "The connection is closed.")
}

fn still_wanted(reply: Option<&Reply>) -> Result<()> {
    // Let a request already on the wire finish, then skip the remaining actions.
    if reply.is_some_and(Reply::is_closed) {
        return Err(FarscreenError::new(
            ErrorCode::Cancelled,
            "Replaced by a newer request.",
        ));
    }
    Ok(())
}

pub(crate) async fn open(
    client: Client,
    clock: Rc<dyn WallClock>,
    poll_interval: Duration,
    receiver: Receiver,
) -> Result<Opened<dyn ReceiverConnection, ConnectionEvent>> {
    let invalid = || {
        FarscreenError::new(
            ErrorCode::Invalid,
            "The device advertised an invalid control address.",
        )
    };
    let host = receiver.host.parse::<IpAddr>().map_err(|_| invalid())?;
    let endpoint = |address, service, kind| {
        let url = checked_url(receiver.meta.get(address)?, host)?;
        Endpoint::new(url, receiver.meta.get(service)?, kind)
    };
    let av = endpoint("avUrl", "avType", "AVTransport").ok_or_else(invalid)?;
    let rc = if receiver
        .meta
        .get("rcUrl")
        .is_some_and(|url| !url.is_empty())
    {
        Some(endpoint("rcUrl", "rcType", "RenderingControl").ok_or_else(invalid)?)
    } else {
        None
    };
    let scpd = match receiver.meta.get("rcScpd").filter(|url| !url.is_empty()) {
        Some(raw) => Some(checked_url(raw, host).ok_or_else(invalid)?),
        None => None,
    };
    let sink = sink_of(&receiver).to_owned();

    let (events, stream) = events();
    call_av(&client, &av, "GetTransportInfo", &[], SOAP_TIMEOUT).await?;
    let mut rendering = Rendering {
        client: client.clone(),
        rc,
        maximum: 100.0,
    };
    if let Some(rc) = &rendering.rc {
        if let Some(scpd) = scpd
            && let Ok(response) = send(
                &client,
                Request::get(scpd.as_str()),
                Duration::from_millis(2500),
            )
            .await
            && response.status == StatusCode::OK
            && let Ok(Some(value)) = volume_max(&String::from_utf8_lossy(&response.body))
        {
            rendering.maximum = value;
        }
        let level = call_rc(&client, rc, "GetVolume", &[])
            .await
            .ok()
            .and_then(|args| args.get("CurrentVolume")?.parse::<f64>().ok())
            .map(|value| value / rendering.maximum)
            .filter(|value| value.is_finite())
            .map(|value| value.clamp(0.0, 1.0));
        let muted = call_rc(&client, rc, "GetMute", &[])
            .await
            .ok()
            .is_some_and(|args| {
                args.get("CurrentMute")
                    .is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
            });
        if level.is_some() {
            events.send(ConnectionEvent::Volume { level, muted });
        }
    }
    let (transport, mut av_calls) = mpsc::channel(16);
    let (volume, mut rc_calls) = mpsc::channel(16);
    let (close, mut closing) = mpsc::channel(1);
    let mut owner = Transport {
        av,
        client,
        sink,
        clock,
        events,
        poll_interval,
        current: None,
        next_poll: None,
    };
    let running = spawn_scoped("DLNA connection", async move {
        // RenderingControl can run while AVTransport is changing state.
        let event = tokio::select! {
            biased;
            signal = closing.recv() => {
                if signal.is_none() {
                    return Ok(());
                }
                if owner.current.take().is_some() {
                    let _ = owner.call("Stop", &[], Duration::from_secs(2)).await;
                }
                Some(terminated(false, "closed"))
            }
            lost = owner.run(&mut av_calls) => lost,
            () = rendering.run(&mut rc_calls) => None,
        };
        if let Some(event) = event {
            owner.events.send(event);
        }
        Ok(())
    });
    let handle: Rc<dyn ReceiverConnection> = Rc::new(Connection {
        transport,
        volume,
        close,
        _running: running,
    });
    Ok(Opened {
        handle,
        events: stream,
    })
}

fn terminated(by_receiver: bool, reason: impl Into<String>) -> ConnectionEvent {
    ConnectionEvent::Closed {
        by_receiver,
        reason: reason.into(),
    }
}

async fn call_av(
    client: &Client,
    endpoint: &Endpoint,
    action: &'static str,
    extra: &[(&str, &str)],
    timeout: Duration,
) -> Result<Arguments, WireError> {
    let mut args = vec![("InstanceID", "0")];
    args.extend_from_slice(extra);
    endpoint.call(client, action, &args, timeout).await
}

async fn call_rc(
    client: &Client,
    endpoint: &Endpoint,
    action: &'static str,
    extra: &[(&str, &str)],
) -> Result<Arguments, WireError> {
    let mut args = vec![("InstanceID", "0"), ("Channel", "Master")];
    args.extend_from_slice(extra);
    endpoint.call(client, action, &args, SOAP_TIMEOUT).await
}

struct Rendering {
    client: Client,
    rc: Option<Endpoint>,
    maximum: f64,
}

impl Rendering {
    async fn run(self, calls: &mut mpsc::Receiver<Call<Volume>>) {
        while let Some((command, reply)) = calls.recv().await {
            if !reply.is_closed() {
                let _ = reply.send(self.control(command).await);
            }
        }
    }

    async fn control(&self, command: Volume) -> Result<()> {
        let rc = self.rc.as_ref().ok_or_else(|| {
            FarscreenError::new(ErrorCode::Unsupported, "This device has no remote volume.")
        })?;
        match command {
            Volume::Level(level) if level.is_finite() => {
                let desired = (level.clamp(0.0, 1.0) * self.maximum).round().to_string();
                call_rc(
                    &self.client,
                    rc,
                    "SetVolume",
                    &[("DesiredVolume", &desired)],
                )
                .await?;
            }
            Volume::Level(_) => {
                return Err(FarscreenError::new(
                    ErrorCode::Invalid,
                    "This is not a valid volume.",
                ));
            }
            Volume::Mute(muted) => {
                let desired = if muted { "1" } else { "0" };
                call_rc(&self.client, rc, "SetMute", &[("DesiredMute", desired)]).await?;
            }
        }
        Ok(())
    }
}

struct Playback {
    kind: MediaKind,
    live: bool,
    seekable: bool,
    duration: Option<f64>,
    pending_seek: Option<f64>,
    last_position: f64,
    has_played: bool,
    stopped_polls: u8,
    failures: u8,
}

struct Transport {
    av: Endpoint,
    client: Client,
    sink: String,
    clock: Rc<dyn WallClock>,
    events: EventSender<ConnectionEvent>,
    poll_interval: Duration,
    current: Option<Playback>,
    next_poll: Option<Instant>,
}

impl Transport {
    async fn run(&mut self, calls: &mut mpsc::Receiver<Call<Control>>) -> Option<ConnectionEvent> {
        loop {
            tokio::select! {
                biased;
                command = calls.recv() => {
                    let (command, reply) = command?;
                    if !reply.is_closed() {
                        let result = self.control(command, &reply).await;
                        let _ = reply.send(result);
                    }
                }
                info = self.read_poll() => {
                    // A control discards any read in flight before it changes the current load.
                    if let Some(closed) = self.accept_poll(info).await {
                        return Some(closed);
                    }
                    self.next_poll = self.current.as_ref().map(|_| Instant::now() + self.poll_interval);
                }
            }
        }
    }

    async fn call(
        &self,
        action: &'static str,
        args: &[(&str, &str)],
        limit: Duration,
    ) -> Result<Arguments, WireError> {
        call_av(&self.client, &self.av, action, args, limit).await
    }

    async fn control(&mut self, command: Control, reply: &Reply) -> Result<()> {
        match command {
            Control::Load(request) => self.load(&request, reply).await,
            Control::Play => {
                self.transition("Play", &[("Speed", "1")], Some(reply))
                    .await
            }
            Control::Pause => self.transition("Pause", &[], Some(reply)).await,
            Control::Seek(position) => self.seek(position, Some(reply)).await,
            Control::Stop => {
                self.next_poll = None;
                let result = self.call("Stop", &[], SOAP_TIMEOUT).await;
                // Close still owes the TV a Stop if it interrupts this request.
                if matches!(&result, Ok(_) | Err(WireError::Fault { .. })) {
                    self.current = None;
                }
                match result {
                    Ok(_) | Err(WireError::Fault { .. }) => {
                        self.status(PlaybackState::Idle, 0.0, None, None);
                        Ok(())
                    }
                    Err(error) => Err(error.into()),
                }
            }
        }
    }

    async fn load(&mut self, request: &LoadRequest, reply: &Reply) -> Result<()> {
        let mime = match_mime(&self.sink, &request.mime)
            .unwrap_or_else(|| bare_mime(&request.mime).to_owned());
        let didl = didl_for(request, &mime);
        let start = request
            .start_sec
            .filter(|value| value.is_finite() && *value > 0.0);
        let duration = request
            .duration_sec
            .filter(|value| !request.live && value.is_finite() && *value > 0.0);
        let pending_seek = start.filter(|_| request.seekable);
        self.next_poll = None;
        self.current = Some(Playback {
            kind: request.kind,
            live: request.live,
            seekable: request.seekable,
            duration,
            pending_seek,
            last_position: 0.0,
            has_played: false,
            stopped_polls: 0,
            failures: 0,
        });
        self.status(PlaybackState::Loading, start.unwrap_or(0.0), duration, None);
        let uri = [
            ("CurrentURI", request.url.as_str()),
            ("CurrentURIMetaData", didl.as_str()),
        ];
        match self.call("SetAVTransportURI", &uri, SOAP_TIMEOUT).await {
            Err(WireError::Fault { code, .. }) => {
                tracing::debug!(code, "SetAVTransportURI failed, retrying after Stop");
                still_wanted(Some(reply))?;
                let _ = self.call("Stop", &[], SOAP_TIMEOUT).await;
                still_wanted(Some(reply))?;
                if self
                    .call("SetAVTransportURI", &uri, SOAP_TIMEOUT)
                    .await
                    .is_err()
                {
                    still_wanted(Some(reply))?;
                    let plain_uri = [
                        ("CurrentURI", request.url.as_str()),
                        ("CurrentURIMetaData", ""),
                    ];
                    self.call("SetAVTransportURI", &plain_uri, SOAP_TIMEOUT)
                        .await?;
                }
            }
            result => {
                result?;
            }
        }
        self.transition("Play", &[("Speed", "1")], Some(reply))
            .await?;
        // A successful Play changed the TV even if the caller stopped waiting.
        if reply.is_closed()
            && let Some(state) = self.current.as_mut()
        {
            state.pending_seek = None;
        }
        self.next_poll = Some(Instant::now() + self.poll_interval);
        Ok(())
    }

    async fn transition(
        &self,
        action: &'static str,
        args: &[(&str, &str)],
        reply: Option<&Reply>,
    ) -> Result<()> {
        let mut retries = 4;
        loop {
            still_wanted(reply)?;
            match self.call(action, args, SOAP_TIMEOUT).await {
                Ok(_) => return Ok(()),
                Err(WireError::Fault { code: 701, .. }) if retries > 0 => {
                    retries -= 1;
                    sleep(RETRY_DELAY).await;
                }
                Err(error) => return Err(error.into()),
            }
        }
    }

    async fn seek(&mut self, position: f64, reply: Option<&Reply>) -> Result<()> {
        if !self.current.as_ref().is_some_and(|state| state.seekable) {
            return Err(FarscreenError::new(
                ErrorCode::Unsupported,
                "This stream cannot be rewound or skipped.",
            ));
        }
        if !position.is_finite() {
            return Err(FarscreenError::new(
                ErrorCode::Invalid,
                "This is not a valid playback position.",
            ));
        }
        let position = position.max(0.0);
        self.transition(
            "Seek",
            &[("Unit", "REL_TIME"), ("Target", &format_time(position))],
            reply,
        )
        .await?;
        if let Some(state) = self.current.as_mut() {
            state.last_position = position;
            state.pending_seek = None;
        }
        Ok(())
    }

    async fn read_poll(&self) -> Result<(Arguments, Arguments), WireError> {
        let Some(deadline) = self.next_poll else {
            return std::future::pending().await;
        };
        sleep_until(deadline).await;
        let transport = self.call("GetTransportInfo", &[], SOAP_TIMEOUT).await?;
        let position = match self.call("GetPositionInfo", &[], SOAP_TIMEOUT).await {
            Err(WireError::Fault { .. }) => Arguments::new(),
            result => result?,
        };
        Ok((transport, position))
    }

    async fn accept_poll(
        &mut self,
        result: Result<(Arguments, Arguments), WireError>,
    ) -> Option<ConnectionEvent> {
        let state = self.current.as_mut()?;
        let (transport, info) = match result {
            Ok(info) => info,
            Err(error) => {
                state.failures += 1;
                if state.failures >= MAX_POLL_FAILURES {
                    self.current = None;
                    return Some(terminated(false, FarscreenError::from(error).message));
                }
                return None;
            }
        };
        state.failures = 0;
        let duration = if state.live {
            None
        } else {
            info.get("TrackDuration")
                .and_then(|value| parse_time(value))
                .filter(|&value| value > 0.0)
                .or(state.duration)
        };
        let position = info
            .get("RelTime")
            .and_then(|value| parse_time(value))
            .unwrap_or(state.last_position);
        let status = match transport.get("CurrentTransportState").map(String::as_str) {
            Some("PLAYING") => PlaybackState::Playing,
            Some("PAUSED_PLAYBACK") => PlaybackState::Paused,
            Some("TRANSITIONING") if state.has_played => PlaybackState::Buffering,
            Some("TRANSITIONING") => PlaybackState::Loading,
            _ => return self.stopped(duration),
        };
        state.stopped_polls = 0;
        if matches!(status, PlaybackState::Playing | PlaybackState::Paused) {
            state.has_played = true;
            state.last_position = position;
            state.duration = duration;
        }
        if status == PlaybackState::Playing
            && let Some(target) = state.pending_seek.take()
        {
            if let Err(error) = self.seek(target, None).await {
                tracing::info!("could not resume at {target}s: {error}");
            }
            return None;
        }
        let position = state.last_position;
        self.status(status, position, duration, None);
        None
    }

    fn stopped(&mut self, duration: Option<f64>) -> Option<ConnectionEvent> {
        let state = self.current.as_mut()?;
        state.stopped_polls = state.stopped_polls.saturating_add(1);
        if !state.has_played {
            if state.kind == MediaKind::Image {
                self.status(PlaybackState::Playing, 0.0, None, None);
            } else if state.stopped_polls >= MAX_START_POLLS {
                self.current = None;
                self.status(
                    PlaybackState::Error,
                    0.0,
                    duration,
                    Some("The device could not play this."),
                );
            }
            return None;
        }
        if state.stopped_polls < 2 {
            return None;
        }
        let near_end = duration
            .is_some_and(|length| state.last_position >= length - 5.0_f64.max(length * 0.03));
        let last = state.last_position;
        self.current = None;
        if !near_end {
            return Some(terminated(true, "Playback was stopped on the device."));
        }
        self.status(
            PlaybackState::Ended,
            duration.unwrap_or(last),
            duration,
            None,
        );
        None
    }

    fn status(
        &self,
        state: PlaybackState,
        position_sec: f64,
        duration_sec: Option<f64>,
        error: Option<&str>,
    ) {
        self.events.send(ConnectionEvent::Playback(PlaybackStatus {
            state,
            position_sec,
            duration_sec,
            at: self.clock.now_ms(),
            error: error.map(str::to_owned),
        }));
    }
}
