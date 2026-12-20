//! Control connection to one receiver page, surviving short interruptions and page reloads.

use crate::device::{Device, Volume};
use farscreen_core::{
    ConnectionEvent, ConnectionFeatures, EventSender, Lease, LoadRequest, Opened,
    ReceiverConnection, Result, RtcChannel, RtcChannelEvent, RtcLink, Task, Want, events, ids,
    spawn_scoped,
};
use farscreen_model::{
    ErrorCode, FarscreenError, PageRtcState, PlaybackState, PlaybackStatus, ReceiverToServer,
    RtcSignal, ServerToReceiver, WebSubtitle,
};
use std::cell::RefCell;
use std::rc::{Rc, Weak};
use std::time::Duration;
use tokio::sync::oneshot;

/// Time for the page to react to a load at all.
const LOAD_TIMEOUT: Duration = Duration::from_secs(12);

/// What [`Conn`] has to do once its state is no longer borrowed: calls into the page, the
/// listeners and the waiting callers happen only then.
enum Effect {
    Page(ServerToReceiver),
    Event(ConnectionEvent),
    Settle(oneshot::Sender<Result<()>>, Result<()>),
    Rtc(EventSender<RtcChannelEvent>, RtcChannelEvent),
    /// Dropped outside the borrow: leases and senders.
    Discard(Box<dyn std::any::Any>),
    Released,
}

struct ActiveMedia {
    /// Wire id, new for every load: late messages about earlier content never match.
    id: String,
    request: LoadRequest,
    subtitle: Option<usize>,
    want_playing: bool,
    status: PlaybackStatus,
    heard: bool,
    pending: Option<oneshot::Sender<Result<()>>>,
}

struct ActiveRtc {
    id: String,
    /// Tells the channel handles apart.
    token: u64,
    events: EventSender<RtcChannelEvent>,
    paused: bool,
}

enum Active {
    Media(Box<ActiveMedia>),
    Rtc(ActiveRtc),
}

#[derive(Default)]
struct State {
    active: Option<Active>,
    resume_timer: Option<Lease>,
    ended: bool,
    /// Volume was changed while the page was away. The page remembers everything else itself.
    volume_due: bool,
    next_token: u64,
}

/// The connection as the device sees it. The handle given out is [`BrowserConnection`].
pub(crate) struct Conn {
    me: Weak<Conn>,
    device: Rc<Device>,
    /// A page that kept playing reports so within this time after a reconnect; else it was reloaded.
    resume: Duration,
    events: EventSender<ConnectionEvent>,
    state: RefCell<State>,
}

impl Conn {
    /// A new connection and the queue of its events, with the current volume already in it.
    pub(crate) fn open(
        device: Rc<Device>,
        resume: Duration,
    ) -> (Rc<Self>, Opened<dyn ReceiverConnection, ConnectionEvent>) {
        let (sender, stream) = events();
        let conn = Rc::new_cyclic(|me| Self {
            me: me.clone(),
            device: device.clone(),
            resume,
            events: sender,
            state: RefCell::default(),
        });
        let Volume { level, muted } = device.volume();
        conn.events.send(ConnectionEvent::Volume {
            level: Some(level),
            muted,
        });
        let handle: Rc<dyn ReceiverConnection> = Rc::new(BrowserConnection(conn.clone()));
        let opened = Opened {
            handle,
            events: stream,
        };
        (conn, opened)
    }

    fn apply(&self, effects: Vec<Effect>) {
        for effect in effects {
            match effect {
                Effect::Page(message) => self.device.send(message),
                Effect::Event(event) => {
                    self.events.send(event);
                }
                Effect::Settle(pending, result) => {
                    let _ = pending.send(result);
                }
                Effect::Rtc(channel, event) => {
                    channel.send(event);
                }
                Effect::Discard(value) => drop(value),
                Effect::Released => self.device.released(self),
            }
        }
    }

    /// Runs `change` on the state and then its effects.
    fn with<T>(&self, change: impl FnOnce(&mut State, &mut Vec<Effect>) -> T) -> T {
        let mut effects = Vec::new();
        let result = change(&mut self.state.borrow_mut(), &mut effects);
        self.apply(effects);
        result
    }

    fn now(&self) -> u64 {
        self.device.now_ms()
    }

    fn closed_error(&self) -> FarscreenError {
        let name = self.device.name();
        FarscreenError::new(
            ErrorCode::Closed,
            format!("The connection to {name} is closed."),
        )
    }

    fn usable(&self, state: &State) -> Result<()> {
        if state.ended {
            return Err(self.closed_error());
        }
        Ok(())
    }

    /// Runs `change` on the media that plays, or fails when nothing does.
    fn with_media<T>(
        &self,
        change: impl FnOnce(&mut ActiveMedia, &mut Vec<Effect>, u64) -> Result<T>,
    ) -> Result<T> {
        let now = self.now();
        self.with(|state, effects| {
            self.usable(state)?;
            let Some(Active::Media(media)) = &mut state.active else {
                return Err(FarscreenError::new(
                    ErrorCode::Invalid,
                    "Nothing is playing.",
                ));
            };
            change(media, effects, now)
        })
    }

    // ---- files --------------------------------------------------------------------------------

    fn start_load(&self, request: LoadRequest) -> Result<(String, oneshot::Receiver<Result<()>>)> {
        let now = self.now();
        let urls = self.device.clone();
        self.with(|state, effects| {
            self.usable(state)?;
            drop_active(
                state,
                effects,
                ErrorCode::Cancelled,
                "Something else was started instead.",
            );
            let position_sec = if request.seekable {
                request.start_sec.unwrap_or(0.0)
            } else {
                0.0
            };
            let (pending, accepted) = oneshot::channel();
            let media = ActiveMedia {
                id: ids::random_id(9),
                subtitle: request.active_subtitle,
                want_playing: true,
                status: PlaybackStatus {
                    state: PlaybackState::Loading,
                    position_sec,
                    duration_sec: request.duration_sec,
                    at: now,
                    error: None,
                },
                request,
                heard: false,
                pending: Some(pending),
            };
            effects.push(Effect::Page(load_message(&media, &urls)));
            let id = media.id.clone();
            state.active = Some(Active::Media(Box::new(media)));
            Ok((id, accepted))
        })
    }

    /// The page took too long. If it was heard from, it is merely slow to fetch the first seconds.
    fn load_timed_out(&self, id: &str) -> Result<()> {
        let name = self.device.name();
        self.with(|state, effects| {
            let Some(Active::Media(media)) = &mut state.active else {
                return Ok(());
            };
            if media.id != id {
                return Ok(());
            }
            if let Some(pending) = media.pending.take() {
                effects.push(Effect::Discard(Box::new(pending)));
            }
            if media.heard {
                Ok(())
            } else {
                let text = format!("{name} did not answer.");
                Err(FarscreenError::new(ErrorCode::Unreachable, text))
            }
        })
    }

    fn change_volume(
        &self,
        state: &mut State,
        effects: &mut Vec<Effect>,
        volume: Volume,
        connected: bool,
    ) {
        self.device.set_volume(volume);
        state.volume_due = !connected;
        effects.push(Effect::Page(ServerToReceiver::Volume {
            level: volume.level,
            muted: volume.muted,
        }));
    }

    fn set_volume_now(&self, change: impl FnOnce(Volume) -> Volume) -> Result<()> {
        let volume = change(self.device.volume());
        let connected = self.device.connected();
        self.with(|state, effects| {
            self.usable(state)?;
            self.change_volume(state, effects, volume, connected);
            Ok(())
        })
    }

    // ---- live ---------------------------------------------------------------------------------

    fn start_rtc(&self, want: Want) -> Result<Opened<dyn RtcChannel, RtcChannelEvent>> {
        let name = self.device.name();
        let (webrtc, connected) = (self.device.webrtc(), self.device.connected());
        let (sender, stream) = events();
        let token = self.with(|state, effects| {
            self.usable(state)?;
            if !webrtc {
                let text = format!("The browser on {name} cannot show live video.");
                return Err(FarscreenError::new(ErrorCode::Unsupported, text));
            }
            if !connected {
                let text = format!("{name} is not connected right now.");
                return Err(FarscreenError::new(ErrorCode::Unreachable, text));
            }
            drop_active(
                state,
                effects,
                ErrorCode::Cancelled,
                "Something else was started instead.",
            );
            state.next_token += 1;
            // The caller may use its session id again for a second peer connection, so the page
            // gets a fresh one.
            let rtc = ActiveRtc {
                id: ids::random_id(9),
                token: state.next_token,
                events: sender,
                paused: false,
            };
            effects.push(Effect::Page(ServerToReceiver::RtcStart {
                session_id: rtc.id.clone(),
                audio: want.audio,
                video: want.video,
            }));
            state.active = Some(Active::Rtc(rtc));
            Ok(state.next_token)
        })?;
        let handle: Rc<dyn RtcChannel> = Rc::new(PageRtcChannel {
            conn: self.me.clone(),
            token,
        });
        Ok(Opened {
            handle,
            events: stream,
        })
    }

    /// Runs `change` on the live session of the channel `token`, if it is still the active one.
    fn with_rtc(&self, token: u64, change: impl FnOnce(&mut State, &mut Vec<Effect>)) {
        self.with(|state, effects| {
            let ours = matches!(&state.active, Some(Active::Rtc(rtc)) if rtc.token == token);
            if ours && !state.ended {
                change(state, effects);
            }
        });
    }

    // ---- called by the device -------------------------------------------------------------------

    /// A message from the page.
    pub(crate) fn handle(&self, message: ReceiverToServer) {
        let now = self.now();
        let name = self.device.name();
        let leave = self.with(|state, effects| {
            if state.ended {
                return false;
            }
            if let ReceiverToServer::Volume { level, muted } = message {
                effects.push(Effect::Event(ConnectionEvent::Volume {
                    level: Some(level),
                    muted,
                }));
                return false;
            }
            let Some(session_id) = session_of(&message) else {
                return false;
            };
            let active_id = match &state.active {
                Some(Active::Media(media)) => &media.id,
                Some(Active::Rtc(rtc)) => &rtc.id,
                None => return false,
            };
            if session_id != active_id {
                return false;
            }
            if matches!(message, ReceiverToServer::Leave { .. }) {
                return true;
            }
            let resumed = state.resume_timer.is_some();
            stop_resume_timer(state, effects);
            if let Some(Active::Rtc(rtc)) = &state.active {
                let event = match message {
                    ReceiverToServer::RtcSignal { signal, .. } => {
                        Some(RtcChannelEvent::Signal(signal))
                    }
                    ReceiverToServer::RtcState { state, .. } => {
                        Some(RtcChannelEvent::Link(link_of(state)))
                    }
                    _ => None,
                };
                if let Some(event) = event {
                    effects.push(Effect::Rtc(rtc.events.clone(), event));
                }
                if resumed {
                    effects.push(Effect::Page(ServerToReceiver::Paused {
                        session_id: rtc.id.clone(),
                        paused: rtc.paused,
                    }));
                }
            } else if let ReceiverToServer::MediaState {
                state: playback,
                position_sec,
                duration_sec,
                error,
                ..
            } = message
            {
                let report = Report {
                    state: playback,
                    position_sec,
                    duration_sec,
                    error,
                };
                media_state(state, effects, report, resumed, now, &name);
            }
            false
        });
        if leave {
            self.finish(true, "Stopped on the receiving screen.".into());
            self.device.send(ServerToReceiver::Idle);
        }
    }

    /// The socket dropped; the page may come back within the grace period.
    pub(crate) fn interrupted(&self) {
        let now = self.now();
        self.with(|state, effects| {
            stop_resume_timer(state, effects);
            if state.ended {
                return;
            }
            let Some(Active::Media(media)) = &mut state.active else {
                return;
            };
            // Keeps 'paused' and 'ended' as they are.
            if media.pending.is_some() || media.status.state != PlaybackState::Playing {
                return;
            }
            media.status = PlaybackStatus {
                position_sec: position(&media.status, now),
                state: PlaybackState::Buffering,
                at: now,
                ..media.status.clone()
            };
            effects.push(Effect::Event(ConnectionEvent::Playback(
                media.status.clone(),
            )));
        });
    }

    /// The page is back: sends a volume change it missed. Called before the welcome, because the
    /// page reports its own volume on welcome and that report must not undo the change.
    pub(crate) fn send_due_volume(&self) {
        let (volume, connected) = (self.device.volume(), self.device.connected());
        self.with(|state, effects| {
            if !state.ended && state.volume_due {
                self.change_volume(state, effects, volume, connected);
            }
        });
    }

    /// The page is back, either the same one (it goes on by itself) or freshly loaded.
    pub(crate) fn reattached(&self) {
        self.send_due_volume(); // normally done already
        let me = self.me.clone();
        let resume = self.resume;
        self.with(|state, effects| {
            if state.ended {
                return;
            }
            if state.active.is_none() {
                effects.push(Effect::Page(ServerToReceiver::Idle));
                return;
            }
            stop_resume_timer(state, effects);
            state.resume_timer = Some(spawn_scoped("browser page resume", async move {
                tokio::time::sleep(resume).await;
                if let Some(conn) = me.upgrade() {
                    conn.restore();
                }
                Ok(())
            }));
        });
    }

    /// The grace period is over.
    pub(crate) fn lost(&self) {
        let name = self.device.name();
        let reason = format!("{name} closed the Farscreen page or went offline.");
        self.finish(true, reason);
    }

    /// Says goodbye: the page stops and shows its waiting screen.
    pub(crate) fn close_now(&self) {
        self.with(|state, effects| {
            if state.ended {
                return;
            }
            match &state.active {
                Some(Active::Rtc(rtc)) => effects.push(Effect::Page(ServerToReceiver::RtcStop {
                    session_id: rtc.id.clone(),
                })),
                Some(Active::Media(media)) => {
                    effects.push(Effect::Page(ServerToReceiver::MediaStop {
                        session_id: media.id.clone(),
                    }))
                }
                None => {}
            }
            effects.push(Effect::Page(ServerToReceiver::Idle));
        });
        self.finish(false, "Disconnected.".into());
    }

    // ---- internals ----------------------------------------------------------------------------

    fn restore(&self) {
        let device = self.device.clone();
        self.with(|state, effects| {
            if let Some(lease) = state.resume_timer.take() {
                lease.keep(); // this is the timer's own task
            }
            match state.active.take() {
                Some(Active::Rtc(rtc)) => {
                    // The peer connection died with the old page; the session opens a new channel.
                    effects.push(Effect::Page(ServerToReceiver::Idle));
                    let failed = RtcChannelEvent::Link(RtcLink::Failed);
                    effects.push(Effect::Rtc(rtc.events.clone(), failed));
                    effects.push(Effect::Discard(Box::new(rtc.events)));
                }
                Some(Active::Media(media)) => {
                    let over = matches!(
                        media.status.state,
                        PlaybackState::Ended | PlaybackState::Error
                    );
                    effects.push(Effect::Page(if over {
                        ServerToReceiver::Idle
                    } else {
                        load_message(&media, &device)
                    }));
                    state.active = Some(Active::Media(media));
                }
                None => {}
            }
        });
    }

    fn finish(&self, by_receiver: bool, reason: String) {
        self.with(|state, effects| {
            if state.ended {
                return;
            }
            state.ended = true;
            let code = if by_receiver {
                ErrorCode::Closed
            } else {
                ErrorCode::Cancelled
            };
            drop_active(state, effects, code, &reason);
            effects.push(Effect::Released);
            effects.push(Effect::Event(ConnectionEvent::Closed {
                by_receiver,
                reason,
            }));
        });
    }
}

/// Forgets the active content without telling the page.
fn drop_active(state: &mut State, effects: &mut Vec<Effect>, code: ErrorCode, reason: &str) {
    stop_resume_timer(state, effects);
    match state.active.take() {
        Some(Active::Media(mut media)) => {
            if let Some(pending) = media.pending.take() {
                let error = FarscreenError::new(code, reason);
                effects.push(Effect::Settle(pending, Err(error)));
            }
        }
        Some(Active::Rtc(rtc)) => effects.push(Effect::Discard(Box::new(rtc.events))),
        None => {}
    }
}

fn stop_resume_timer(state: &mut State, effects: &mut Vec<Effect>) {
    if let Some(lease) = state.resume_timer.take() {
        effects.push(Effect::Discard(Box::new(lease)));
    }
}

/// A `media.state` message.
struct Report {
    state: PlaybackState,
    position_sec: f64,
    duration_sec: Option<f64>,
    error: Option<String>,
}

fn media_state(
    state: &mut State,
    effects: &mut Vec<Effect>,
    report: Report,
    resumed: bool,
    now: u64,
    name: &str,
) {
    let Some(Active::Media(media)) = &mut state.active else {
        return;
    };
    media.heard = true;
    let duration_sec = if media.request.live {
        None
    } else {
        report.duration_sec.or(media.request.duration_sec)
    };
    let mut status = PlaybackStatus {
        state: report.state,
        position_sec: finite_or_zero(report.position_sec),
        duration_sec: duration_sec.filter(|d| d.is_finite()),
        at: now,
        error: None,
    };
    if report.state == PlaybackState::Error {
        let error = report
            .error
            .filter(|e| !e.is_empty())
            .unwrap_or_else(|| format!("{name} could not play this file."));
        if let Some(pending) = media.pending.take() {
            state.active = None;
            let error = FarscreenError::new(ErrorCode::Rejected, error);
            effects.push(Effect::Settle(pending, Err(error)));
            return;
        }
        status.error = Some(error);
    }
    media.status = status.clone();
    let id = media.id.clone();
    if resumed && report.state == PlaybackState::Playing && !media.want_playing {
        // Asked for while the page was away.
        effects.push(Effect::Page(ServerToReceiver::MediaPause {
            session_id: id,
        }));
    } else if resumed && report.state == PlaybackState::Paused && media.want_playing {
        effects.push(Effect::Page(ServerToReceiver::MediaPlay { session_id: id }));
    } else if matches!(report.state, PlaybackState::Playing | PlaybackState::Paused) {
        // The person may use the buttons on the page.
        media.want_playing = report.state == PlaybackState::Playing;
    }
    effects.push(Effect::Event(ConnectionEvent::Playback(status)));
    if !matches!(report.state, PlaybackState::Loading | PlaybackState::Idle)
        && let Some(pending) = media.pending.take()
    {
        effects.push(Effect::Settle(pending, Ok(())));
    }
}

fn load_message(media: &ActiveMedia, device: &Device) -> ServerToReceiver {
    let request = &media.request;
    let start_sec = if request.seekable && !request.live {
        media.status.position_sec
    } else {
        0.0
    };
    let subtitles = request.subtitles.iter().map(|s| WebSubtitle {
        url: device.local_url(&s.url),
        label: s.label.clone(),
        language: s.language.clone(),
    });
    ServerToReceiver::MediaLoad {
        session_id: media.id.clone(),
        url: device.local_url(&request.url),
        mime: request.mime.clone(),
        kind: request.kind,
        title: request.title.clone(),
        start_sec,
        autoplay: media.want_playing,
        subtitles: subtitles.collect(),
        active_subtitle: media.subtitle.and_then(|i| u32::try_from(i).ok()),
    }
}

fn session_of(message: &ReceiverToServer) -> Option<&str> {
    match message {
        ReceiverToServer::RtcSignal { session_id, .. }
        | ReceiverToServer::RtcState { session_id, .. }
        | ReceiverToServer::MediaState { session_id, .. }
        | ReceiverToServer::Leave { session_id } => Some(session_id),
        _ => None,
    }
}

fn link_of(state: PageRtcState) -> RtcLink {
    match state {
        PageRtcState::Connecting => RtcLink::Connecting,
        PageRtcState::Connected => RtcLink::Connected,
        PageRtcState::Disconnected => RtcLink::Disconnected,
        PageRtcState::Failed => RtcLink::Failed,
    }
}

fn finite_or_zero(value: f64) -> f64 {
    if value.is_finite() { value } else { 0.0 }
}

/// Position now, counted on while playing.
fn position(status: &PlaybackStatus, now: u64) -> f64 {
    if status.state != PlaybackState::Playing {
        return status.position_sec;
    }
    let played = now.saturating_sub(status.at) as f64 / 1000.0;
    let position = status.position_sec + played;
    status.duration_sec.map_or(position, |d| position.min(d))
}

/// The handle that sessions hold. Dropping it ends the connection like [`close`](Self::close):
/// the page is told to stop, since nobody would send it anything any more.
pub(crate) struct BrowserConnection(Rc<Conn>);

impl Drop for BrowserConnection {
    fn drop(&mut self) {
        self.0.close_now();
    }
}

impl ReceiverConnection for BrowserConnection {
    fn features(&self) -> ConnectionFeatures {
        ConnectionFeatures {
            subtitle: true,
            rtc: true,
            ..ConnectionFeatures::default()
        }
    }

    fn load(&self, request: LoadRequest) -> Task<Result<()>> {
        let conn = self.0.clone();
        Box::pin(async move {
            let (id, mut accepted) = conn.start_load(request)?;
            match tokio::time::timeout(LOAD_TIMEOUT, &mut accepted).await {
                Ok(Ok(result)) => result,
                Ok(Err(_)) => Err(FarscreenError::new(
                    ErrorCode::Cancelled,
                    "Something else was started instead.",
                )),
                Err(_) => match accepted.try_recv() {
                    Ok(result) => result,
                    Err(_) => conn.load_timed_out(&id),
                },
            }
        })
    }

    fn play(&self) -> Task<Result<()>> {
        let conn = self.0.clone();
        Box::pin(async move {
            conn.with_media(|media, effects, _| {
                media.want_playing = true;
                let session_id = media.id.clone();
                effects.push(Effect::Page(ServerToReceiver::MediaPlay { session_id }));
                Ok(())
            })
        })
    }

    fn pause(&self) -> Task<Result<()>> {
        let conn = self.0.clone();
        Box::pin(async move {
            conn.with_media(|media, effects, now| {
                media.status.position_sec = position(&media.status, now);
                media.status.at = now;
                media.want_playing = false;
                let session_id = media.id.clone();
                effects.push(Effect::Page(ServerToReceiver::MediaPause { session_id }));
                Ok(())
            })
        })
    }

    fn seek(&self, position_sec: f64) -> Task<Result<()>> {
        let conn = self.0.clone();
        Box::pin(async move {
            conn.with_media(|media, effects, now| {
                if !media.request.seekable || media.request.live {
                    let text = "This stream cannot be moved to another position.";
                    return Err(FarscreenError::new(ErrorCode::Unsupported, text));
                }
                let target = finite_or_zero(position_sec).max(0.0);
                media.status.position_sec = target;
                media.status.at = now;
                effects.push(Effect::Page(ServerToReceiver::MediaSeek {
                    session_id: media.id.clone(),
                    position_sec: target,
                }));
                Ok(())
            })
        })
    }

    fn stop(&self) -> Task<Result<()>> {
        let conn = self.0.clone();
        Box::pin(async move {
            conn.with(|state, effects| {
                let Some(Active::Media(media)) = &state.active else {
                    return;
                };
                let session_id = media.id.clone();
                drop_active(
                    state,
                    effects,
                    ErrorCode::Cancelled,
                    "Playback was stopped.",
                );
                effects.push(Effect::Page(ServerToReceiver::MediaStop { session_id }));
            });
            Ok(())
        })
    }

    fn set_volume(&self, level: f64) -> Task<Result<()>> {
        let conn = self.0.clone();
        Box::pin(async move {
            if !level.is_finite() {
                return Err(FarscreenError::new(ErrorCode::Invalid, "Not a volume."));
            }
            conn.set_volume_now(|volume| Volume {
                level: level.clamp(0.0, 1.0),
                ..volume
            })
        })
    }

    fn set_muted(&self, muted: bool) -> Task<Result<()>> {
        let conn = self.0.clone();
        Box::pin(async move { conn.set_volume_now(|volume| Volume { muted, ..volume }) })
    }

    fn set_subtitle(&self, index: Option<usize>) -> Task<Result<()>> {
        let conn = self.0.clone();
        Box::pin(async move {
            conn.with_media(|media, effects, _| {
                if index.is_some_and(|i| i >= media.request.subtitles.len()) {
                    let text = "That subtitle does not exist.";
                    return Err(FarscreenError::new(ErrorCode::Invalid, text));
                }
                media.subtitle = index;
                effects.push(Effect::Page(ServerToReceiver::MediaSubtitle {
                    session_id: media.id.clone(),
                    index: index.and_then(|i| u32::try_from(i).ok()),
                }));
                Ok(())
            })
        })
    }

    fn open_rtc(
        &self,
        _session_id: String,
        want: Want,
    ) -> Task<Result<Opened<dyn RtcChannel, RtcChannelEvent>>> {
        let conn = self.0.clone();
        Box::pin(async move { conn.start_rtc(want) })
    }

    fn close(&self) -> Task<()> {
        let conn = self.0.clone();
        Box::pin(async move { conn.close_now() })
    }
}

/// Signaling to the page for one live session. A newer session makes it inert.
struct PageRtcChannel {
    conn: Weak<Conn>,
    token: u64,
}

impl RtcChannel for PageRtcChannel {
    fn send(&self, signal: RtcSignal) {
        let Some(conn) = self.conn.upgrade() else {
            return;
        };
        conn.with_rtc(self.token, |state, effects| {
            if let Some(Active::Rtc(rtc)) = &state.active {
                effects.push(Effect::Page(ServerToReceiver::RtcSignal {
                    session_id: rtc.id.clone(),
                    signal,
                }));
            }
        });
    }

    fn set_paused(&self, paused: bool) {
        let Some(conn) = self.conn.upgrade() else {
            return;
        };
        conn.with_rtc(self.token, |state, effects| {
            if let Some(Active::Rtc(rtc)) = &mut state.active {
                rtc.paused = paused;
                effects.push(Effect::Page(ServerToReceiver::Paused {
                    session_id: rtc.id.clone(),
                    paused,
                }));
            }
        });
    }

    fn close(&self) {
        let Some(conn) = self.conn.upgrade() else {
            return;
        };
        // A channel that was replaced already must not stop the newer content.
        conn.with_rtc(self.token, |state, effects| {
            if let Some(Active::Rtc(rtc)) = state.active.take() {
                effects.push(Effect::Page(ServerToReceiver::RtcStop {
                    session_id: rtc.id,
                }));
                effects.push(Effect::Discard(Box::new(rtc.events)));
            }
        });
    }
}

impl Drop for PageRtcChannel {
    fn drop(&mut self) {
        self.close();
    }
}
