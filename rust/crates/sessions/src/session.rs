//! One receiver in use. A task with a mailbox works towards what the user wants (section 2.5 of
//! the architecture): connecting is one future that only closing ends, the delivery of the newest
//! wish is another that a newer wish replaces, controls run one at a time beside it, and volume
//! changes go out at once with the newest value winning.
//!
//! The futures of the task share its state in a `RefCell` and never hold a borrow across an
//! `.await`. Nobody outside the task changes that state except through the methods below, which
//! only record a wish and wake the task.

mod connect;
mod deliver;

use crate::plan::{LivePlan, PlanSource};
use crate::queue::{CurrentMedia, MediaSnapshot, Member, Outcome, current_position};
use crate::shared::{SharedStreams, StreamLease};
use farscreen_core::{
    BaseDeps, ConnectionEvent, Drivers, EngineClient, Event, EventSender, EventStream, Lease,
    LiveStreamEvent, LiveStreamService, LoadRequest, MediaLibrary, MediaSink, MirrorFormat, Opened,
    Pipeline, PipelineEvent, PlayerAction, PlayerStatus, ReceiverConnection, ReceiverRegistry,
    Result, RtcChannel, RtcChannelEvent, RtcLink, Shown, SourcesService, Task, events, ids,
    spawn_logged,
};
use farscreen_model::{
    AuthPrompt, AuthPromptKind, ErrorCode, FarscreenError, LatencyClass, MediaItem, NoticeLevel,
    PlaybackState, PlaybackStatus, PortalSource, Receiver, SessionState, SessionStats, SourceSpec,
    TransportKind,
};
use futures_util::FutureExt;
use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::future::{pending, ready};
use std::net::IpAddr;
use std::panic::AssertUnwindSafe;
use std::rc::{Rc, Weak};
use std::time::Duration;
use tokio::sync::{oneshot, watch};
use tokio::time::Instant;

/// Time limits of a session. The defaults are those of `session.ts`.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionTimeouts {
    /// Connecting, with every retry of one attempt.
    pub connect: Duration,
    /// One request to a receiver (load, play, volume and so on).
    pub request: Duration,
    /// Preparing a file, and opening a mirroring stream.
    pub prepare: Duration,
    /// Finding out what the engine can do.
    pub engine_ready: Duration,
    /// Starting a capture or a live stream. Longer than the engine's and the streams' own limits,
    /// so that their more precise errors reach the user.
    pub capture_start: Duration,
    /// A WebRTC link that does not connect in this time failed.
    pub rtc_connect: Duration,
    /// A WebRTC link that stays disconnected this long failed.
    pub rtc_disconnected: Duration,
    /// Closing a connection or stopping what it played.
    pub close: Duration,
    /// Nobody fetched the stream after this long: tell the user about firewalls.
    pub fetch: Duration,
    /// A connection that lasts this long after a reconnect counts as healthy again.
    pub healthy: Duration,
    /// Waits between reconnects, the last one repeating.
    pub backoff: Vec<Duration>,
}

impl Default for SessionTimeouts {
    fn default() -> Self {
        let ms = Duration::from_millis;
        Self {
            connect: ms(20_000),
            request: ms(15_000),
            prepare: ms(30_000),
            engine_ready: ms(25_000),
            capture_start: ms(62_000),
            rtc_connect: ms(20_000),
            rtc_disconnected: ms(8000),
            close: ms(5000),
            fetch: ms(15_000),
            healthy: ms(30_000),
            backoff: [500, 2000, 4000, 8000, 15_000, 15_000].map(ms).to_vec(),
        }
    }
}

/// What every session uses.
pub(crate) struct Services {
    pub base: BaseDeps,
    pub engine: Rc<dyn EngineClient>,
    pub registry: Rc<dyn ReceiverRegistry>,
    pub drivers: Drivers,
    pub live: Rc<dyn LiveStreamService>,
    pub media: Rc<dyn MediaLibrary>,
    pub sources: Rc<dyn SourcesService>,
    pub streams: Rc<SharedStreams>,
    pub timeouts: SessionTimeouts,
    numbers: Cell<u64>,
}

impl Services {
    #[expect(clippy::too_many_arguments, reason = "one per service")]
    pub fn new(
        base: BaseDeps,
        engine: Rc<dyn EngineClient>,
        registry: Rc<dyn ReceiverRegistry>,
        drivers: Drivers,
        live: Rc<dyn LiveStreamService>,
        media: Rc<dyn MediaLibrary>,
        sources: Rc<dyn SourcesService>,
        timeouts: SessionTimeouts,
    ) -> Self {
        Self {
            streams: SharedStreams::new(live.clone()),
            base,
            engine,
            registry,
            drivers,
            live,
            media,
            sources,
            timeouts,
            numbers: Cell::new(0),
        }
    }

    /// Numbers for sessions, deliveries, connections and prompts: never the same twice.
    pub fn next_number(&self) -> u64 {
        let n = self.numbers.get() + 1;
        self.numbers.set(n);
        n
    }

    pub fn now(&self) -> u64 {
        self.base.clock.now_ms()
    }
}

/// What a session needs from its manager. Called without any borrow of the session held.
pub(crate) trait Host {
    fn current_media(&self) -> Option<CurrentMedia>;
    /// Where a receiver that joins (or lost) the current item should start.
    fn media_position(&self) -> f64;
    /// A receiver finished, failed or was stopped.
    fn media_progress(&self);
    fn changed(&self);
    /// What `session` captured is gone, or could not even be started: then it was not `running`.
    fn source_ended(&self, session: &Rc<Session>, source: SourceSpec, reason: &str, running: bool);
    /// `session` shows something else than the user wished for with `wish`. `declined`: because the
    /// desktop's dialog was closed without that choice, or nobody answered it.
    fn shows_instead(&self, session: &Session, wish: &SourceSpec, declined: bool);
    /// The desktop shares what `session` wished for.
    fn agreed(&self, session: &Session, wish: &SourceSpec);
    /// Another receiver waits for the same dialog as `session`, or shows already what was chosen there.
    fn asks_elsewhere(&self, session: &Session) -> bool;
    /// The connection of `session` was lost while the desktop asked about its wish, and with it the dialog.
    /// Now it starts again.
    fn asks_again(&self, session: &Rc<Session>);
    /// A session gave up its wish, or got only sound for it: it needs no dialog any more.
    fn asks_nothing(&self);
    /// The session is over, closed here or by the receiver.
    fn removed(&self, session: &Rc<Session>);
}

/// How waiting for a wish ended.
pub(crate) enum Waited {
    Done(Result<()>),
    /// The user has to type a code or password first.
    Prompted(AuthPromptKind),
}

struct Waiter {
    at_prompt: bool,
    reply: oneshot::Sender<Waited>,
}

type Reply = oneshot::Sender<Result<()>>;

/// Progress of one queue item on this receiver.
struct MediaProgress {
    id: u64,
    serial: u64,
    item: MediaItem,
    status: PlaybackStatus,
    outcome: Outcome,
    /// Added to positions the receiver reports: a converted stream that cannot seek starts at 0.
    offset_sec: f64,
    /// Final states count only after the receiver showed signs of playing this item: right after
    /// a load many still report the end of the one before.
    armed: bool,
    loaded_at: Option<u64>,
}

struct Conn {
    handle: Rc<dyn ReceiverConnection>,
    number: u64,
    _events: Lease,
}

/// What the receiver gets now.
struct Delivery {
    id: u64,
    /// The progress this delivery plays, by its id.
    media: Option<u64>,
    frozen: bool,
    kind: Kind,
    forward: Vec<Lease>,
    /// Until a new peer connection is up: told when it is, or when it failed.
    rtc_wait: Option<oneshot::Sender<Result<()>>>,
}

impl Delivery {
    /// A stream of its own that repeats the picture at which it was paused.
    fn is_still(&self) -> bool {
        self.media.is_none() && matches!(&self.kind, Kind::Stream { lease, .. } if lease.is_still())
    }

    /// Whether loading may show the receiver more than what it has now. Not where it is paused on its own,
    /// as the stream is live for others then. Resuming loads it again anyway.
    fn may_load(&self) -> bool {
        matches!(self.kind, Kind::Stream { paused_by_receiver, .. } if !paused_by_receiver)
    }

    fn has_old_picture(&self) -> bool {
        matches!(self.kind, Kind::Stream { old_picture, .. } if old_picture)
    }

    /// The receiver has nothing to play until it loads the stream again.
    fn must_load(&self) -> bool {
        self.may_load() && matches!(self.kind, Kind::Stream { cut_off: true, .. })
    }
}

enum Kind {
    Rtc {
        plan: LivePlan,
        pipeline: Rc<dyn Pipeline>,
        channel: Rc<dyn RtcChannel>,
    },
    Pcm {
        plan: LivePlan,
        pipeline: Rc<dyn Pipeline>,
        sink: Rc<dyn MediaSink>,
    },
    Mirror {
        plan: LivePlan,
        pipeline: Rc<dyn Pipeline>,
        sink: Rc<dyn MediaSink>,
        format: MirrorFormat,
        with_sound: bool,
    },
    Stream {
        plan: LivePlan,
        lease: StreamLease,
        played: bool,
        paused_by_receiver: bool,
        fetched: bool,
        /// The stream has ended the connection of the receiver since it was loaded.
        cut_off: bool,
        /// The receiver stands still at a picture of another source than the stream has now.
        old_picture: bool,
    },
    Url {
        request: LoadRequest,
        _lease: Lease,
    },
}

impl Kind {
    fn plan(&self) -> Option<&LivePlan> {
        match self {
            Self::Rtc { plan, .. }
            | Self::Pcm { plan, .. }
            | Self::Mirror { plan, .. }
            | Self::Stream { plan, .. } => Some(plan),
            Self::Url { .. } => None,
        }
    }

    fn plan_mut(&mut self) -> Option<&mut LivePlan> {
        match self {
            Self::Rtc { plan, .. }
            | Self::Pcm { plan, .. }
            | Self::Mirror { plan, .. }
            | Self::Stream { plan, .. } => Some(plan),
            Self::Url { .. } => None,
        }
    }

    fn pipeline(&self) -> Option<Rc<dyn Pipeline>> {
        match self {
            Self::Rtc { pipeline, .. }
            | Self::Pcm { pipeline, .. }
            | Self::Mirror { pipeline, .. } => Some(pipeline.clone()),
            _ => None,
        }
    }

    /// A pipeline of its own, as opposed to something the receiver fetches.
    fn is_realtime(&self) -> bool {
        matches!(
            self,
            Self::Rtc { .. } | Self::Pcm { .. } | Self::Mirror { .. }
        )
    }

    fn is_fetched(&self) -> bool {
        matches!(self, Self::Stream { .. } | Self::Url { .. })
    }
}

enum ControlKind {
    Pause(bool),
    SyncMediaPause,
    Seek {
        delivery: u64,
        position: f64,
    },
    Subtitle(Option<usize>),
    /// After a failed item: the receiver still plays the one before, whose URLs go away.
    StopIfIdle {
        conn: u64,
    },
}

struct Control {
    kind: ControlKind,
    reply: Option<Reply>,
}

struct Prompt {
    kind: AuthPromptKind,
    error: Option<String>,
    order: u64,
    answer: oneshot::Sender<String>,
}

#[derive(Default)]
struct Timers {
    retry: Option<Instant>,
    healthy: Option<Instant>,
    fetch: Option<(Instant, u64)>,
    rtc: Option<(Instant, u64)>,
}

impl Timers {
    fn next(&self) -> Option<Instant> {
        let all = [
            self.retry,
            self.healthy,
            self.fetch.map(|t| t.0),
            self.rtc.map(|t| t.0),
        ];
        all.into_iter().flatten().min()
    }
}

struct State {
    desired: SourceSpec,
    /// What the desktop shared last for this receiver, or the sound alone that it got, while `desired` was
    /// not shown yet. The receiver still gets it as long as there is a delivery.
    before: Option<SourceSpec>,
    /// The delivery, or what is kept in `still`, was switched to `desired`, and the desktop may still ask
    /// about that.
    asked: bool,
    /// The pause ends once the desktop shares what is wished for now, and stays if it does not.
    unpause: bool,
    /// `desired` was shown, and this only takes it up again after a failure.
    resuming: bool,
    state: SessionState,
    transport: Option<TransportKind>,
    latency: Option<LatencyClass>,
    error: Option<String>,
    code: Option<ErrorCode>,
    stats: Option<SessionStats>,
    volume: Option<f64>,
    muted: bool,
    paused: bool,

    conn: Option<Conn>,
    delivery: Option<Delivery>,
    /// A stream that the receiver is loading; the delivery before stays until it is there.
    pending: Option<Delivery>,
    /// What was paused when the receiver was lost. It gets the same picture again, and not a newer one.
    still: Option<Delivery>,
    media: Option<MediaProgress>,

    closed: bool,
    ever_active: bool,
    /// Whether what is wished for now was seen or heard, and not only something before it.
    wish_shown: bool,
    /// The receiver gets only sound, which says nothing about what the desktop shares.
    only_sound: bool,
    attempts: usize,
    /// Connecting or delivering.
    busy: bool,
    /// Position to continue at, over the queue's: a seek in a converted stream, a reconnect.
    resume_at: Option<(u64, f64)>,
    prompt: Option<Prompt>,
    /// Asked for a secret since the last wish. Waiters that stop at a prompt return at once.
    prompted: Option<AuthPromptKind>,

    waiters: Vec<Waiter>,
    /// A wish is not done yet.
    working: bool,
    last: Option<(ErrorCode, String)>,

    // For the task: what it has to do next.
    apply: bool,
    interrupt: Option<FarscreenError>,
    wire_lost: bool,
    controls: VecDeque<Control>,
    wanted_volume: Option<f64>,
    wanted_muted: Option<bool>,
    volume_waiters: Vec<Reply>,
    timers: Timers,
}

impl State {
    /// What to plan for the current wish; None for the queue. Taking up again what the user chose
    /// in the desktop's dialog is no reason to ask once more, however long the receiver was away.
    fn plan_source(&self) -> Option<PlanSource> {
        if self.resuming && self.desired.portal() == Some(PortalSource::New) {
            return Some(PlanSource::Desktop {
                source_id: PortalSource::Chosen.id().to_owned(),
            });
        }
        PlanSource::of(&self.desired)
    }

    /// The user has paused what is delivered next. Not so what they have chosen since.
    fn starts_paused(&self) -> bool {
        self.paused && !self.unpause
    }

    /// Whether `d` is the picture at which the user has paused, for a receiver that comes back. Also while
    /// the desktop asks whether something else shall follow.
    fn is_paused_at(&self, d: &Delivery) -> bool {
        self.paused && (self.asked || !self.unpause) && d.is_still()
    }

    fn drop_still(&mut self) {
        if self.still.take().is_some() {
            self.asked &= self.delivery.is_some();
        }
    }

    /// Whether `next` shows the source of `old`, which may have got another name since, see `plan_source`.
    fn same_source(&self, old: &LivePlan, next: &LivePlan) -> bool {
        let renamed = self.resuming
            && old.portal() == Some(PortalSource::New)
            && next.portal() == Some(PortalSource::Chosen);
        renamed || old.source_id() == next.source_id()
    }

    /// What the receiver still gets, if that is not `desired`.
    fn still_shown(&self) -> Option<&SourceSpec> {
        self.before.as_ref().filter(|_| self.delivery.is_some())
    }
}

/// Mailbox of a session task.
enum Msg {
    /// Something was asked for: look at the state.
    Wake,
    Connection(u64, Option<ConnectionEvent>),
    Pipeline(u64, Option<PipelineEvent>),
    Channel(u64, Option<RtcChannelEvent>),
    Stream(u64, Option<LiveStreamEvent>),
    KeyFrame(u64),
}

/// Passes `replaces` and `comes_after` on to the events of the same source. Never `is_last`:
/// the end of one pipeline is not the end of the mailbox.
impl Event for Msg {
    fn replaces(&self, older: &Self) -> bool {
        match (self, older) {
            (Self::Wake, Self::Wake) => true,
            (Self::KeyFrame(a), Self::KeyFrame(b)) => a == b,
            (Self::Connection(a, Some(x)), Self::Connection(b, Some(y))) if a == b => x.replaces(y),
            (Self::Pipeline(a, Some(x)), Self::Pipeline(b, Some(y))) if a == b => x.replaces(y),
            (Self::Stream(a, Some(x)), Self::Stream(b, Some(y))) if a == b => x.replaces(y),
            _ => false,
        }
    }

    fn comes_after(&self, older: &Self) -> bool {
        match (self, older) {
            (Self::Connection(a, Some(x)), Self::Connection(b, Some(y))) if a == b => {
                x.comes_after(y)
            }
            (Self::Pipeline(a, Some(x)), Self::Pipeline(b, Some(y))) if a == b => x.comes_after(y),
            (Self::Stream(a, Some(x)), Self::Stream(b, Some(y))) if a == b => x.comes_after(y),
            _ => false,
        }
    }
}

/// One receiver in use.
pub(crate) struct Session {
    /// For the state.
    pub id: String,
    /// For streams and prompts.
    pub number: u64,
    pub receiver_id: String,
    started_at: u64,
    svc: Rc<Services>,
    host: Weak<dyn Host>,
    st: RefCell<State>,
    mailbox: EventSender<Msg>,
    ended: watch::Sender<bool>,
}

pub(crate) fn portal(which: PortalSource) -> SourceSpec {
    SourceSpec::Display {
        source_id: which.id().to_owned(),
        display_id: None,
    }
}

/// The error of something that was given up.
pub(crate) fn cancelled() -> FarscreenError {
    FarscreenError::new(ErrorCode::Cancelled, "Cancelled.")
}

/// Errors carry their cause, which cannot be copied; the user only sees code and sentence.
pub(crate) fn copy(error: &FarscreenError) -> FarscreenError {
    FarscreenError::new(error.code, error.message.clone())
}

fn failure(code: ErrorCode, text: impl Into<String>) -> FarscreenError {
    FarscreenError::new(code, text)
}

/// Runs `undo` when dropped, unless disarmed.
struct OnDrop<F: FnOnce()>(Option<F>);

impl<F: FnOnce()> OnDrop<F> {
    fn disarm(mut self) {
        self.0 = None;
    }
}

impl<F: FnOnce()> Drop for OnDrop<F> {
    fn drop(&mut self) {
        if let Some(undo) = self.0.take() {
            undo();
        }
    }
}

/// The output of an optional task, or never.
async fn maybe<T>(task: &mut Option<Task<T>>) -> T {
    match task {
        Some(task) => task.await,
        None => pending().await,
    }
}

async fn sleep_until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => pending().await,
    }
}

/// Addresses as both sides write them: no IPv4-mapped prefix.
fn same_address(a: IpAddr, b: IpAddr) -> bool {
    a.to_canonical() == b.to_canonical()
}

impl Session {
    /// Starts the task. With `after`, it begins once that earlier session with the same receiver
    /// has ended.
    pub fn start(
        svc: Rc<Services>,
        host: Weak<dyn Host>,
        receiver_id: String,
        source: SourceSpec,
        after: Option<Rc<Session>>,
    ) -> Rc<Self> {
        let (mailbox, inbox) = events();
        let (ended, _) = watch::channel(false);
        let session = Rc::new(Self {
            id: ids::random_id(9),
            number: svc.next_number(),
            receiver_id,
            started_at: svc.now(),
            host,
            st: RefCell::new(State {
                desired: source,
                before: None,
                asked: false,
                unpause: false,
                resuming: false,
                state: SessionState::Connecting,
                transport: None,
                latency: None,
                error: None,
                code: None,
                stats: None,
                volume: None,
                muted: false,
                paused: false,
                conn: None,
                delivery: None,
                pending: None,
                still: None,
                media: None,
                closed: false,
                ever_active: false,
                wish_shown: false,
                only_sound: false,
                attempts: 0,
                busy: false,
                resume_at: None,
                prompt: None,
                prompted: None,
                waiters: Vec::new(),
                working: false,
                last: None,
                apply: false,
                interrupt: None,
                wire_lost: false,
                controls: VecDeque::new(),
                wanted_volume: None,
                wanted_muted: None,
                volume_waiters: Vec::new(),
                timers: Timers::default(),
            }),
            svc,
            mailbox,
            ended,
        });
        let after = after.map(|s| s.ended.subscribe());
        let task = session.clone();
        tokio::task::spawn_local(async move {
            if let Some(mut after) = after {
                let _ = after.wait_for(|ended| *ended).await;
            }
            let run = AssertUnwindSafe(task.clone().run(inbox))
                .catch_unwind()
                .await;
            if let Err(panic) = run {
                task.broke(&*panic);
            }
            task.ended.send_replace(true);
        });
        session
    }

    fn host(&self) -> Option<Rc<dyn Host>> {
        self.host.upgrade()
    }

    fn changed(&self) {
        if let Some(host) = self.host() {
            host.changed();
        }
    }

    fn notice(&self, level: NoticeLevel, text: String) {
        self.svc
            .base
            .notices
            .add(level, text, Some(&self.receiver_id));
    }

    fn receiver(&self) -> Option<Receiver> {
        self.svc.registry.get(&self.receiver_id)
    }

    fn name(&self) -> String {
        self.receiver()
            .map_or_else(|| "The receiver".to_owned(), |r| r.name)
    }

    fn lost(&self) -> FarscreenError {
        let text = format!("The connection to {} was lost.", self.name());
        failure(ErrorCode::Closed, text)
    }

    fn wake(&self) {
        self.mailbox.send(Msg::Wake);
    }

    // ---- what the manager reads ------------------------------------------------------------------

    pub fn view(&self) -> farscreen_model::Session {
        let st = self.st.borrow();
        let with_sound = st.delivery.as_ref().and_then(|d| match &d.kind {
            Kind::Mirror { with_sound, .. } => Some(*with_sound),
            kind => kind.plan().map(|plan| plan.audio.is_some()),
        });
        farscreen_model::Session {
            id: self.id.clone(),
            receiver_id: self.receiver_id.clone(),
            source: st.still_shown().unwrap_or(&st.desired).clone(),
            state: st.state,
            transport: st.transport,
            latency: st.latency,
            started_at: self.started_at,
            error: st.error.clone(),
            error_code: st.code,
            stats: st.stats.clone(),
            volume: st.volume,
            muted: st.muted,
            with_sound,
        }
    }

    pub fn desired(&self) -> SourceSpec {
        self.st.borrow().desired.clone()
    }

    /// What the desktop shares for this receiver now, whatever is wished for.
    pub fn shared(&self) -> Option<SourceSpec> {
        let st = self.st.borrow();
        let plan = st.delivery.as_ref().and_then(|d| d.kind.plan());
        // Without a picture nothing of the source is sent.
        plan?.portal()?;
        let shown = st.wish_shown.then_some(&st.desired);
        st.still_shown().or(shown).cloned()
    }

    /// The same for one that takes its picture up again, by the name that the desktop has for it then.
    pub fn shared_soon(&self) -> Option<SourceSpec> {
        let st = self.st.borrow();
        let away = st.delivery.is_none() && !st.only_sound;
        let back = away && st.resuming && st.state != SessionState::Error;
        let Some(PlanSource::Desktop { source_id }) = st.plan_source().filter(|_| back) else {
            return None;
        };
        PortalSource::of(&source_id).map(portal)
    }

    /// The receiver still gets something else than the current wish, about which the desktop may ask.
    pub fn is_changing(&self) -> bool {
        self.st.borrow().still_shown().is_some()
    }

    /// What was shown last, when the current wish never was.
    pub fn before(&self) -> Option<SourceSpec> {
        self.st.borrow().before.clone()
    }

    /// Something running waits for the desktop's answer.
    pub fn is_asked(&self) -> bool {
        self.st.borrow().asked
    }

    /// It is paused and has the picture of `source` already, only by another name. It keeps both: under the
    /// new name there would be another pipeline without that picture. Not where others share the stream, which
    /// change it for all.
    pub fn keeps(&self, source: &SourceSpec) -> bool {
        let st = self.st.borrow();
        let own = (st.delivery.as_ref()).is_some_and(|d| match d.kind {
            Kind::Stream {
                paused_by_receiver, ..
            } => !paused_by_receiver,
            _ => true,
        });
        let paused = st.paused && own && st.wish_shown && !st.resuming;
        paused && !st.desired.is_same(source) && is_again(&st.desired, source)
    }

    /// Sound alone is the same for every screen. Calls it by the name of the one that is shown elsewhere.
    pub fn rename_sound(&self, wish: &SourceSpec, shown: &SourceSpec) {
        let mut st = self.st.borrow_mut();
        if st.desired.is_same(wish) && st.only_sound {
            st.desired = shown.clone();
            st.resuming = false;
        }
    }

    /// The receiver got only sound so far, whatever screen is wished for.
    pub fn only_sound(&self) -> bool {
        self.st.borrow().only_sound
    }

    /// The outcome of the current wish is not known yet.
    pub fn is_working(&self) -> bool {
        self.st.borrow().working
    }

    /// The receiver gets something now, and does not wait to be tried again.
    pub fn is_delivering(&self) -> bool {
        self.st.borrow().delivery.is_some()
    }

    /// The current wish was shown before, and a failure interrupted it since.
    pub fn resuming(&self) -> bool {
        self.st.borrow().resuming
    }

    /// It shows something, or takes that up again by itself. Not when the user has chosen this receiver
    /// again and that did not work yet.
    pub fn is_sending(&self) -> bool {
        let st = self.st.borrow();
        match st.state {
            SessionState::Active | SessionState::Paused => true,
            SessionState::Reconnecting => st.resuming || !st.working && st.last.is_none(),
            _ => false,
        }
    }

    fn plan_source(&self) -> Option<PlanSource> {
        self.st.borrow().plan_source()
    }

    pub fn failed(&self) -> bool {
        self.st.borrow().state == SessionState::Error
    }

    /// Whether what the user wished for last was ever seen or heard.
    pub fn was_shown(&self) -> bool {
        self.st.borrow().wish_shown
    }

    pub fn connected(&self) -> bool {
        self.st.borrow().conn.is_some()
    }

    pub fn is_closed(&self) -> bool {
        self.st.borrow().closed
    }

    pub fn media(&self) -> Option<MediaSnapshot> {
        let st = self.st.borrow();
        st.media.as_ref().map(|m| MediaSnapshot {
            serial: m.serial,
            outcome: m.outcome,
            status: m.status.clone(),
        })
    }

    pub fn member(&self) -> Member {
        Member {
            media: self.media(),
            failed: self.failed(),
            connected: self.connected(),
        }
    }

    /// The question to the user, and when it was asked.
    pub fn prompt(&self) -> Option<(u64, AuthPrompt)> {
        let st = self.st.borrow();
        st.prompt.as_ref().map(|p| {
            let prompt = AuthPrompt {
                receiver_id: self.receiver_id.clone(),
                kind: p.kind,
                error: p.error.clone(),
            };
            (p.order, prompt)
        })
    }

    /// Key of the plan for the current live source, when it applies.
    pub fn wanted_key(&self) -> Option<String> {
        let source = self.plan_source().filter(|_| !self.is_closed())?;
        let caps = self.svc.engine.known_capabilities()?;
        let receiver = self.receiver()?;
        self.plan(&source, &receiver, &caps)
            .ok()
            .map(|plan| plan.key)
    }

    // ---- wishes ---------------------------------------------------------------------------------

    /// Show `source`, connecting first if needed. A source shows up unpaused, but not before the desktop has
    /// agreed to it: until then, and if somebody declines, what is paused is still what it was. So is what is
    /// sent already and only chosen again.
    pub fn show(&self, source: SourceSpec) {
        {
            let mut st = self.st.borrow_mut();
            if st.closed {
                return;
            }
            // One that is only away for a moment would show it again.
            let shows = st.delivery.is_some() || st.state == SessionState::Reconnecting;
            let shown = (st.wish_shown && shows).then(|| st.desired.clone());
            let asks = |s: &SourceSpec| s.portal().is_some();
            let before = st.before.take().or(shown);
            let again = before.as_ref().is_some_and(|s| is_again(s, &source));
            // Everything else shows up at once.
            let stays = |s: &SourceSpec| asks(s) || *s == SourceSpec::Audio;
            st.before = before.filter(|s| stays(s) && asks(&source));
            st.unpause = st.paused && !again && st.before.is_some();
            st.paused &= again || st.unpause;
            // What a receiver that is away takes up again is no change, for which the dialog had to open anew.
            let returns = again && st.delivery.is_none();
            if returns {
                st.before = None;
            }
            let same = st.desired.is_same(&source) && source.portal() != Some(PortalSource::New);
            st.wish_shown = returns || st.wish_shown && same;
            // Of a file, that says nothing about a screen.
            st.only_sound &= asks(&st.desired);
            st.desired = source;
            st.resuming = returns;
            st.attempts = 0;
            // For a refusal it stays, but not the question about an earlier wish.
            if !st.paused || st.unpause && st.asked {
                st.drop_still();
            }
        }
        self.apply();
    }

    /// "Something new" was chosen once more for a picture that is there. The engine asks by itself, but until
    /// the answer it is a change like any other: a receiver that comes back must not get the old picture live.
    pub fn asks_anew(&self) {
        let mut state = self.st.borrow_mut();
        let st = &mut *state;
        let is_new = |s: Option<PortalSource>| s == Some(PortalSource::New);
        if st.closed || !st.wish_shown || !is_new(st.desired.portal()) {
            return;
        }
        let Some(d) = st.delivery.as_ref() else {
            return;
        };
        if !d.kind.plan().is_some_and(|plan| is_new(plan.portal())) {
            return;
        }
        if let Kind::Stream { lease, .. } = &d.kind {
            lease.asks_anew();
        }
        st.before = Some(st.desired.clone());
        (st.wish_shown, st.asked, st.unpause) = (false, true, st.paused);
    }

    /// Works towards the current wish again, after a change of settings or a lost connection.
    pub fn apply(&self) {
        let mut st = self.st.borrow_mut();
        if st.closed {
            return;
        }
        st.apply = true;
        st.working = true;
        st.timers.retry = None;
        st.timers.healthy = None;
        let connecting = st.conn.is_none();
        let ever_active = st.ever_active;
        drop(st);
        if connecting {
            let state = if ever_active {
                SessionState::Reconnecting
            } else {
                SessionState::Connecting
            };
            self.set(state, None);
        }
        self.wake();
    }

    /// Waits until the newest wish is done or failed for good, or with `at_prompt` until the user
    /// has to be asked for a secret.
    pub fn wait(&self, at_prompt: bool) -> Task<Waited> {
        let mut st = self.st.borrow_mut();
        if st.closed {
            return Box::pin(ready(Waited::Done(Err(cancelled()))));
        }
        if at_prompt && let Some(kind) = st.prompted {
            return Box::pin(ready(Waited::Prompted(kind)));
        }
        if !st.working {
            let last = st
                .last
                .clone()
                .map_or(Ok(()), |(code, text)| Err(failure(code, text)));
            return Box::pin(ready(Waited::Done(last)));
        }
        let (reply, answer) = oneshot::channel();
        st.waiters.push(Waiter { at_prompt, reply });
        Box::pin(async move {
            answer
                .await
                .unwrap_or_else(|_| Waited::Done(Err(cancelled())))
        })
    }

    /// The outcome of a wish is known.
    fn settle(&self, result: Result<()>) {
        let mut st = self.st.borrow_mut();
        st.working = false;
        st.last = result.as_ref().err().map(|e| (e.code, e.message.clone()));
        let unasked = st.state == SessionState::Error || result.is_ok() && st.only_sound;
        let waiters = std::mem::take(&mut st.waiters);
        drop(st);
        if unasked && let Some(host) = self.host() {
            host.asks_nothing();
        }
        for waiter in waiters {
            let copied = result.as_ref().map_err(copy).copied();
            let _ = waiter.reply.send(Waited::Done(copied));
        }
    }

    /// The user's answer to the prompt.
    pub fn answer(&self, secret: String) -> Result<()> {
        let mut st = self.st.borrow_mut();
        let Some(prompt) = st.prompt.take() else {
            let text = "This receiver is not waiting for a code.";
            return Err(failure(ErrorCode::Invalid, text));
        };
        st.prompted = None;
        drop(st);
        let _ = prompt.answer.send(secret);
        self.changed();
        Ok(())
    }

    /// The user declined: the session ends.
    pub fn cancel_auth(&self) -> Result<()> {
        let prompt = self.st.borrow_mut().prompt.take();
        let Some(prompt) = prompt else {
            let text = "This receiver is not waiting for a code.";
            return Err(failure(ErrorCode::Invalid, text));
        };
        drop(prompt);
        self.changed();
        Ok(())
    }

    /// The receiver is back on the network: do not wait for the rest of the pause.
    pub fn retry_now(self: &Rc<Self>) {
        let waiting = self.st.borrow().timers.retry.is_some();
        if waiting {
            self.try_again();
        }
    }

    /// Works towards the wish again after a failure.
    fn try_again(self: &Rc<Self>) {
        // Not at the failure itself: what showed the dialog until then may still be about to end, and
        // would open another one.
        if self.before().is_some()
            && !self.is_asked()
            && let Some(host) = self.host()
        {
            host.asks_again(self);
        }
        self.apply();
    }

    /// Settings changed: adapt a running live picture.
    pub fn refresh(&self) {
        let (key, media) = {
            let st = self.st.borrow();
            let Some(d) = &st.delivery else { return };
            let Some(plan) = d.kind.plan() else { return };
            // The dialog of the desktop would go away with what is delivered. After the answer there is
            // another look.
            if st.closed || st.asked || st.state == SessionState::Error {
                return;
            }
            let running = (st.media.as_ref()).is_none_or(|m| m.outcome == Outcome::Running);
            if d.media.is_some() && !running {
                return;
            }
            (plan.key.clone(), st.desired == SourceSpec::Media)
        };
        if media || self.wanted_key().as_deref() != Some(key.as_str()) {
            self.apply();
        }
    }

    /// The settings want something else of the live source than what is delivered.
    fn is_outdated(&self) -> bool {
        let key = {
            let st = self.st.borrow();
            let Some(d) = (st.delivery.as_ref()).filter(|d| d.media.is_none()) else {
                return false;
            };
            let Some(plan) = d.kind.plan().filter(|_| !st.asked) else {
                return false;
            };
            plan.key.clone()
        };
        self.wanted_key().is_some_and(|wanted| wanted != key)
    }

    /// The source turned out to be still there, a display changed its mode for example: capture
    /// it again.
    pub fn recapture(self: &Rc<Self>) {
        let (closed, ever_active, busy) = {
            let st = self.st.borrow();
            (st.closed, st.ever_active, st.busy)
        };
        if closed {
            return;
        }
        // Never shown yet, because it ended while starting: simply try again.
        if !ever_active && !busy {
            self.apply();
            return;
        }
        self.interrupt(failure(ErrorCode::Internal, "The capture was interrupted."));
    }

    // ---- the task -------------------------------------------------------------------------------

    async fn run(self: Rc<Self>, mut inbox: EventStream<Msg>) {
        let mut connect: Option<Task<Result<Opened<dyn ReceiverConnection, ConnectionEvent>>>> =
            None;
        let mut step: Option<Task<Result<()>>> = None;
        let mut control: Option<Task<()>> = None;
        let mut volume: Option<Task<()>> = None;
        loop {
            let (apply, interrupt, wire_lost, closed) = {
                let mut st = self.st.borrow_mut();
                let wire_lost = std::mem::take(&mut st.wire_lost);
                (
                    std::mem::take(&mut st.apply),
                    st.interrupt.take(),
                    wire_lost,
                    st.closed,
                )
            };
            if closed {
                break;
            }
            if wire_lost {
                control = None;
                volume = None;
                self.fail_lanes(&self.lost());
            }
            if let Some(cause) = interrupt {
                if step.take().is_some() {
                    self.step_failed(cause);
                } else {
                    self.handle_failure(&cause);
                }
                // That may have asked for more, or closed the session.
                continue;
            }
            if apply {
                step = None;
                if self.connected() {
                    step = Some(Box::pin(self.clone().work()));
                } else if connect.is_none() {
                    connect = Some(Box::pin(self.clone().open()));
                }
            }
            if control.is_none() {
                control = self.next_control();
            }
            if volume.is_none() {
                volume = self.volume_run();
            }
            let deadline = {
                let mut st = self.st.borrow_mut();
                st.busy = connect.is_some() || step.is_some();
                st.timers.next()
            };
            tokio::select! {
                biased;
                message = inbox.recv() => match message {
                    Some(message) => self.handle(message),
                    None => break,
                },
                opened = maybe(&mut connect) => {
                    connect = None;
                    match opened {
                        Ok(opened) => {
                            self.adopt(opened);
                            self.st.borrow_mut().apply = true;
                        }
                        Err(error) => self.step_failed(error),
                    }
                }
                done = maybe(&mut step) => {
                    step = None;
                    match done {
                        Ok(()) => self.settle(Ok(())),
                        Err(error) => self.step_failed(error),
                    }
                }
                () = maybe(&mut control) => control = None,
                () = maybe(&mut volume) => volume = None,
                () = sleep_until(deadline) => self.fire_timers(),
            }
        }
        drop((connect, step, control, volume));
        self.finish_close().await;
    }

    fn handle(self: &Rc<Self>, message: Msg) {
        if self.st.borrow().closed {
            return;
        }
        match message {
            Msg::Wake => {}
            Msg::Connection(number, event) => self.on_connection(number, event),
            Msg::Pipeline(id, event) => self.on_pipeline(id, event),
            Msg::Channel(id, event) => self.on_channel(id, event),
            Msg::Stream(id, event) => self.on_stream(id, event),
            Msg::KeyFrame(id) => {
                let pipeline = self.installed(id).and_then(|kind| kind.pipeline());
                if let Some(pipeline) = pipeline {
                    pipeline.request_key_frame();
                }
            }
        }
    }

    /// A clone of what the installed delivery `id` runs on, if it is installed.
    fn installed(&self, id: u64) -> Option<KindHandles> {
        let st = self.st.borrow();
        let d = st.delivery.as_ref().filter(|d| d.id == id)?;
        Some(KindHandles::of(&d.kind))
    }

    fn fire_timers(self: &Rc<Self>) {
        let now = Instant::now();
        let due = |at: Option<Instant>| at.is_some_and(|at| at <= now);
        let mut st = self.st.borrow_mut();
        let retry = due(st.timers.retry).then(|| st.timers.retry.take());
        if due(st.timers.healthy) {
            st.timers.healthy = None;
            st.attempts = 0;
        }
        let fetch = (st.timers.fetch)
            .filter(|t| t.0 <= now)
            .inspect(|_| st.timers.fetch = None);
        let rtc = (st.timers.rtc)
            .filter(|t| t.0 <= now)
            .inspect(|_| st.timers.rtc = None);
        let unfetched = fetch.is_some_and(|(_, id)| {
            st.delivery.as_ref().is_some_and(|d| {
                d.id == id && matches!(d.kind, Kind::Stream { fetched: false, .. })
            })
        });
        let rtc_lost = rtc.is_some_and(|(_, id)| st.delivery.as_ref().is_some_and(|d| d.id == id));
        drop(st);
        if retry.is_some() {
            self.try_again();
        }
        if unfetched {
            let text = format!(
                "{} has not started to fetch the stream. A firewall on this computer may be \
                 blocking Farscreen.",
                self.name()
            );
            self.notice(NoticeLevel::Warning, text);
        }
        if rtc_lost {
            self.interrupt(self.lost());
        }
    }

    // ---- connection -----------------------------------------------------------------------------

    fn adopt(&self, opened: Opened<dyn ReceiverConnection, ConnectionEvent>) {
        let number = self.svc.next_number();
        let events = (opened.events).forward(&self.mailbox, move |e| Msg::Connection(number, e));
        self.st.borrow_mut().conn = Some(Conn {
            handle: opened.handle,
            number,
            _events: events,
        });
    }

    fn conn(&self) -> Result<Rc<dyn ReceiverConnection>> {
        let conn = self.st.borrow().conn.as_ref().map(|c| c.handle.clone());
        conn.ok_or_else(|| self.lost())
    }

    fn drop_connection(&self, close: bool) {
        let conn = {
            let mut st = self.st.borrow_mut();
            st.wire_lost = true;
            st.conn.take()
        };
        self.keep_still();
        self.release_delivery();
        if let Some(conn) = conn
            && close
        {
            spawn_logged("closing a connection", async move {
                conn.handle.close().await;
                drop(conn);
                Ok(())
            });
        }
    }

    fn on_connection(self: &Rc<Self>, number: u64, event: Option<ConnectionEvent>) {
        let current = self.st.borrow().conn.as_ref().map(|c| c.number);
        if current != Some(number) {
            return;
        }
        match event {
            Some(ConnectionEvent::Playback(status)) => self.on_playback(status),
            Some(ConnectionEvent::Volume { level, muted }) => {
                {
                    let mut st = self.st.borrow_mut();
                    st.volume = level;
                    st.muted = muted;
                }
                self.changed();
            }
            Some(ConnectionEvent::Closed {
                by_receiver,
                reason,
            }) => self.on_closed(by_receiver, &reason),
            None => self.on_closed(false, "gone without a word"),
        }
    }

    fn on_closed(self: &Rc<Self>, by_receiver: bool, reason: &str) {
        let by = if by_receiver { " by the receiver" } else { "" };
        tracing::info!("{}: connection closed{by}: {reason}", self.receiver_id);
        self.drop_connection(false);
        let name = self.name();
        if by_receiver && self.st.borrow().ever_active {
            self.notice(NoticeLevel::Info, format!("{name} ended the session."));
            drop(self.close());
            return;
        }
        let cause = if by_receiver {
            failure(ErrorCode::Closed, format!("{name} closed the connection."))
        } else {
            self.lost()
        };
        self.interrupt(cause);
    }

    // ---- failures -------------------------------------------------------------------------------

    /// Something broke outside of a step, or under the feet of the one in progress.
    fn interrupt(self: &Rc<Self>, cause: FarscreenError) {
        let mut st = self.st.borrow_mut();
        if st.closed {
            return;
        }
        if st.busy {
            if st.interrupt.is_none() {
                st.interrupt = Some(cause);
            }
            drop(st);
            self.wake();
        } else {
            drop(st);
            self.handle_failure(&cause);
        }
    }

    /// The work for a wish failed.
    fn step_failed(self: &Rc<Self>, error: FarscreenError) {
        if self.is_closed() {
            return;
        }
        let desired = self.desired();
        let desktop = matches!(
            desired,
            SourceSpec::Display { .. } | SourceSpec::Window { .. }
        );
        if error.code == ErrorCode::SourceGone && self.go_back() {
            // Whoever waits for the wish hears when that is there again.
            return;
        }
        if error.code == ErrorCode::SourceGone && desktop {
            // The manager captures it again when it is still listed, or ends the sessions.
            tracing::info!(
                "{}: the source ended while starting: {error}",
                self.receiver_id
            );
            self.st.borrow_mut().asked = false;
            if let Some(host) = self.host() {
                host.source_ended(self, desired, &error.message, false);
            }
        } else {
            self.handle_failure(&error);
        }
        self.settle(Err(error));
    }

    /// The desktop shares nothing for the wish, but something was sent before it. Returns whether that goes
    /// on. A pipeline that shows something goes back by itself, but it may have gone with the connection, or
    /// was only for the sound. Sound needs nobody's answer. A picture is taken up as after any other failure:
    /// without a dialog, and not if the desktop has stopped it meanwhile.
    fn go_back(&self) -> bool {
        let (wish, lost) = {
            let mut st = self.st.borrow_mut();
            let Some(before) = st.before.take() else {
                return false;
            };
            let picture = before.portal().is_some();
            let now = match before.portal() {
                // What was new then is what was chosen last by now.
                Some(PortalSource::New) => portal(PortalSource::Chosen),
                _ => before,
            };
            st.unpause = false;
            (st.resuming, st.wish_shown) = (picture, picture);
            let wish = std::mem::replace(&mut st.desired, now);
            (wish, picture && st.delivery.is_none())
        };
        // Without a connection it goes on from there once there is one.
        if self.connected() {
            if lost {
                self.set(SessionState::Reconnecting, None);
            }
            self.apply();
        }
        if let Some(host) = self.host() {
            host.shows_instead(self, &wish, true);
        }
        true
    }

    /// Whether an answer about `wish` in the dialog of another receiver is one for this, which is away and
    /// hears of it no other way. It would open the dialog once more.
    fn waits_for(&self, wish: &SourceSpec) -> bool {
        let st = self.st.borrow();
        let hears = st.delivery.is_some() || st.asked;
        let over = st.closed || st.state == SessionState::Error;
        !hears && !over && st.desired.is_same(wish) && st.before.is_some()
    }

    pub fn declined(&self, wish: &SourceSpec) {
        if self.waits_for(wish) {
            self.go_back();
        }
    }

    pub fn agreed(&self, wish: &SourceSpec) {
        if self.connected() || !self.waits_for(wish) {
            return;
        }
        let mut st = self.st.borrow_mut();
        if !st.before.take().is_some_and(|s| is_again(&s, wish)) {
            // The picture of something else, which must not go on under the new name.
            st.drop_still();
        }
        (st.wish_shown, st.resuming) = (true, true);
        if std::mem::take(&mut st.unpause) {
            st.paused = false;
        }
    }

    fn handle_failure(self: &Rc<Self>, error: &FarscreenError) {
        if self.is_closed() {
            return;
        }
        let code = error.code;
        if code == ErrorCode::Cancelled {
            // The user declined the prompt.
            drop(self.close());
            return;
        }
        tracing::warn!("{}: failed ({code}): {error}", self.receiver_id);
        let backoff = &self.svc.timeouts.backoff;
        let (retry, media_only) = {
            let st = self.st.borrow();
            let running = (st.media.as_ref()).is_some_and(|m| m.outcome == Outcome::Running);
            use ErrorCode::*;
            let transient = match code {
                Unreachable | Closed | Busy => true,
                // With a file, other errors say something about the file.
                Internal | Rejected => !running,
                _ => false,
            };
            let retry = st.ever_active && transient && st.attempts < backoff.len();
            (retry, running && st.conn.is_some())
        };
        if retry {
            self.remember_position();
            self.keep_still();
            self.release_delivery();
            {
                let mut st = self.st.borrow_mut();
                st.timers.healthy = None;
                // A wish that never came true begins from the start. Taking it up as something that was
                // chosen would send what was chosen before it.
                st.resuming |= st.wish_shown && !st.working && st.last.is_none();
                st.timers.retry = Some(Instant::now() + backoff[st.attempts]);
                st.attempts += 1;
            }
            // The task sleeps until its earliest timer, which may have been set from outside.
            self.wake();
            self.set(SessionState::Reconnecting, Some(error));
            return;
        }
        if media_only {
            // Only this file is the problem; the receiver stays connected for the next one.
            self.fail_media(error.message.clone(), code);
            return;
        }
        self.release_delivery();
        // Keep a healthy connection when only the chosen source does not work.
        if code != ErrorCode::Unsupported && code != ErrorCode::Invalid {
            self.drop_connection(true);
        }
        let now = self.svc.now();
        let has_media = {
            let mut st = self.st.borrow_mut();
            st.transport = None;
            st.drop_still();
            if let Some(m) = st.media.as_mut().filter(|m| m.outcome == Outcome::Running) {
                // This receiver no longer plays the item: its last report must not speak for
                // the queue.
                m.outcome = Outcome::Failed;
                m.status.position_sec = current_position(&m.status, now);
                m.status.state = PlaybackState::Error;
                m.status.error = Some(error.message.clone());
                m.status.at = now;
            }
            st.media.is_some()
        };
        self.set(SessionState::Error, Some(error));
        self.notice(NoticeLevel::Error, format!("{}: {error}", self.name()));
        if has_media && let Some(host) = self.host() {
            host.media_progress();
        }
    }

    fn set(&self, state: SessionState, error: Option<&FarscreenError>) {
        {
            let mut st = self.st.borrow_mut();
            st.state = state;
            st.error = error.map(|e| e.message.clone());
            st.code = error.map(|e| e.code);
        }
        self.changed();
    }

    fn show_state(&self) {
        let paused = {
            let st = self.st.borrow();
            let failed = (st.media.as_ref()).is_some_and(|m| m.outcome == Outcome::Failed);
            if st.state == SessionState::Error && failed {
                return;
            }
            let media_paused = (st.delivery.as_ref()).is_some_and(|d| d.media.is_some())
                && (st.media.as_ref()).is_some_and(|m| m.status.state == PlaybackState::Paused);
            st.paused || media_paused
        };
        let state = if paused {
            SessionState::Paused
        } else {
            SessionState::Active
        };
        #[cfg(target_os = "linux")]
        self.forget_failure();
        self.set(state, None);
    }

    /// Errors stay until somebody closes them, also this one, which would say that a picture failed that
    /// is there now.
    #[cfg(target_os = "linux")]
    fn forget_failure(&self) {
        let st = self.st.borrow();
        let shown = matches!(st.state, SessionState::Active | SessionState::Paused);
        if shown || st.delivery.as_ref().is_none_or(|d| d.media.is_some()) {
            return;
        }
        drop(st);
        let notices = &self.svc.base.notices;
        for notice in notices.list() {
            if notice.level == NoticeLevel::Error
                && notice.receiver_id.as_deref() == Some(&*self.receiver_id)
            {
                notices.dismiss(&notice.id);
            }
        }
    }

    fn on_stats(&self, stats: SessionStats) {
        self.st.borrow_mut().stats = Some(stats);
        self.changed();
    }

    // ---- events of what is delivered ------------------------------------------------------------

    fn on_pipeline(self: &Rc<Self>, id: u64, event: Option<PipelineEvent>) {
        let Some(handles) = self.installed(id) else {
            return;
        };
        match event {
            Some(PipelineEvent::Running { sound, .. }) => {
                let mut st = self.st.borrow_mut();
                if let Some(Kind::Mirror { with_sound, .. }) =
                    st.delivery.as_mut().map(|d| &mut d.kind)
                {
                    *with_sound = sound;
                }
                drop(st);
                self.changed();
            }
            Some(PipelineEvent::Signal(signal)) => {
                if let Some(channel) = handles.channel {
                    channel.send(signal);
                }
            }
            Some(PipelineEvent::Link(link)) => self.on_rtc_state(id, link),
            Some(PipelineEvent::Stats(stats)) => self.on_stats(stats),
            Some(PipelineEvent::Player(status)) => self.on_player(id, status),
            Some(PipelineEvent::Shows(shown)) => self.on_shown(id, &shown),
            Some(PipelineEvent::Stopped(error)) => self.capture_ended(id, error.as_deref()),
            None => {
                let error = failure(ErrorCode::Internal, "The capture stopped unexpectedly.");
                self.capture_ended(id, Some(&error));
            }
        }
    }

    fn on_channel(self: &Rc<Self>, id: u64, event: Option<RtcChannelEvent>) {
        let Some(handles) = self.installed(id) else {
            return;
        };
        match event {
            Some(RtcChannelEvent::Signal(signal)) => {
                if let Some(pipeline) = handles.pipeline {
                    pipeline.signal(signal);
                }
            }
            Some(RtcChannelEvent::Link(link)) => self.on_rtc_state(id, link),
            None => self.on_rtc_state(id, RtcLink::Closed),
        }
    }

    fn on_stream(self: &Rc<Self>, id: u64, event: Option<LiveStreamEvent>) {
        let (known, still) = {
            let st = self.st.borrow();
            let is = |d: &Option<Delivery>| d.as_ref().is_some_and(|d| d.id == id);
            (is(&st.delivery) || is(&st.pending), is(&st.still))
        };
        if still {
            self.on_still(id, event);
            return;
        }
        if !known {
            return;
        }
        let host = self.receiver().and_then(|r| r.host.parse::<IpAddr>().ok());
        match event {
            Some(LiveStreamEvent::Clients(_)) => {}
            Some(LiveStreamEvent::Fetched(address)) => {
                // Only a request from this receiver proves that the firewall lets it in. Browser
                // pages have no known address: any request counts for them.
                if host.is_none_or(|host| same_address(host, address)) {
                    self.with_delivery(id, |d| {
                        if let Kind::Stream { fetched, .. } = &mut d.kind {
                            *fetched = true;
                        }
                    });
                }
            }
            Some(LiveStreamEvent::Reload(address)) => {
                let same = |address| host.is_some_and(|host| same_address(host, address));
                if address.is_some_and(|address| !same(address)) {
                    return;
                }
                let mut must_load = false;
                self.with_delivery(id, |d| {
                    if let Kind::Stream { cut_off, .. } = &mut d.kind {
                        *cut_off = true;
                    }
                    must_load = d.must_load();
                });
                match address {
                    _ if !must_load => {}
                    // The format changed under way: the receiver needs to open the stream again.
                    None => self.apply(),
                    Some(_) => {
                        let text = format!("{} could not keep up with the stream.", self.name());
                        self.interrupt(failure(ErrorCode::Closed, text));
                    }
                }
            }
            Some(LiveStreamEvent::Stats(stats)) => self.on_stats(stats),
            Some(LiveStreamEvent::Player(status)) => self.on_player(id, status),
            Some(LiveStreamEvent::Shows(shown)) => self.on_shown(id, &shown),
            Some(LiveStreamEvent::Ended(error)) => self.capture_ended(id, error.as_deref()),
            None => {
                let error = failure(ErrorCode::Internal, "The live stream stopped.");
                self.capture_ended(id, Some(&error));
            }
        }
    }

    /// Nobody fetches the stream `id` that is kept for a receiver. Only what the desktop says counts, and
    /// its end when the desktop was asked: that is no answer to wait for.
    fn on_still(self: &Rc<Self>, id: u64, event: Option<LiveStreamEvent>) {
        match event {
            Some(LiveStreamEvent::Shows(shown)) => self.on_shown(id, &shown),
            Some(LiveStreamEvent::Ended(Some(e)))
                if e.code == ErrorCode::SourceGone && self.is_asked() =>
            {
                self.capture_ended(id, Some(&e));
            }
            Some(LiveStreamEvent::Ended(_)) | None => self.st.borrow_mut().drop_still(),
            Some(_) => {}
        }
    }

    /// Runs `change` on the installed or pending delivery `id`.
    fn with_delivery(&self, id: u64, change: impl FnOnce(&mut Delivery)) {
        let mut st = self.st.borrow_mut();
        let st = &mut *st;
        let found = [st.delivery.as_mut(), st.pending.as_mut()]
            .into_iter()
            .flatten()
            .find(|d| d.id == id);
        if let Some(d) = found {
            change(d);
        }
    }

    fn delivery_media(&self, id: u64) -> Option<u64> {
        let st = self.st.borrow();
        [st.delivery.as_ref(), st.pending.as_ref()]
            .into_iter()
            .flatten()
            .find(|d| d.id == id)
            .and_then(|d| d.media)
    }

    /// A report of the engine's player.
    fn on_player(self: &Rc<Self>, id: u64, status: PlayerStatus) {
        let Some(media) = self.delivery_media(id) else {
            return;
        };
        let (loaded, offset) = {
            let st = self.st.borrow();
            match st.media.as_ref().filter(|m| m.id == media) {
                Some(m) => (m.loaded_at.is_some(), m.offset_sec),
                None => return,
            }
        };
        // The player is held until the receiver is there: until then it is loading.
        if !loaded && status.state != PlaybackState::Error {
            return;
        }
        let shifted = PlaybackStatus {
            state: status.state,
            position_sec: status.position_sec + offset,
            duration_sec: status
                .duration_sec
                .map(|d| if offset > 0.0 { d + offset } else { d }),
            at: self.svc.now(),
            error: status.error,
        };
        self.on_media_status(media, shifted);
    }

    /// The desktop has its answer, and this is what the delivery `id` shows from now on. Whatever is
    /// said about the session follows that, and not what was wished for.
    fn on_shown(self: &Rc<Self>, id: u64, shown: &Shown) {
        let now = SourceSpec::Display {
            source_id: shown.source_id.clone(),
            display_id: None,
        };
        let mut state = self.st.borrow_mut();
        let st = &mut *state;
        let wanted = match st.plan_source() {
            Some(PlanSource::Desktop { source_id }) => Some(source_id),
            _ => None,
        };
        let asked = st.asked;
        // Without a delivery, it was kept for a receiver that is away or just loads it again.
        let away = st.delivery.is_none();
        let kept = [st.pending.as_mut(), st.still.as_mut()];
        let kept = kept.into_iter().flatten().filter(|_| away);
        let Some(d) = (st.delivery.as_mut().into_iter())
            .chain(kept)
            .find(|d| d.id == id)
        else {
            return;
        };
        let Some(plan) = d.kind.plan_mut() else {
            return;
        };
        let planned = plan.source_id().map(str::to_owned);
        let followed = plan.follow(shown, asked);
        let mut instead = None;
        let mut agreed = None;
        if followed {
            st.asked = false;
        }
        let mut reload = false;
        if followed && wanted.as_ref() == Some(&shown.source_id) {
            let before = st.before.take();
            st.wish_shown = true;
            st.resuming |= away;
            agreed = before.is_some().then(|| st.desired.clone());
            if std::mem::take(&mut st.unpause) && shown.instead_of.is_none() {
                st.paused = false;
                let reply = None;
                let kind = ControlKind::Pause(false);
                st.controls.push_back(Control { kind, reply });
            }
            // The pictures change in the stream, but not on a receiver that stands still.
            if st.paused
                && before.is_some_and(|s| !is_again(&s, &st.desired))
                && let Kind::Stream {
                    paused_by_receiver: true,
                    old_picture,
                    ..
                } = &mut d.kind
            {
                *old_picture = true;
                reload = true;
            }
        } else if followed && wanted == planned {
            instead = Some(std::mem::replace(&mut st.desired, now));
            st.before = None;
            st.unpause = false;
            st.resuming = away;
            st.wish_shown = true;
        } else if st.desired.portal().is_some() {
            // Another change is under way already.
            st.before = Some(now);
        }
        drop(state);
        match (instead, self.host()) {
            (Some(wish), Some(host)) => {
                host.shows_instead(self, &wish, shown.instead_of.is_some());
            }
            (None, Some(host)) => {
                if let Some(wish) = agreed {
                    host.agreed(self, &wish);
                }
                self.changed();
            }
            _ => self.changed(),
        }
        if reload {
            self.apply();
        }
        self.refresh();
    }

    fn capture_ended(self: &Rc<Self>, id: u64, error: Option<&FarscreenError>) {
        if let Some(media) = self.delivery_media(id) {
            let text = error.map_or("The capture stopped.", |e| e.message.as_str());
            let status = {
                let st = self.st.borrow();
                let Some(m) = st.media.as_ref().filter(|m| m.id == media) else {
                    return;
                };
                PlaybackStatus {
                    state: PlaybackState::Error,
                    error: Some(text.to_owned()),
                    at: self.svc.now(),
                    ..m.status.clone()
                }
            };
            self.on_media_status(media, status);
            return;
        }
        self.st.borrow_mut().asked = false;
        let desired = self.desired();
        let desktop = matches!(
            desired,
            SourceSpec::Display { .. } | SourceSpec::Window { .. }
        );
        match error {
            Some(e) if e.code == ErrorCode::SourceGone && desktop => {
                if let Some(host) = self.host() {
                    host.source_ended(self, desired, &e.message, true);
                }
            }
            _ => {
                let text = error.map_or("The capture stopped.", |e| e.message.as_str());
                self.interrupt(failure(ErrorCode::Internal, text));
            }
        }
    }

    fn on_rtc_state(self: &Rc<Self>, id: u64, link: RtcLink) {
        if self.installed(id).is_none() {
            return;
        }
        let waiting = {
            let mut st = self.st.borrow_mut();
            let d = st.delivery.as_mut().filter(|d| d.id == id);
            match d {
                Some(d) if d.rtc_wait.is_some() => match link {
                    RtcLink::Connected | RtcLink::Failed => d.rtc_wait.take(),
                    // Still getting there, or not yet: the time limit decides.
                    _ => return,
                },
                _ => None,
            }
        };
        if let Some(told) = waiting {
            let result = if link == RtcLink::Connected {
                Ok(())
            } else {
                let text = format!(
                    "{} could not be reached for a direct connection.",
                    self.name()
                );
                Err(failure(ErrorCode::Unreachable, text))
            };
            let _ = told.send(result);
            return;
        }
        match link {
            RtcLink::Failed | RtcLink::Closed => self.interrupt(self.lost()),
            RtcLink::Disconnected => {
                let mut st = self.st.borrow_mut();
                if st.timers.rtc.is_some() {
                    return;
                }
                // Often heals by itself after a moment of bad Wi-Fi.
                st.timers.rtc = Some((Instant::now() + self.svc.timeouts.rtc_disconnected, id));
                drop(st);
                self.wake();
                let text = format!("The connection to {} is unstable.", self.name());
                let error = failure(ErrorCode::Closed, text);
                self.set(SessionState::Reconnecting, Some(&error));
            }
            RtcLink::Connected => {
                let (reconnecting, busy) = {
                    let mut st = self.st.borrow_mut();
                    st.timers.rtc = None;
                    (st.state == SessionState::Reconnecting, st.busy)
                };
                if reconnecting && !busy {
                    self.show_state();
                }
            }
            RtcLink::Connecting => {}
        }
    }

    /// A report of the receiver about what it plays.
    fn on_playback(self: &Rc<Self>, status: PlaybackStatus) {
        enum Seen {
            Url(u64, f64),
            Stream { played: bool, by_receiver: bool },
        }
        let (seen, busy) = {
            let st = self.st.borrow();
            let Some(d) = &st.delivery else { return };
            let seen = match &d.kind {
                Kind::Url { .. } => {
                    let offset = (st.media.as_ref())
                        .filter(|m| Some(m.id) == d.media)
                        .map_or(0.0, |m| m.offset_sec);
                    match d.media {
                        Some(media) => Seen::Url(media, offset),
                        None => return,
                    }
                }
                Kind::Stream {
                    played,
                    paused_by_receiver,
                    ..
                } => Seen::Stream {
                    played: *played,
                    by_receiver: *paused_by_receiver,
                },
                _ => return,
            };
            (seen, st.busy)
        };
        match seen {
            Seen::Url(media, offset) => {
                let duration =
                    (status.duration_sec).map(|d| if offset > 0.0 { d + offset } else { d });
                let shifted = PlaybackStatus {
                    position_sec: status.position_sec + offset,
                    duration_sec: duration,
                    ..status
                };
                self.on_media_status(media, shifted);
            }
            Seen::Stream {
                played,
                by_receiver,
            } => {
                use PlaybackState::*;
                let name = self.name();
                let set_played = |value: bool| {
                    let mut st = self.st.borrow_mut();
                    if let Some(Kind::Stream { played, .. }) =
                        st.delivery.as_mut().map(|d| &mut d.kind)
                    {
                        *played = value;
                    }
                };
                match status.state {
                    Playing | Buffering => set_played(true),
                    Ended | Error if played && !by_receiver => {
                        set_played(false);
                        let text = (status.error)
                            .unwrap_or_else(|| format!("{name} stopped playing the stream."));
                        self.interrupt(failure(ErrorCode::Closed, text));
                    }
                    Idle if played && !by_receiver && !busy => {
                        self.notice(NoticeLevel::Info, format!("{name} ended the session."));
                        drop(self.close());
                    }
                    Error if !played && !busy => {
                        let text = (status.error)
                            .unwrap_or_else(|| format!("{name} cannot play the live stream."));
                        self.interrupt(failure(ErrorCode::Rejected, text));
                    }
                    _ => {}
                }
            }
        }
    }

    fn on_media_status(self: &Rc<Self>, media: u64, status: PlaybackStatus) {
        let now = self.svc.now();
        let mut st = self.st.borrow_mut();
        let Some(m) = st.media.as_mut() else { return };
        if m.id != media || m.outcome != Outcome::Running {
            return;
        }
        let state = status.state;
        let ended = matches!(state, PlaybackState::Ended | PlaybackState::Idle);
        if !ended && state != PlaybackState::Error {
            m.armed = true;
        } else if !m.armed {
            let grace = if state == PlaybackState::Error {
                0
            } else {
                1500
            };
            if m.loaded_at.is_none_or(|at| now.saturating_sub(at) < grace) {
                return;
            }
        }
        if state == PlaybackState::Error {
            let title = m.item.title.clone();
            drop(st);
            let text = (status.error)
                .unwrap_or_else(|| format!("{} cannot play \"{title}\".", self.name()));
            self.fail_media(text, ErrorCode::Rejected);
            return;
        }
        let duration = m.item.duration_sec.or(status.duration_sec);
        m.status = PlaybackStatus {
            duration_sec: duration,
            position_sec: status.position_sec.max(0.0),
            ..status
        };
        if ended {
            m.outcome = if state == PlaybackState::Ended {
                Outcome::Finished
            } else {
                Outcome::Stopped
            };
            if state == PlaybackState::Ended
                && let Some(duration) = duration
            {
                m.status.position_sec = duration;
            }
            drop(st);
            self.changed();
            if let Some(host) = self.host() {
                host.media_progress();
            }
            return;
        }
        let show = !st.busy && matches!(st.state, SessionState::Active | SessionState::Paused);
        drop(st);
        if show {
            self.show_state();
        } else {
            self.changed();
        }
    }

    fn fail_media(self: &Rc<Self>, message: String, code: ErrorCode) {
        let now = self.svc.now();
        let stop_after = {
            let mut st = self.st.borrow_mut();
            let st = &mut *st;
            let Some(m) = st.media.as_mut() else { return };
            st.ever_active = true;
            st.wish_shown = true;
            m.outcome = Outcome::Failed;
            m.status.state = PlaybackState::Error;
            m.status.error = Some(message.clone());
            m.status.at = now;
            let id = m.id;
            let fetched =
                (st.delivery.as_ref()).is_some_and(|d| d.media != Some(id) && d.kind.is_fetched());
            (st.conn.as_ref()).filter(|_| fetched).map(|c| c.number)
        };
        if let Some(conn) = stop_after {
            // The receiver still plays the previous item, whose URLs are about to go away.
            self.queue(ControlKind::StopIfIdle { conn }, None);
        }
        self.release_delivery();
        self.st.borrow_mut().transport = None;
        let code = if code == ErrorCode::Unsupported {
            ErrorCode::Unsupported
        } else {
            ErrorCode::Rejected
        };
        self.set(SessionState::Error, Some(&failure(code, message.clone())));
        self.notice(NoticeLevel::Error, format!("{}: {message}", self.name()));
        if let Some(host) = self.host() {
            host.media_progress();
        }
    }

    fn remember_position(&self) {
        let now = self.svc.now();
        let mut st = self.st.borrow_mut();
        let Some(m) = st.media.as_ref().filter(|m| m.outcome == Outcome::Running) else {
            return;
        };
        st.resume_at = Some((m.serial, current_position(&m.status, now)));
    }

    // ---- deliveries -----------------------------------------------------------------------------

    fn install(&self, d: Delivery) {
        let agreed = {
            let mut st = self.st.borrow_mut();
            // It has started, so the desktop shares the source already.
            st.asked = false;
            let changed = st.before.take().is_some() && !st.apply;
            // Sound alone needs no answer, so it is none for others.
            let shares = d.kind.plan().is_some_and(|plan| plan.portal().is_some());
            (changed && shares).then(|| st.desired.clone())
        };
        self.replace(d);
        if let (Some(wish), Some(host)) = (agreed, self.host()) {
            host.agreed(self, &wish);
        }
    }

    fn replace(&self, d: Delivery) {
        let old = self.st.borrow_mut().delivery.replace(d);
        if let Some(old) = old {
            self.dispose(old);
        }
    }

    /// The receiver is lost, but may come back: a stream that is paused stays until then. While the desktop
    /// asks what it shall show next, only where the dialog is open for another receiver as well. Else it goes
    /// with the connection.
    fn keep_still(&self) {
        if self.is_asked() && !self.host().is_some_and(|h| h.asks_elsewhere(self)) {
            return;
        }
        let mut st = self.st.borrow_mut();
        if st.delivery.as_ref().is_some_and(|d| st.is_paused_at(d)) {
            st.still = st.delivery.take();
            st.stats = None;
        }
    }

    /// Ends what the receiver gets now. Returns whether the receiver fetched it.
    fn release_delivery(&self) -> bool {
        let old = {
            let mut st = self.st.borrow_mut();
            let old = st.delivery.take();
            // What is kept may still wait for the answer.
            st.asked &= old.is_none();
            old
        };
        let fetched = old.as_ref().is_some_and(|d| d.kind.is_fetched());
        if let Some(old) = old {
            self.dispose(old);
        }
        fetched
    }

    fn dispose(&self, d: Delivery) {
        {
            let mut st = self.st.borrow_mut();
            st.timers.rtc = None;
            st.stats = None;
        }
        // No more events first: the end of what is stopped here is no failure.
        drop(d.forward);
        match d.kind {
            Kind::Rtc { channel, .. } => channel.close(),
            Kind::Pcm { sink, .. } | Kind::Mirror { sink, .. } => {
                spawn_logged("closing a stream to a receiver", async move {
                    sink.close().await;
                    Ok(())
                });
            }
            Kind::Stream { .. } | Kind::Url { .. } => {}
        }
    }

    // ---- controls -------------------------------------------------------------------------------

    fn queue(&self, kind: ControlKind, reply: Option<Reply>) {
        self.st
            .borrow_mut()
            .controls
            .push_back(Control { kind, reply });
        self.wake();
    }

    /// Queues a control and waits for it.
    fn control(self: &Rc<Self>, kind: ControlKind) -> Task<Result<()>> {
        if self.is_closed() {
            return Box::pin(ready(Err(cancelled())));
        }
        let (reply, answer) = oneshot::channel();
        self.queue(kind, Some(reply));
        self.replied(answer)
    }

    fn replied(self: &Rc<Self>, answer: oneshot::Receiver<Result<()>>) -> Task<Result<()>> {
        let me = Rc::downgrade(self);
        Box::pin(async move {
            answer.await.unwrap_or_else(|_| match me.upgrade() {
                Some(me) if !me.is_closed() => Err(me.lost()),
                _ => Err(cancelled()),
            })
        })
    }

    fn next_control(self: &Rc<Self>) -> Option<Task<()>> {
        let control = self.st.borrow_mut().controls.pop_front()?;
        let me = self.clone();
        Some(Box::pin(async move {
            let result = me.run_control(control.kind).await;
            match control.reply {
                Some(reply) => {
                    let _ = reply.send(result);
                }
                None => {
                    if let Err(error) = result {
                        tracing::debug!("{}: a control failed: {error}", me.receiver_id);
                    }
                }
            }
        }))
    }

    async fn run_control(self: &Rc<Self>, kind: ControlKind) -> Result<()> {
        match kind {
            ControlKind::Pause(paused) => {
                if self.st.borrow().paused != paused {
                    return Ok(());
                }
                if !paused && self.is_outdated() {
                    // What the settings have changed since the pause. It starts unpaused.
                    self.apply();
                    return Ok(());
                }
                self.sync_pause(true).await?;
                self.show_if_running();
                Ok(())
            }
            ControlKind::SyncMediaPause => {
                self.sync_pause(true).await?;
                self.show_if_running();
                Ok(())
            }
            ControlKind::Seek { delivery, position } => {
                let Some(handles) = self.installed(delivery) else {
                    return Ok(());
                };
                if handles.url {
                    let conn = self.conn()?;
                    return self.request(conn.seek(position)).await;
                }
                handles.player(PlayerAction::Seek(position));
                // The player never plays by itself, not even after its end: a running queue goes on.
                if !self.media_paused() {
                    handles.player(PlayerAction::Play);
                }
                Ok(())
            }
            ControlKind::Subtitle(index) => {
                let conn = self.conn()?;
                match self.request(conn.set_subtitle(index)).await {
                    Err(error) if error.code == ErrorCode::Unsupported => {
                        // The receiver cannot switch: it gets the item again.
                        self.remember_position();
                        self.apply();
                        self.outcome().await
                    }
                    result => result,
                }
            }
            ControlKind::StopIfIdle { conn } => {
                let (same, idle) = {
                    let st = self.st.borrow();
                    let same = st.conn.as_ref().is_some_and(|c| c.number == conn);
                    (same, st.delivery.is_none())
                };
                // Not when something newer was loaded in the meantime.
                if same && idle {
                    let conn = self.conn()?;
                    self.request(conn.stop()).await?;
                }
                Ok(())
            }
        }
    }

    fn show_if_running(&self) {
        let state = self.st.borrow().state;
        if matches!(state, SessionState::Active | SessionState::Paused) {
            self.show_state();
        }
    }

    /// Fails what waits for the connection that was lost.
    fn fail_lanes(&self, error: &FarscreenError) {
        let (controls, volume) = {
            let mut st = self.st.borrow_mut();
            st.wanted_volume = None;
            st.wanted_muted = None;
            let controls = std::mem::take(&mut st.controls);
            (controls, std::mem::take(&mut st.volume_waiters))
        };
        let replies = (controls.into_iter().filter_map(|c| c.reply)).chain(volume);
        for reply in replies {
            let _ = reply.send(Err(copy(error)));
        }
    }

    /// Pause or resume what this receiver shows; the connection stays.
    pub fn set_paused(self: &Rc<Self>, paused: bool) -> Task<Result<()>> {
        {
            let mut st = self.st.borrow_mut();
            (st.paused, st.unpause) = (paused, false);
        }
        self.control(ControlKind::Pause(paused))
    }

    /// The queue's shared play or pause changed.
    pub fn sync_media_pause(self: &Rc<Self>) -> Task<Result<()>> {
        {
            let mut st = self.st.borrow_mut();
            (st.paused, st.unpause) = (false, false);
        }
        self.control(ControlKind::SyncMediaPause)
    }

    pub fn seek_media(self: &Rc<Self>, position: f64) -> Task<Result<()>> {
        let now = self.svc.now();
        let mut st = self.st.borrow_mut();
        let (Some(m), Some(d)) = (st.media.as_ref(), st.delivery.as_ref()) else {
            drop(st);
            return self.seek_by_reload(position);
        };
        let seekable = match &d.kind {
            Kind::Url { request, .. } => request.seekable,
            // The engine seeks in every file it plays.
            _ => true,
        };
        if d.media.is_none() || m.outcome != Outcome::Running || !seekable {
            drop(st);
            return self.seek_by_reload(position);
        }
        let delivery = d.id;
        if let Some(m) = st.media.as_mut() {
            m.status.position_sec = position;
            m.status.at = now;
        }
        drop(st);
        self.changed();
        self.control(ControlKind::Seek { delivery, position })
    }

    /// Finished or not seekable: delivers the item again from there.
    fn seek_by_reload(self: &Rc<Self>, position: f64) -> Task<Result<()>> {
        let image = (self.st.borrow().media.as_ref())
            .is_some_and(|m| m.item.kind == farscreen_model::MediaKind::Image);
        if image {
            return Box::pin(ready(Ok(())));
        }
        let serial = self
            .host()
            .and_then(|h| h.current_media())
            .map(|c| c.serial);
        if let Some(serial) = serial {
            self.st.borrow_mut().resume_at = Some((serial, position));
        }
        self.apply();
        self.outcome()
    }

    /// The outcome of the newest wish.
    fn outcome(&self) -> Task<Result<()>> {
        let waited = self.wait(false);
        Box::pin(async move {
            match waited.await {
                Waited::Done(result) => result,
                Waited::Prompted(_) => Ok(()),
            }
        })
    }

    /// The selected subtitle changed. Receivers that cannot switch get the item again.
    pub fn apply_subtitle(self: &Rc<Self>, subtitle_id: Option<&str>) -> Task<Result<()>> {
        let (index, track) = {
            let st = self.st.borrow();
            let (Some(d), Some(m)) = (&st.delivery, &st.media) else {
                return Box::pin(ready(Ok(())));
            };
            let Kind::Url { request, .. } = &d.kind else {
                return Box::pin(ready(Ok(())));
            };
            if m.outcome != Outcome::Running || request.subtitles.is_empty() {
                // Nothing to switch to: loading the item again would only interrupt it.
                return Box::pin(ready(Ok(())));
            }
            let track = (m.item.subtitles.iter()).find(|t| Some(t.id.as_str()) == subtitle_id);
            let index = track.and_then(|t| {
                (request.subtitles.iter())
                    .position(|s| s.label == t.label && s.language == t.language)
            });
            (index, track.is_some())
        };
        let can_switch = self.conn().is_ok_and(|c| c.features().subtitle);
        if !can_switch || (track && index.is_none()) {
            self.remember_position();
            self.apply();
            return self.outcome();
        }
        self.control(ControlKind::Subtitle(index))
    }

    // ---- volume ---------------------------------------------------------------------------------

    /// Slider movements arrive faster than receivers react: only the newest level is sent.
    pub fn set_volume(self: &Rc<Self>, level: f64) -> Task<Result<()>> {
        let level = level.clamp(0.0, 1.0);
        self.volume_change(move |st| {
            st.wanted_volume = Some(level);
            st.volume = Some(level);
        })
    }

    pub fn set_muted(self: &Rc<Self>, muted: bool) -> Task<Result<()>> {
        self.volume_change(move |st| st.wanted_muted = Some(muted))
    }

    fn volume_change(self: &Rc<Self>, change: impl FnOnce(&mut State)) -> Task<Result<()>> {
        if !self.connected() {
            let text = format!("{} is not connected.", self.name());
            return Box::pin(ready(Err(failure(ErrorCode::Invalid, text))));
        }
        let (reply, answer) = oneshot::channel();
        {
            let mut st = self.st.borrow_mut();
            change(&mut st);
            st.volume_waiters.push(reply);
        }
        self.changed();
        self.wake();
        self.replied(answer)
    }

    fn volume_run(self: &Rc<Self>) -> Option<Task<()>> {
        {
            let st = self.st.borrow();
            if st.wanted_volume.is_none() && st.wanted_muted.is_none() {
                return None;
            }
        }
        let me = self.clone();
        Some(Box::pin(async move {
            let result = loop {
                let (level, muted) = {
                    let mut st = me.st.borrow_mut();
                    let level = st.wanted_volume.take();
                    let muted = if level.is_none() {
                        st.wanted_muted.take()
                    } else {
                        None
                    };
                    (level, muted)
                };
                let conn = match me.conn() {
                    Ok(conn) => conn,
                    Err(error) => break Err(error),
                };
                let sent = match (level, muted) {
                    (Some(level), _) => me.request(conn.set_volume(level)).await,
                    (None, Some(muted)) => {
                        let sent = me.request(conn.set_muted(muted)).await;
                        if sent.is_ok() {
                            me.st.borrow_mut().muted = muted;
                            me.changed();
                        }
                        sent
                    }
                    (None, None) => break Ok(()),
                };
                if let Err(error) = sent {
                    break Err(error);
                }
            };
            let waiters = std::mem::take(&mut me.st.borrow_mut().volume_waiters);
            for waiter in waiters {
                let _ = waiter.send(result.as_ref().map_err(copy).copied());
            }
        }))
    }

    // ---- the end --------------------------------------------------------------------------------

    /// Ends the session. The task waits until the receiver was told, or did not react in time.
    pub fn close(self: &Rc<Self>) -> Task<()> {
        let first = {
            let mut st = self.st.borrow_mut();
            !std::mem::replace(&mut st.closed, true)
        };
        if first {
            let (waiters, prompt, controls, volume) = {
                let mut st = self.st.borrow_mut();
                st.timers = Timers::default();
                (
                    std::mem::take(&mut st.waiters),
                    st.prompt.take(),
                    std::mem::take(&mut st.controls),
                    std::mem::take(&mut st.volume_waiters),
                )
            };
            drop(prompt);
            for waiter in waiters {
                let _ = waiter.reply.send(Waited::Done(Err(cancelled())));
            }
            let replies = (controls.into_iter().filter_map(|c| c.reply)).chain(volume);
            for reply in replies {
                let _ = reply.send(Err(cancelled()));
            }
            self.wake();
            if let Some(host) = self.host() {
                host.removed(self);
            }
        }
        let mut ended = self.ended.subscribe();
        Box::pin(async move {
            let _ = ended.wait_for(|ended| *ended).await;
        })
    }

    async fn finish_close(&self) {
        let (conn, delivery, pending) = {
            let mut st = self.st.borrow_mut();
            st.timers = Timers::default();
            st.still = None;
            (st.conn.take(), st.delivery.take(), st.pending.take())
        };
        let mut closing = conn.as_ref().map(|c| c.handle.close());
        // Say goodbye before the streams go, so that receivers do not report errors.
        if let Some(task) = closing.as_mut()
            && futures_util::poll!(task).is_ready()
        {
            closing = None;
        }
        for d in [delivery, pending].into_iter().flatten() {
            self.dispose(d);
        }
        if let Some(task) = closing {
            let _ = tokio::time::timeout(self.svc.timeouts.close, task).await;
        }
        drop(conn);
    }

    /// A panic ended the task: the session ends with an error and nothing else.
    fn broke(self: &Rc<Self>, panic: &(dyn Any + Send)) {
        let text = (panic.downcast_ref::<&str>().copied())
            .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
            .unwrap_or("no message");
        tracing::error!("the session with {} broke: {text}", self.receiver_id);
        let taken = {
            let mut st = self.st.borrow_mut();
            st.still = None;
            (st.conn.take(), st.delivery.take(), st.pending.take())
        };
        drop(taken);
        let closed = self.is_closed();
        if !closed {
            let broken = "Something went wrong inside Farscreen.";
            self.notice(NoticeLevel::Error, format!("{}: {broken}", self.name()));
            drop(self.close());
        }
    }
}

/// Whether `next` is only another choice of what `now` says that is sent, about which the desktop has nothing
/// to ask. What was new then is what was chosen last by now.
fn is_again(now: &SourceSpec, next: &SourceSpec) -> bool {
    use PortalSource::{Chosen, New, Virtual};
    match next.portal() {
        Some(New) => false,
        Some(Chosen) => matches!(now.portal(), Some(New | Chosen)),
        Some(Virtual) => now.portal() == Some(Virtual),
        None => (now, next) == (&SourceSpec::Audio, &SourceSpec::Audio),
    }
}

/// Clones of the handles of a delivery, to call without a borrow.
struct KindHandles {
    pipeline: Option<Rc<dyn Pipeline>>,
    channel: Option<Rc<dyn RtcChannel>>,
    stream: Option<Rc<dyn farscreen_core::LiveStream>>,
    url: bool,
}

impl KindHandles {
    fn of(kind: &Kind) -> Self {
        Self {
            pipeline: kind.pipeline(),
            channel: match kind {
                Kind::Rtc { channel, .. } => Some(channel.clone()),
                _ => None,
            },
            stream: match kind {
                Kind::Stream { lease, .. } => lease.stream(),
                _ => None,
            },
            url: matches!(kind, Kind::Url { .. }),
        }
    }

    fn pipeline(&self) -> Option<Rc<dyn Pipeline>> {
        self.pipeline.clone()
    }

    /// Sends to the file player of the pipeline or of the stream.
    fn player(&self, action: PlayerAction) {
        if let Some(stream) = &self.stream {
            stream.player(action);
        } else if let Some(pipeline) = &self.pipeline {
            pipeline.player(action);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_end_of_a_pipeline_does_not_end_the_mailbox() {
        let stopped = Msg::Pipeline(1, Some(PipelineEvent::Stopped(None)));
        assert!(!stopped.is_last());
        let stats = |n| Msg::Pipeline(n, Some(PipelineEvent::Stats(SessionStats::default())));
        assert!(stats(1).replaces(&stats(1)));
        assert!(!stats(2).replaces(&stats(1)));
        assert!(Msg::Wake.replaces(&Msg::Wake));
    }
}
