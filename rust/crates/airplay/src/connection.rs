//! An open AirPlay receiver: URL playback (the HTTP flow of AirPlay 1, or an AirPlay 2 session
//! with `/play` or play-queue commands), photos, screen mirroring (through [`crate::mirroring`]),
//! and live sound through the RAOP client.
//!
//! `connect` opens and authenticates the control connection, so that a missing or wrong password
//! or PIN shows there. AirPlay 2 media sessions are built per `load` and torn down by `stop`; the
//! next `load` opens a fresh, verified control connection.
//!
//! State lives in one `RefCell` that is never borrowed across an `.await`. Every load gets a
//! generation; work of an older one notices and stops. Timers and watchers hold a `Weak`, so the
//! connection ends when its owner drops it.

use crate::ap2::{AP2_UA, Ap2Options, Ap2Session, SenderInfo};
use crate::mirroring::{self, MirrorError, MirrorStart};
use crate::pairing::{
    Pairing, encrypt_control, hap_pair_verify, hap_setup_finish, hap_setup_start,
    legacy_pair_verify, transient_pair,
};
use crate::plist::{self, Dict, Value};
use crate::profile::{AuthMode, Profile, can_mirror, device_id_text, source_version_of};
use crate::util::{error, uuid};
use crate::wire::{RequestOptions, Wire, WireReply, WireResponse};
use farscreen_core::{
    ConnectionEvent, ConnectionFeatures, EventSender, Lease, LoadRequest, MediaSink, MirrorFormat,
    MirrorLink, PcmLink, RaopClient, RaopNeeds, RaopSession, RaopTarget, ReceiverConnection,
    Result, StoredCredential, Task, WallClock, spawn_logged, spawn_scoped,
};
use farscreen_crypto::Random;
use farscreen_model::{
    ErrorCode, FarscreenError, MediaKind, PlaybackState, PlaybackStatus, Receiver,
};
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::time::Duration;
use tokio::time::Instant;

const LEGACY_UA: &str = "MediaControl/1.0";
const BPLIST: &str = "application/x-apple-binary-plist";
const MAX_IMAGE_BYTES: u64 = 25 * 1024 * 1024;
/// The limit the TypeScript version kept for encrypted channels.
const MAX_ENCRYPTED_IMAGE_BYTES: u64 = 4 * 1024 * 1024;
/// Pairings of "code every time" receivers are accepted this long after the code was entered.
const FRESH_PAIRING_MS: u64 = 2 * 60_000;
/// A mirroring session that ends this soon after starting counts as a failed attempt.
const MIRROR_EARLY_LOSS: Duration = Duration::from_secs(10);

/// How long things may take, and how often the receiver is asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timings {
    pub poll: Duration,
    /// Polls without any sign of playback before a load is given up.
    pub start_polls: u32,
    pub connect: Duration,
    pub request: Duration,
    pub retry: Duration,
    /// The whole `load`: connecting, setting up the session, the play request.
    pub load: Duration,
}

impl Default for Timings {
    fn default() -> Self {
        Self {
            poll: Duration::from_millis(1000),
            start_polls: 20,
            connect: Duration::from_millis(5000),
            request: Duration::from_millis(8000),
            retry: Duration::from_millis(1000),
            load: Duration::from_millis(12_000),
        }
    }
}

/// What a connection is made with.
pub struct ConnContext {
    pub receiver: Receiver,
    pub profile: Profile,
    pub credential: Option<StoredCredential>,
    pub sender: SenderInfo,
    pub raop: Rc<dyn RaopClient>,
    pub clock: Rc<dyn WallClock>,
    pub timings: Timings,
    pub random: Random,
    /// Mirroring could not be set up, or died at once: the driver offers HLS for a while.
    pub on_mirror_failed: Rc<dyn Fn()>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Legacy,
    Ap2Play,
    Ap2Queue,
}

struct Playback {
    generation: u64,
    request: LoadRequest,
    mode: Mode,
    has_played: bool,
    start_polls: u32,
    empty_polls: u32,
    failures: u32,
    pending_seek: f64,
    position: f64,
    duration: Option<f64>,
    state: PlaybackState,
    at: Instant,
}

struct PcmState {
    id: u64,
    session: Rc<dyn RaopSession>,
    _watch: Lease,
}

#[derive(Default)]
struct State {
    wire: Option<Rc<Wire>>,
    wire_watch: Option<Lease>,
    secret: Option<Vec<u8>>,
    /// The control connection served a media session: AirPlay 2 needs a fresh one next time.
    wire_used: bool,
    reverse: Option<Rc<Wire>>,
    ap2: Option<Rc<Ap2Session>>,
    playback: Option<Playback>,
    timer: Option<Lease>,
    generation: u64,
    /// Generation of the newest `load` (stop and the load deadline move `generation` past it).
    last_load: u64,
    session_id: String,
    pcm: Option<PcmState>,
    mirror: Option<(u64, Rc<dyn MediaSink>)>,
    volume: Option<f64>,
    closed: bool,
    counter: u64,
}

/// The connection behind [`AirplayConnection`].
pub struct Conn {
    me: Weak<Conn>,
    ctx: ConnContext,
    name: String,
    events: EventSender<ConnectionEvent>,
    s: RefCell<State>,
    /// Set while `close` runs, so a second call returns at once.
    closing: Cell<bool>,
}

fn rejected(text: String) -> FarscreenError {
    error(ErrorCode::Rejected, text)
}

fn is_hls(r: &LoadRequest) -> bool {
    if r.mime.to_ascii_lowercase().contains("mpegurl") {
        return true;
    }
    url::Url::parse(&r.url).is_ok_and(|u| {
        let path = u.path().to_ascii_lowercase();
        path.ends_with(".m3u8") || path.ends_with(".m3u")
    })
}

fn fixed6(v: f64) -> String {
    format!("{v:.6}")
}

impl Conn {
    /// Makes the connection; `open` authenticates it.
    pub fn new(ctx: ConnContext, events: EventSender<ConnectionEvent>) -> Rc<Self> {
        let name = ctx.receiver.name.clone();
        let session_id = uuid(ctx.random);
        Rc::new_cyclic(|me| Self {
            me: me.clone(),
            ctx,
            name,
            events,
            s: RefCell::new(State {
                session_id,
                ..State::default()
            }),
            closing: Cell::new(false),
        })
    }

    fn profile(&self) -> &Profile {
        &self.ctx.profile
    }

    fn t(&self) -> &Timings {
        &self.ctx.timings
    }

    fn closed_error() -> FarscreenError {
        error(ErrorCode::Closed, "The connection is closed.")
    }

    fn is_closed(&self) -> bool {
        self.s.borrow().closed
    }

    fn next_id(&self) -> u64 {
        let mut s = self.s.borrow_mut();
        s.counter += 1;
        s.counter
    }

    // ---- connecting and authentication ----------------------------------------------------------

    /// Opens and authenticates the control connection; for speakers only checks the RAOP side.
    pub async fn open(self: &Rc<Self>) -> Result<()> {
        if !self.profile().has_airplay {
            let name = &self.name;
            let Some(raop) = &self.profile().raop else {
                let text = format!("{name} offers nothing Farscreen can send.");
                return Err(error(ErrorCode::Unsupported, text));
            };
            if let Err((needs, reason)) = self.ctx.raop.can_stream(&raop.txt) {
                let password = self
                    .ctx
                    .credential
                    .as_ref()
                    .and_then(|c| c.password.as_ref());
                if needs == RaopNeeds::Password && password.is_none() {
                    let text = format!("{name} asks for a password.");
                    return Err(error(ErrorCode::AuthRequired, text));
                }
                if needs != RaopNeeds::Password {
                    return Err(error(ErrorCode::Unsupported, reason));
                }
            }
            return Ok(());
        }
        self.ensure_wire(true).await.map(drop)
    }

    /// The authenticated control connection, opened again when needed. Outside of `connect`, a
    /// refused authentication ends the whole connection, so that the session connects again and
    /// can ask the user.
    async fn ensure_wire(self: &Rc<Self>, from_connect: bool) -> Result<Rc<Wire>> {
        {
            let s = self.s.borrow();
            if let Some(wire) = &s.wire
                && !wire.is_closed()
                && !s.wire_used
            {
                return Ok(wire.clone());
            }
        }
        self.drop_wire();
        let (wire, secret) = match self.authenticate().await {
            Ok(opened) => opened,
            Err(e) => {
                let auth = matches!(e.code, ErrorCode::AuthRequired | ErrorCode::AuthFailed);
                if from_connect || !auth {
                    return Err(e);
                }
                self.lose(false, e.message.clone());
                let text = format!("{} asks to be paired again.", self.name);
                return Err(error(ErrorCode::Closed, text).with_source(e));
            }
        };
        if self.is_closed() {
            wire.close("closed");
            return Err(Self::closed_error());
        }
        let me = self.me.clone();
        let closed = wire.closed();
        let watched = Rc::downgrade(&wire);
        let watch = spawn_scoped("airplay control watch", async move {
            let reason = closed.await;
            let Some(conn) = me.upgrade() else {
                return Ok(());
            };
            let loaded = {
                let mut s = conn.s.borrow_mut();
                let same = s
                    .wire
                    .as_ref()
                    .is_some_and(|w| Weak::ptr_eq(&Rc::downgrade(w), &watched));
                if !same {
                    return Ok(());
                }
                s.wire = None;
                s.secret = None;
                s.playback.is_some() || s.mirror.is_some()
            };
            tracing::debug!("control connection closed: {reason}");
            // Receivers may drop idle connections; only something loaded makes this a loss.
            if loaded {
                let text = format!("The connection to {} was lost.", conn.name);
                conn.lose(false, text);
            }
            Ok(())
        });
        let mut s = self.s.borrow_mut();
        s.wire = Some(wire.clone());
        s.secret = secret;
        s.wire_used = false;
        s.wire_watch = Some(watch);
        Ok(wire)
    }

    fn drop_wire(&self) {
        let (wire, watch) = {
            let mut s = self.s.borrow_mut();
            s.secret = None;
            (s.wire.take(), s.wire_watch.take())
        };
        drop(watch);
        if let Some(wire) = wire {
            wire.close("closed");
        }
    }

    async fn connect_wire(&self) -> Result<Rc<Wire>> {
        let receiver = &self.ctx.receiver;
        Wire::connect(&receiver.host, receiver.port, &self.name, self.t().connect).await
    }

    async fn authenticate(&self) -> Result<(Rc<Wire>, Option<Vec<u8>>)> {
        let wire = self.connect_wire().await?;
        match self.authenticate_on(&wire).await {
            Ok((Some(other), secret)) => Ok((other, secret)),
            Ok((None, secret)) => Ok((wire, secret)),
            Err(e) => {
                wire.close("authentication failed");
                Err(e)
            }
        }
    }

    /// Returns another connection when the procedure needed a second one.
    async fn authenticate_on(
        &self,
        wire: &Rc<Wire>,
    ) -> Result<(Option<Rc<Wire>>, Option<Vec<u8>>)> {
        let p = self.profile();
        let name = &self.name;
        let credential = self.ctx.credential.as_ref();
        let password = credential.and_then(|c| c.password.clone());
        let pairing = Pairing::of(credential);
        let random = self.ctx.random;
        wire.set_password(password.clone());
        let asks_password = || {
            error(
                ErrorCode::AuthRequired,
                format!("{name} asks for a password."),
            )
        };
        let asks_code = || {
            let text = format!("{name} asks for the code shown on its screen.");
            error(ErrorCode::AuthRequired, text)
        };
        match p.auth {
            AuthMode::Unsupported => {
                let text = p.excluded.clone();
                let text = text.unwrap_or_else(|| format!("{name} cannot be used by Farscreen."));
                Err(error(ErrorCode::Unsupported, text))
            }
            AuthMode::None | AuthMode::Digest | AuthMode::LegacyPin => {
                if p.auth == AuthMode::Digest && password.is_none() {
                    return Err(asks_password());
                }
                if p.auth == AuthMode::LegacyPin {
                    let Some(Pairing::Legacy { credential, .. }) = &pairing else {
                        return Err(asks_code());
                    };
                    legacy_pair_verify(wire, credential).await?;
                }
                self.probe_legacy(wire).await?;
                Ok((None, None))
            }
            AuthMode::HapPassword => {
                let Some(password) = password else {
                    return Err(asks_password());
                };
                // The password stands in for an on-screen code; the pairing is made for every session.
                let start = hap_setup_start(wire, false).await?;
                let hap = hap_setup_finish(wire, &start, &password, &self.ctx.sender.name, random)
                    .await?;
                wire.close("paired");
                let verified = self.connect_wire().await?;
                let secret = match hap_pair_verify(&verified, &hap, random).await {
                    Ok(secret) => secret,
                    Err(e) => {
                        verified.close("authentication failed");
                        return Err(e);
                    }
                };
                encrypt_control(&verified, &secret)?;
                Ok((Some(verified), Some(secret)))
            }
            AuthMode::HapPin => {
                if let Some(Pairing::Hap { issued, credential }) = &pairing {
                    let fresh = self.ctx.clock.now_ms().saturating_sub(*issued) < FRESH_PAIRING_MS;
                    if !p.pin_every_time || fresh {
                        let secret = hap_pair_verify(wire, credential, random).await?;
                        encrypt_control(wire, &secret)?;
                        return Ok((None, Some(secret)));
                    }
                }
                if p.transient_first {
                    match transient_pair(wire, random).await {
                        Ok(secret) => {
                            encrypt_control(wire, &secret)?;
                            return Ok((None, Some(secret)));
                        }
                        Err(e) if e.code == ErrorCode::AuthRequired => {
                            tracing::info!("{name} refused transient pairing");
                        }
                        Err(e) => return Err(e),
                    }
                }
                Err(asks_code())
            }
        }
    }

    /// A cheap request that makes password-protected receivers ask for Digest.
    async fn probe_legacy(&self, wire: &Wire) -> Result<()> {
        let options = self.legacy_headers(&[]).timeout(self.t().request);
        let res = wire.request("GET", "/server-info", options).await?;
        if res.status == 403 {
            let name = &self.name;
            return Err(if self.profile().auth == AuthMode::LegacyPin {
                let text = format!("{name} no longer accepts this computer. Pair again.");
                error(ErrorCode::AuthFailed, text)
            } else {
                let text = format!(
                    "{name} asks for device verification that it did not announce. Turn off \"Require device verification\" on it."
                );
                error(ErrorCode::Unsupported, text)
            });
        }
        Ok(())
    }

    fn legacy_headers(&self, extra: &[(&str, &str)]) -> RequestOptions {
        let session = self.s.borrow().session_id.clone();
        let device = format!(
            "0x{}",
            self.ctx.sender.device_id.replace(':', "").to_lowercase()
        );
        let mut options = RequestOptions::http(&[
            ("User-Agent", LEGACY_UA),
            ("X-Apple-Session-ID", &session),
            ("X-Apple-Device-ID", &device),
        ]);
        for (k, v) in extra {
            options.headers.push(((*k).to_owned(), (*v).to_owned()));
        }
        options
    }

    // ---- loading ----------------------------------------------------------------------------------

    /// Returns when the receiver accepted the request. The work goes on in a task of its own when
    /// the caller gives up or the deadline passes, so that a late answer is still dealt with.
    pub async fn load(self: &Rc<Self>, request: LoadRequest) -> Result<()> {
        if self.is_closed() {
            return Err(Self::closed_error());
        }
        if !self.profile().has_airplay {
            let text = format!(
                "{} plays sound sent live from this computer, not files.",
                self.name
            );
            return Err(error(ErrorCode::Unsupported, text));
        }
        let generation = self.begin_load();
        self.s.borrow_mut().last_load = generation;
        if request.kind != MediaKind::Image {
            let start = request.start_sec.unwrap_or(0.0);
            self.status(PlaybackState::Loading, start, request.duration_sec, None);
        }
        let conn = self.clone();
        let (done, outcome) = tokio::sync::oneshot::channel();
        spawn_logged("airplay load", async move {
            let result = if request.kind == MediaKind::Image {
                conn.show_photo(request, generation).await
            } else if conn.profile().is_airplay2 {
                conn.load_ap2(request, generation).await
            } else {
                conn.load_legacy(request, generation).await
            };
            let _ = done.send(result);
            Ok(())
        });
        match tokio::time::timeout(self.t().load, outcome).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(error(ErrorCode::Internal, "Loading broke off.")),
            Err(_) => {
                // Abandon the attempt for good: nothing of it may start playing later.
                if self.s.borrow().generation == generation && !self.is_closed() {
                    self.begin_load();
                }
                let text = format!("{} did not start playing in time.", self.name);
                Err(error(ErrorCode::Unreachable, text))
            }
        }
    }

    /// Cancels whatever was loaded before (an item or mirroring). Returns the new generation.
    fn begin_load(&self) -> u64 {
        let (timer, reverse, ap2, mirror, generation) = {
            let mut s = self.s.borrow_mut();
            s.playback = None;
            s.generation += 1;
            let mirror = s.mirror.take().map(|(_, sink)| {
                // Nothing else may use the control connection; it is closed after the TEARDOWN.
                let wire = s.wire.take();
                s.secret = None;
                (sink, wire, s.wire_watch.take())
            });
            (
                s.timer.take(),
                s.reverse.take(),
                s.ap2.take(),
                mirror,
                s.generation,
            )
        };
        drop(timer);
        if let Some(reverse) = reverse {
            reverse.close("closed");
        }
        if let Some(ap2) = ap2 {
            ap2.close();
            // Closing the control connection is what makes AirPlay 2 receivers stop.
            self.drop_wire();
        }
        if let Some((sink, wire, watch)) = mirror {
            drop(watch);
            spawn_logged("airplay mirror teardown", async move {
                sink.close().await;
                if let Some(wire) = wire {
                    wire.close("closed");
                }
                Ok(())
            });
        }
        generation
    }

    fn current(&self, generation: u64) -> Result<()> {
        let s = self.s.borrow();
        if s.generation != generation || s.closed {
            return Err(error(ErrorCode::Cancelled, "Replaced by a newer request."));
        }
        Ok(())
    }

    fn start_playback(&self, generation: u64, request: LoadRequest, mode: Mode) {
        let start = if request.seekable {
            request.start_sec.unwrap_or(0.0).max(0.0)
        } else {
            0.0
        };
        let pb = Playback {
            generation,
            duration: request.duration_sec,
            request,
            mode,
            has_played: false,
            start_polls: 0,
            empty_polls: 0,
            failures: 0,
            // AirPlay 2 places the start itself.
            pending_seek: if start > 0.5 && mode == Mode::Legacy {
                start
            } else {
                0.0
            },
            position: start,
            state: PlaybackState::Loading,
            at: Instant::now(),
        };
        self.s.borrow_mut().playback = Some(pb);
    }

    async fn load_legacy(self: &Rc<Self>, request: LoadRequest, generation: u64) -> Result<()> {
        let wire = self.ensure_wire(false).await?;
        self.current(generation)?;
        self.s.borrow_mut().session_id = uuid(self.ctx.random);
        self.open_reverse(generation).await;
        self.current(generation)?;
        let session = self.s.borrow().session_id.clone();
        let body = Dict::new()
            .with("Content-Location", request.url.as_str())
            .with("Start-Position", Value::Real(0.0))
            .with("X-Apple-Session-ID", session);
        let body = plist::encode(&Value::Dict(body));
        let mut res = self
            .retry500(generation, || {
                let options = self
                    .legacy_headers(&[("Content-Type", BPLIST)])
                    .body(body.clone())
                    .timeout(self.t().request);
                wire.request("POST", "/play", options)
            })
            .await?;
        if (400..500).contains(&res.status) && ![401, 403, 404].contains(&res.status) {
            // Some receivers only understand the text form.
            let text = format!(
                "Content-Location: {}\nStart-Position: 0.000000\n",
                request.url
            );
            let options = self
                .legacy_headers(&[("Content-Type", "text/parameters")])
                .body(text.into_bytes())
                .timeout(self.t().request);
            res = wire.request("POST", "/play", options).await?;
        }
        let orphaned = {
            let s = self.s.borrow();
            res.status == 200
                && s.generation != generation
                && s.last_load == generation
                && !s.closed
        };
        if orphaned && !wire.is_closed() {
            // Stopped, or timed out, while /play was in flight, and nothing newer was sent: the
            // receiver accepted it anyway and would play on with nobody watching.
            let options = self.legacy_headers(&[]).timeout(self.t().request);
            spawn_logged("airplay late stop", async move {
                let _ = wire.request("POST", "/stop", options).await;
                Ok(())
            });
        }
        self.current(generation)?;
        self.check_play(&res)?;
        self.start_playback(generation, request, Mode::Legacy);
        self.schedule_poll(generation);
        Ok(())
    }

    async fn retry500<F, Fut>(&self, generation: u64, send: F) -> Result<WireResponse>
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = Result<WireResponse>>,
    {
        let mut attempt = 1;
        loop {
            let res = send().await?;
            if res.status != 500 || attempt >= 3 {
                return Ok(res);
            }
            attempt += 1;
            tokio::time::sleep(self.t().retry).await;
            self.current(generation)?;
        }
    }

    fn check_play(&self, res: &WireResponse) -> Result<()> {
        let name = &self.name;
        match res.status {
            200 => Ok(()),
            403 | 470 => Err(error(
                ErrorCode::AuthFailed,
                format!("{name} no longer accepts this computer. Pair again."),
            )),
            453 => Err(error(
                ErrorCode::Busy,
                format!("{name} is in use by another device."),
            )),
            status => Err(rejected(format!(
                "{name} refused to play this (status {status})."
            ))),
        }
    }

    async fn open_reverse(self: &Rc<Self>, generation: u64) {
        if let Some(old) = self.s.borrow_mut().reverse.take() {
            old.close("closed");
        }
        if let Err(e) = self.try_open_reverse(generation).await {
            // Events are a convenience; polling is what counts.
            tracing::debug!("no event channel: {}", e.message);
        }
    }

    async fn try_open_reverse(self: &Rc<Self>, generation: u64) -> Result<()> {
        let wire = self.connect_wire().await?;
        if self.current(generation).is_err() {
            wire.close("cancelled");
            return Ok(());
        }
        let credential = self.ctx.credential.as_ref();
        wire.set_password(credential.and_then(|c| c.password.clone()));
        if let Some(Pairing::Legacy { credential, .. }) = Pairing::of(credential) {
            legacy_pair_verify(&wire, &credential).await?;
        }
        let options = self
            .legacy_headers(&[
                ("Upgrade", "PTTH/1.0"),
                ("Connection", "Upgrade"),
                ("X-Apple-Purpose", "event"),
            ])
            .timeout(self.t().request);
        let res = wire.request("POST", "/reverse", options).await?;
        if res.status != 101 || self.current(generation).is_err() {
            wire.close("closed");
            return Ok(());
        }
        let me = self.me.clone();
        wire.set_on_request(Rc::new(move |request| {
            if request.method == "POST"
                && request.uri.starts_with("/event")
                && let Some(conn) = me.upgrade()
            {
                conn.on_legacy_event(&request.body, generation);
            }
            WireReply::default()
        }));
        self.s.borrow_mut().reverse = Some(wire);
        Ok(())
    }

    fn on_legacy_event(&self, body: &[u8], generation: u64) {
        let Some(event) = plist::parse_dict(body) else {
            return;
        };
        let has_played = {
            let s = self.s.borrow();
            match &s.playback {
                Some(pb) if pb.generation == generation => pb.has_played,
                _ => return,
            }
        };
        if event.str("category") == Some("video")
            && event.str("state") == Some("stopped")
            && has_played
        {
            self.finish(generation, false);
        }
    }

    async fn load_ap2(self: &Rc<Self>, request: LoadRequest, generation: u64) -> Result<()> {
        let wire = self.ensure_wire(false).await?;
        let secret = self.s.borrow().secret.clone();
        self.current(generation)?;
        let Some(secret) = secret else {
            return Err(error(
                ErrorCode::Internal,
                "The connection is not encrypted.",
            ));
        };
        self.s.borrow_mut().wire_used = true;
        let (on_command, on_lost) = (self.me.clone(), self.me.clone());
        let session = Ap2Session::new(Ap2Options {
            control: wire.clone(),
            secret,
            host: self.ctx.receiver.host.clone(),
            receiver_device_id: device_id_text(&self.ctx.receiver.meta),
            sender: self.ctx.sender.clone(),
            on_command: Rc::new(move |command| {
                if let Some(conn) = on_command.upgrade() {
                    conn.on_ap2_command(&command, generation);
                }
            }),
            on_lost: Rc::new(move |reason| {
                if let Some(conn) = on_lost.upgrade() {
                    conn.on_ap2_lost(&reason, generation);
                }
            }),
            request_timeout: self.t().request,
            random: self.ctx.random,
        });
        self.s.borrow_mut().ap2 = Some(session.clone());
        let result = self.run_ap2(&wire, &session, request, generation).await;
        if result.is_err() && self.s.borrow().generation == generation {
            self.begin_load();
        }
        result
    }

    fn on_ap2_lost(&self, reason: &str, generation: u64) {
        let (playing, session) = {
            let s = self.s.borrow();
            if s.generation != generation || s.closed {
                return;
            }
            (s.playback.is_some(), s.ap2.clone())
        };
        tracing::info!("AirPlay session lost: {reason}");
        if playing {
            let text = format!("The connection to {} was lost.", self.name);
            self.lose(false, text);
            return;
        }
        // Still loading: requests in flight fail once the connection is gone.
        self.s.borrow_mut().ap2 = None;
        if let Some(session) = session {
            session.close();
        }
        self.drop_wire();
    }

    async fn run_ap2(
        self: &Rc<Self>,
        wire: &Rc<Wire>,
        session: &Rc<Ap2Session>,
        request: LoadRequest,
        generation: u64,
    ) -> Result<()> {
        session.start().await?;
        self.current(generation)?;
        let mut use_queue = !self.profile().video_v1;
        if !use_queue {
            let res = self
                .retry500(generation, || self.post_play(wire, &request))
                .await?;
            self.current(generation)?;
            if res.status == 404 && self.profile().video_v2 {
                use_queue = true;
            } else {
                self.check_play(&res)?;
            }
        }
        if use_queue {
            // Before the commands: the receiver reports on the event channel at once.
            self.start_playback(generation, request.clone(), Mode::Ap2Queue);
            self.queue_item(session, &request).await?;
            self.current(generation)?;
            self.schedule_queue_tick(generation);
            return Ok(());
        }
        let property = |name: &str, value: Value| {
            let session = session.clone();
            let uri = format!("/setProperty?{name}");
            async move {
                let body = Dict::new().with("value", value);
                let _ = session.rtsp("PUT", &uri, Some(Value::Dict(body))).await;
            }
        };
        property("isInterestedInDateRange", Value::Bool(true)).await;
        property("actionAtItemEnd", Value::Integer(0)).await;
        let rate = session.rtsp("POST", "/rate?value=1.000000", None).await?;
        if rate.status >= 400 {
            tracing::debug!("rate answered {}", rate.status);
        }
        let end_time = || {
            Value::Dict(
                Dict::new()
                    .with("flags", 0)
                    .with("value", 0)
                    .with("epoch", 0)
                    .with("timescale", 0),
            )
        };
        property("forwardEndTime", end_time()).await;
        property("reverseEndTime", end_time()).await;
        self.current(generation)?;
        // Start-Position-Seconds already placed it.
        self.start_playback(generation, request, Mode::Ap2Play);
        self.schedule_poll(generation);
        Ok(())
    }

    async fn post_play(&self, wire: &Wire, request: &LoadRequest) -> Result<WireResponse> {
        let start = if request.seekable {
            request.start_sec.unwrap_or(0.0).max(0.0)
        } else {
            0.0
        };
        let random = self.ctx.random;
        let body = Dict::new()
            .with("Content-Location", request.url.as_str())
            .with("Start-Position-Seconds", Value::Real(start))
            .with("uuid", uuid(random))
            .with("streamType", 1)
            .with("mediaType", "file")
            .with("rate", Value::Real(1.0))
            .with("volume", Value::Real(1.0))
            .with("mightSupportStorePastisKeyRequests", true)
            .with("playbackRestrictions", 0)
            .with("referenceRestrictions", 3)
            .with("secureConnectionMs", 22)
            .with("infoMs", 122)
            .with("connectMs", 18)
            .with("authMs", 0)
            .with("bonjourMs", 0)
            .with("postAuthMs", 0)
            .with("SenderMACAddress", self.ctx.sender.device_id.as_str())
            .with("model", "iPhone14,3")
            .with("osBuildVersion", "20G1116")
            .with("clientBundleID", "app.farscreen.player")
            .with("clientProcName", "Farscreen");
        let session = uuid(random);
        let options = RequestOptions::http(&[
            ("User-Agent", AP2_UA),
            ("Content-Type", BPLIST),
            ("X-Apple-ProtocolVersion", "1"),
            ("X-Apple-Session-ID", &session),
            ("X-Apple-Stream-ID", "1"),
        ])
        .body(plist::encode(&Value::Dict(body)))
        .timeout(self.t().request);
        wire.request("POST", "/play", options).await
    }

    async fn queue_item(&self, session: &Ap2Session, request: &LoadRequest) -> Result<()> {
        session.open_remote_control().await?;
        let start = if request.seekable {
            request.start_sec.unwrap_or(0.0).max(0.0)
        } else {
            0.0
        };
        let hls = is_hls(request);
        let mut item = Dict::new()
            .with("uuid", uuid(self.ctx.random).to_uppercase())
            .with("Content-Location", request.url.as_str())
            .with("mediaType", if hls { "streaming" } else { "file" })
            .with("playbackRestrictions", 0)
            .with("referenceRestrictions", 3)
            .with("supportsIntegratedTimeline", false)
            .with("allowedCommonMediaClientDataKeys", 0)
            .with("snapTimeToPausePlayback", false)
            .with("clientBundleID", "app.farscreen.player");
        let time = |flags: i64, value: i64, timescale: i64| {
            Dict::new()
                .with("flags", flags)
                .with("value", value)
                .with("epoch", 0)
                .with("timescale", timescale)
        };
        if !hls || start > 0.0 {
            let nanos = (start * 1e9).round() as i64;
            item.insert("Start-Position", time(1, nanos, 1_000_000_000));
        }
        if hls {
            item.insert("timeToPausePlayback", time(0, 0, 0));
            item.insert("timeToPauseBuffering", time(0, 0, 0));
        }
        let insert = Dict::new()
            .with("type", "insertPlayQueueItem")
            .with("item", item);
        session.command(insert).await?;
        let property = Dict::new()
            .with("type", "setProperty")
            .with("property", "actionAtItemEnd")
            .with("value", 1);
        session.command(property).await?;
        let rate = Dict::new()
            .with("type", "setRate")
            .with("rate", Value::Real(1.0));
        session.command(rate).await
    }

    // ---- photos -----------------------------------------------------------------------------------

    async fn show_photo(self: &Rc<Self>, request: LoadRequest, generation: u64) -> Result<()> {
        let name = &self.name;
        if !self.profile().photo {
            let text = format!("{name} cannot show pictures.");
            return Err(error(ErrorCode::Unsupported, text));
        }
        let limit = if self.profile().is_airplay2 {
            MAX_ENCRYPTED_IMAGE_BYTES
        } else {
            MAX_IMAGE_BYTES
        };
        let image = fetch_bytes(&request.url, limit, self.t().request).await?;
        self.current(generation)?;
        let wire = self.ensure_wire(false).await?;
        self.current(generation)?;
        let key = uuid(self.ctx.random).to_uppercase();
        let mut options = if self.profile().is_airplay2 {
            RequestOptions::http(&[("User-Agent", AP2_UA)])
        } else {
            self.legacy_headers(&[])
        };
        for (k, v) in [
            ("Content-Type", "image/jpeg"),
            ("X-Apple-AssetKey", key.as_str()),
            ("X-Apple-Transition", "Dissolve"),
        ] {
            options.headers.push((k.into(), v.into()));
        }
        let res = wire
            .request(
                "PUT",
                "/photo",
                options.body(image).timeout(self.t().request),
            )
            .await?;
        if res.status != 200 {
            self.check_play(&res)?;
        }
        self.status(PlaybackState::Playing, 0.0, None, None);
        Ok(())
    }

    // ---- progress ---------------------------------------------------------------------------------

    fn schedule_poll(&self, generation: u64) {
        let me = self.me.clone();
        let every = self.t().poll;
        let timer = spawn_scoped("airplay poll", async move {
            loop {
                tokio::time::sleep(every).await;
                let Some(conn) = me.upgrade() else { break };
                conn.poll(generation).await;
                let s = conn.s.borrow();
                if s.generation != generation || s.playback.is_none() || s.closed {
                    break;
                }
            }
            Ok(())
        });
        self.s.borrow_mut().timer = Some(timer);
    }

    /// Runs `change` on the playback of `generation`, if it is still the current one.
    fn with_playback<T>(
        &self,
        generation: u64,
        change: impl FnOnce(&mut Playback) -> T,
    ) -> Option<T> {
        let mut s = self.s.borrow_mut();
        match s.playback.as_mut() {
            Some(pb) if pb.generation == generation => Some(change(pb)),
            _ => None,
        }
    }

    async fn poll(self: &Rc<Self>, generation: u64) {
        let (mode, wire) = {
            let s = self.s.borrow();
            match (&s.playback, &s.wire) {
                (Some(pb), Some(wire)) if pb.generation == generation => (pb.mode, wire.clone()),
                _ => return,
            }
        };
        let options = if mode == Mode::Legacy {
            self.legacy_headers(&[])
        } else {
            RequestOptions::http(&[("User-Agent", AP2_UA)])
        };
        let answer = wire
            .request("GET", "/playback-info", options.timeout(self.t().request))
            .await;
        let info = match answer {
            Ok(res) if res.status == 200 => Ok(plist::parse_dict(&res.body).unwrap_or_default()),
            Ok(res) => Err(format!("status {}", res.status)),
            Err(e) => Err(e.message),
        };
        let info = match info {
            Ok(info) => info,
            Err(why) => {
                let Some(lost) = self.with_playback(generation, |pb| {
                    pb.failures += 1;
                    pb.failures >= 3
                }) else {
                    return;
                };
                tracing::debug!("playback-info failed: {why}");
                if lost {
                    self.lose(false, why);
                }
                return;
            }
        };
        if self
            .with_playback(generation, |pb| pb.failures = 0)
            .is_none()
        {
            return;
        }
        if info.dict("error").is_some() {
            let pb = self.s.borrow_mut().playback.take();
            if let Some(pb) = pb {
                let text = format!("{} could not play this.", self.name);
                self.status(PlaybackState::Error, pb.position, pb.duration, Some(text));
            }
            return;
        }
        let duration = info.num("duration");
        let position = info.num("position");
        let rate = info.num("rate").unwrap_or(0.0);
        let ready = info.bool("readyToPlay");
        enum Next {
            Seek(f64),
            Report(PlaybackState, f64, Option<f64>),
            Finish,
            Fail(Option<f64>),
            Nothing,
        }
        let start_polls = self.t().start_polls;
        let next = self.with_playback(generation, |pb| {
            let r = &pb.request;
            let live = r.live;
            let loose = live || !r.seekable || pb.duration.is_none();
            let started =
                duration.is_some_and(|d| d > 0.0) || (loose && (ready == Some(true) || rate > 0.0));
            if started {
                pb.has_played = true;
                pb.empty_polls = 0;
                if let Some(position) = position {
                    pb.position = position;
                }
                if let Some(d) = duration.filter(|d| *d > 0.0)
                    && !live
                {
                    pb.duration = Some(d);
                }
                if pb.pending_seek > 0.0 && ready != Some(false) {
                    let target = pb.pending_seek;
                    pb.pending_seek = 0.0;
                    return Next::Seek(target);
                }
                let buffering = info.bool("playbackBufferEmpty") == Some(true)
                    && info.bool("playbackLikelyToKeepUp") != Some(true);
                let state = if rate == 0.0 {
                    PlaybackState::Paused
                } else if buffering {
                    PlaybackState::Buffering
                } else {
                    PlaybackState::Playing
                };
                return Next::Report(state, pb.position, if live { None } else { pb.duration });
            }
            if pb.has_played {
                pb.empty_polls += 1;
                return if pb.empty_polls >= 2 {
                    Next::Finish
                } else {
                    Next::Nothing
                };
            }
            pb.start_polls += 1;
            if pb.start_polls >= start_polls {
                return Next::Fail(pb.duration);
            }
            Next::Report(PlaybackState::Loading, pb.position, pb.duration)
        });
        match next {
            Some(Next::Seek(target)) => {
                if let Err(e) = self.seek_now(target).await {
                    tracing::info!("could not start at {target}s: {}", e.message);
                }
            }
            Some(Next::Report(state, position, duration)) => {
                self.status(state, position, duration, None)
            }
            Some(Next::Finish) => self.finish(generation, false),
            Some(Next::Fail(duration)) => {
                self.s.borrow_mut().playback = None;
                let text = format!("{} could not play this.", self.name);
                self.status(PlaybackState::Error, 0.0, duration, Some(text));
            }
            Some(Next::Nothing) | None => {}
        }
    }

    /// Playback ended at the receiver: at its end (`at_end`: the receiver said so), or stopped there.
    fn finish(&self, generation: u64, at_end: bool) {
        let (pb, timer) = {
            let mut s = self.s.borrow_mut();
            if !s
                .playback
                .as_ref()
                .is_some_and(|pb| pb.generation == generation)
            {
                return;
            }
            (s.playback.take(), s.timer.take())
        };
        let Some(pb) = pb else { return };
        let d = pb.duration;
        let near_end =
            d.is_some_and(|d| !pb.request.live && pb.position >= d - (d * 0.03).max(5.0));
        if at_end || near_end {
            self.status(PlaybackState::Ended, d.unwrap_or(pb.position), d, None);
        } else {
            self.status(PlaybackState::Idle, pb.position, d, None);
        }
        // Last: this may be the timer that is running now.
        drop(timer);
    }

    /// Play-queue mode: the receiver reports on the event channel; positions are extrapolated in
    /// between.
    fn schedule_queue_tick(&self, generation: u64) {
        let me = self.me.clone();
        let every = self.t().poll;
        let timer = spawn_scoped("airplay queue tick", async move {
            loop {
                tokio::time::sleep(every).await;
                let Some(conn) = me.upgrade() else { break };
                if !conn.queue_tick(generation) {
                    break;
                }
            }
            Ok(())
        });
        self.s.borrow_mut().timer = Some(timer);
    }

    /// One tick; false when the timer should stop.
    fn queue_tick(&self, generation: u64) -> bool {
        if self.is_closed() {
            return false;
        }
        let start_polls = self.t().start_polls;
        let report = self.with_playback(generation, |pb| {
            if !pb.has_played {
                pb.start_polls += 1;
                if pb.start_polls >= start_polls {
                    return None;
                }
            }
            if pb.state == PlaybackState::Playing {
                let now = Instant::now();
                pb.position += now.duration_since(pb.at).as_secs_f64();
                if let Some(d) = pb.duration {
                    pb.position = pb.position.min(d);
                }
                pb.at = now;
            }
            let state = if pb.has_played {
                pb.state
            } else {
                PlaybackState::Loading
            };
            Some((
                state,
                pb.position,
                if pb.request.live { None } else { pb.duration },
            ))
        });
        match report {
            None => false,
            Some(None) => {
                let pb = self.s.borrow_mut().playback.take();
                let text = format!("{} could not play this.", self.name);
                self.status(
                    PlaybackState::Error,
                    0.0,
                    pb.and_then(|pb| pb.duration),
                    Some(text),
                );
                false
            }
            Some(Some((state, position, duration))) => {
                self.status(state, position, duration, None);
                let ap2 = self.s.borrow().ap2.clone();
                if let Some(ap2) = ap2 {
                    let ask = Dict::new()
                        .with("type", "playbackInfo")
                        .with("kind", "request")
                        .with("messageID", i64::from(ap2.next_message_id()));
                    spawn_logged("airplay playback info", async move {
                        let _ = ap2.command(ask).await;
                        Ok(())
                    });
                }
                true
            }
        }
    }

    fn on_ap2_command(&self, command: &Dict, generation: u64) {
        let empty = Dict::new();
        let params = command.dict("params").unwrap_or(&empty);
        let pick = |keys: &[&str]| {
            keys.iter()
                .find_map(|k| params.num(k).or_else(|| command.num(k)))
        };
        let position = pick(&["position", "elapsedTime", "currentTime"]);
        let duration = pick(&["duration"]);
        let kind = command.str("type").unwrap_or("");
        let name = command
            .str("name")
            .or_else(|| params.str("playbackState"))
            .unwrap_or("");
        let response = command.str("kind") == Some("response");
        let ended_reason = params.str("reason") == Some("ended");
        enum Next {
            Finish(bool),
            Fail,
            Report(PlaybackState, f64, Option<f64>),
            Nothing,
        }
        let next = {
            let mut s = self.s.borrow_mut();
            let Some(pb) = s
                .playback
                .as_mut()
                .filter(|pb| pb.generation == generation && pb.mode == Mode::Ap2Queue)
            else {
                return;
            };
            if let Some(p) = position.filter(|p| *p >= 0.0) {
                pb.position = p;
                pb.at = Instant::now();
            }
            if let Some(d) = duration.filter(|d| *d > 0.0) {
                pb.duration = Some(d);
            }
            if kind == "notification" && name == "itemPlayedToEnd" {
                if let Some(d) = pb.duration {
                    pb.position = d;
                }
                Next::Finish(true)
            } else if kind == "notification" && name == "itemFailedToPlayToEnd" {
                Next::Fail
            } else if kind == "playbackState" || (response && !name.is_empty()) {
                match name {
                    "playing" | "paused" => {
                        let state = if name == "playing" {
                            PlaybackState::Playing
                        } else {
                            PlaybackState::Paused
                        };
                        pb.has_played = true;
                        pb.state = state;
                        pb.at = Instant::now();
                        Next::Report(
                            state,
                            pb.position,
                            if pb.request.live { None } else { pb.duration },
                        )
                    }
                    "loading" | "buffering" => {
                        pb.state = if pb.has_played {
                            PlaybackState::Buffering
                        } else {
                            PlaybackState::Loading
                        };
                        Next::Nothing
                    }
                    "stopped" if pb.has_played => {
                        if ended_reason && let Some(d) = pb.duration {
                            pb.position = d;
                        }
                        Next::Finish(ended_reason)
                    }
                    _ => Next::Nothing,
                }
            } else {
                Next::Nothing
            }
        };
        match next {
            Next::Finish(at_end) => self.finish(generation, at_end),
            Next::Fail => {
                let pb = self.s.borrow_mut().playback.take();
                if let Some(pb) = pb {
                    let text = format!("{} could not play this.", self.name);
                    self.status(PlaybackState::Error, pb.position, pb.duration, Some(text));
                }
            }
            Next::Report(state, position, duration) => self.status(state, position, duration, None),
            Next::Nothing => {}
        }
    }

    fn status(
        &self,
        state: PlaybackState,
        position: f64,
        duration: Option<f64>,
        error: Option<String>,
    ) {
        if !matches!(
            state,
            PlaybackState::Error | PlaybackState::Ended | PlaybackState::Idle
        ) && let Some(pb) = self.s.borrow_mut().playback.as_mut()
        {
            pb.state = state;
        }
        let finite = |v: f64| if v.is_finite() { v } else { 0.0 };
        self.events.send(ConnectionEvent::Playback(PlaybackStatus {
            state,
            position_sec: finite(position),
            duration_sec: duration.filter(|d| d.is_finite()),
            at: self.ctx.clock.now_ms(),
            error,
        }));
    }

    // ---- controls ---------------------------------------------------------------------------------

    async fn rate(self: &Rc<Self>, value: f64) -> Result<()> {
        let (mode, ap2) = {
            let s = self.s.borrow();
            match &s.playback {
                Some(pb) => (pb.mode, s.ap2.clone()),
                None => return Ok(()),
            }
        };
        if mode == Mode::Ap2Queue {
            if let Some(ap2) = ap2 {
                let command = Dict::new()
                    .with("type", "setRate")
                    .with("rate", Value::Real(value));
                ap2.command(command).await?;
            }
            if let Some(pb) = self.s.borrow_mut().playback.as_mut() {
                pb.state = if value == 0.0 {
                    PlaybackState::Paused
                } else {
                    PlaybackState::Playing
                };
                pb.at = Instant::now();
            }
            return Ok(());
        }
        self.control("POST", &format!("/rate?value={}", fixed6(value)))
            .await
    }

    async fn control(&self, method: &str, path: &str) -> Result<()> {
        let (mode, wire, ap2) = {
            let s = self.s.borrow();
            match (&s.playback, &s.wire) {
                (Some(pb), Some(wire)) => (pb.mode, wire.clone(), s.ap2.clone()),
                _ => return Err(error(ErrorCode::Invalid, "Nothing is playing.")),
            }
        };
        let res = match (mode, ap2) {
            (Mode::Legacy, _) => {
                let options = self.legacy_headers(&[]).timeout(self.t().request);
                wire.request(method, path, options).await?
            }
            (_, Some(ap2)) => ap2.rtsp(method, path, None).await?,
            (_, None) => return Err(error(ErrorCode::Invalid, "Nothing is playing.")),
        };
        if res.status >= 400 {
            let text = format!("{} refused the request (status {}).", self.name, res.status);
            return Err(rejected(text));
        }
        Ok(())
    }

    async fn seek_now(self: &Rc<Self>, position: f64) -> Result<()> {
        let (mode, request) = {
            let s = self.s.borrow();
            let Some(pb) = &s.playback else {
                return Err(error(ErrorCode::Invalid, "Nothing is playing."));
            };
            (pb.mode, pb.request.clone())
        };
        if !request.seekable {
            let text = "This stream cannot be rewound or skipped.";
            return Err(error(ErrorCode::Unsupported, text));
        }
        let target = position.max(0.0);
        if mode == Mode::Ap2Queue {
            // No verified seek command exists for the play queue: queue the item again from there.
            return Box::pin(self.load(LoadRequest {
                start_sec: Some(target),
                ..request
            }))
            .await;
        }
        self.control("POST", &format!("/scrub?position={}", fixed6(target)))
            .await?;
        if let Some(pb) = self.s.borrow_mut().playback.as_mut() {
            pb.position = target;
        }
        Ok(())
    }

    async fn stop_now(self: &Rc<Self>) -> Result<()> {
        let (playing, wire) = {
            let s = self.s.borrow();
            (s.playback.is_some(), s.wire.clone())
        };
        let legacy = !self.profile().is_airplay2;
        self.begin_load();
        if let Some(wire) = wire.filter(|w| legacy && playing && !w.is_closed()) {
            let options = self.legacy_headers(&[]).timeout(self.t().request);
            let _ = wire.request("POST", "/stop", options).await;
        }
        self.status(PlaybackState::Idle, 0.0, None, None);
        Ok(())
    }

    async fn set_volume_now(&self, level: f64) -> Result<()> {
        let v = if level.is_finite() {
            level.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let (pcm, wire) = {
            let s = self.s.borrow();
            (s.pcm.as_ref().map(|p| p.session.clone()), s.wire.clone())
        };
        if let Some(pcm) = pcm {
            pcm.set_volume(v).await?;
            self.s.borrow_mut().volume = Some(v);
            return Ok(());
        }
        let xbmc = self
            .profile()
            .model
            .to_ascii_lowercase()
            .starts_with("xbmc");
        if let Some(wire) = wire.filter(|_| xbmc && !self.profile().is_airplay2) {
            let options = self.legacy_headers(&[]).timeout(self.t().request);
            let res = wire
                .request("POST", &format!("/volume?volume={}", fixed6(v)), options)
                .await?;
            if res.status >= 400 {
                let text = format!("{} refused the volume change.", self.name);
                return Err(rejected(text));
            }
            self.s.borrow_mut().volume = Some(v);
            return Ok(());
        }
        let text = format!("{} has no remote volume.", self.name);
        Err(error(ErrorCode::Unsupported, text))
    }

    async fn set_muted_now(&self, muted: bool) -> Result<()> {
        let (pcm, volume) = {
            let s = self.s.borrow();
            (s.pcm.as_ref().map(|p| p.session.clone()), s.volume)
        };
        let Some(pcm) = pcm else {
            let text = format!("{} cannot be muted remotely.", self.name);
            return Err(error(ErrorCode::Unsupported, text));
        };
        pcm.set_volume(if muted { 0.0 } else { volume.unwrap_or(0.6) })
            .await
    }

    // ---- live sound -------------------------------------------------------------------------------

    async fn open_pcm_now(self: &Rc<Self>, sample_rate: u32) -> Result<PcmLink> {
        let name = &self.name;
        if self.is_closed() {
            return Err(Self::closed_error());
        }
        let Some(raop) = self.profile().raop.clone() else {
            let text = format!("{name} cannot play live sound.");
            return Err(error(ErrorCode::Unsupported, text));
        };
        if sample_rate != 44_100 {
            let text = format!("{name} needs sound at 44.1 kHz.");
            return Err(error(ErrorCode::Unsupported, text));
        }
        if let Err((needs, reason)) = self.ctx.raop.can_stream(&raop.txt)
            && needs != RaopNeeds::Password
        {
            return Err(error(ErrorCode::Unsupported, reason));
        }
        self.close_pcm().await;
        let target = RaopTarget {
            host: self.ctx.receiver.host.clone(),
            port: raop.port,
            name: name.clone(),
            txt: raop.txt.clone(),
            password: self
                .ctx
                .credential
                .as_ref()
                .and_then(|c| c.password.clone()),
        };
        let volume = self.s.borrow().volume.unwrap_or(0.6);
        let link = self
            .ctx
            .raop
            .open(target, volume, self.ctx.sender.name.clone())
            .await?;
        if self.is_closed() {
            link.session.close().await;
            return Err(Self::closed_error());
        }
        let id = self.next_id();
        let me = self.me.clone();
        let mut closed = link.closed;
        let watch = spawn_scoped("airplay sound watch", async move {
            let Some(end) = closed.recv().await else {
                return Ok(());
            };
            let Some(conn) = me.upgrade() else {
                return Ok(());
            };
            let ours = {
                let mut s = conn.s.borrow_mut();
                let ours = s.pcm.as_ref().is_some_and(|p| p.id == id);
                if ours {
                    s.pcm = None;
                }
                ours
            };
            if ours {
                let reason = if end.by_receiver {
                    format!("{} ended the audio session: {}", conn.name, end.reason)
                } else {
                    end.reason
                };
                conn.lose(end.by_receiver, reason);
            }
            Ok(())
        });
        self.s.borrow_mut().pcm = Some(PcmState {
            id,
            session: link.session.clone(),
            _watch: watch,
        });
        let sink: Rc<dyn MediaSink> = Rc::new(PcmSinkOf {
            conn: self.me.clone(),
            id,
            session: link.session,
        });
        Ok(PcmLink {
            sound: link.sound,
            sink,
        })
    }

    async fn close_pcm(&self) {
        let pcm = self.s.borrow_mut().pcm.take();
        if let Some(pcm) = pcm {
            pcm.session.close().await;
        }
    }

    // ---- mirroring --------------------------------------------------------------------------------

    async fn open_mirror_now(
        self: &Rc<Self>,
        want: MirrorFormat,
        audio: bool,
    ) -> Result<MirrorLink> {
        if self.is_closed() {
            return Err(Self::closed_error());
        }
        if !can_mirror(self.profile()) {
            let text = format!("{} cannot receive a mirrored screen.", self.name);
            return Err(error(ErrorCode::Unsupported, text));
        }
        let generation = self.begin_load();
        let mut ntp_timing = false;
        let mut attempt = 0;
        loop {
            let wire = self.ensure_wire(false).await?;
            self.current(generation)?;
            let secret = {
                let mut s = self.s.borrow_mut();
                s.wire_used = true;
                s.secret.clone()
            };
            let started = Instant::now();
            let id = self.next_id();
            let me = self.me.clone();
            let receiver = &self.ctx.receiver;
            let start = MirrorStart {
                control: wire.clone(),
                secret,
                host: wire.remote_address().to_string(),
                port: receiver.port,
                name: self.name.clone(),
                features: self.profile().features,
                source_version: source_version_of(&receiver.meta),
                sender: self.ctx.sender.clone(),
                want,
                audio,
                ntp_timing,
                request_timeout: self.t().request,
                random: self.ctx.random,
                on_lost: Rc::new(move |by_receiver, reason| {
                    let Some(conn) = me.upgrade() else { return };
                    let ours = {
                        let mut s = conn.s.borrow_mut();
                        let ours = s.mirror.as_ref().is_some_and(|(m, _)| *m == id);
                        if ours {
                            s.mirror = None;
                        }
                        ours
                    };
                    if ours {
                        if started.elapsed() < MIRROR_EARLY_LOSS {
                            (conn.ctx.on_mirror_failed)();
                        }
                        conn.lose(by_receiver, reason);
                    }
                }),
            };
            match mirroring::open(start).await {
                Ok(link) => {
                    if self.current(generation).is_err() {
                        link.sink.close().await;
                        return Err(error(ErrorCode::Cancelled, "Replaced by a newer request."));
                    }
                    self.s.borrow_mut().mirror = Some((id, link.sink.clone()));
                    let sink: Rc<dyn MediaSink> = Rc::new(MirrorSinkOf {
                        conn: self.me.clone(),
                        id,
                        inner: link.sink,
                    });
                    return Ok(MirrorLink { sink, ..link });
                }
                Err(failure) => {
                    if self.s.borrow().generation == generation {
                        self.drop_wire();
                    }
                    let e = match failure {
                        MirrorError::PtpUnavailable(e) if attempt == 0 => {
                            tracing::info!("{} Trying NTP timing.", e.message);
                            ntp_timing = true;
                            attempt += 1;
                            continue;
                        }
                        MirrorError::PtpUnavailable(e) | MirrorError::Failed(e) => e,
                    };
                    let expected = [
                        ErrorCode::Cancelled,
                        ErrorCode::Closed,
                        ErrorCode::AuthRequired,
                        ErrorCode::AuthFailed,
                        ErrorCode::Busy,
                    ];
                    if !expected.contains(&e.code) {
                        (self.ctx.on_mirror_failed)();
                    }
                    return Err(e);
                }
            }
        }
    }

    /// Ends mirroring: TEARDOWN on its control connection, which is closed then.
    async fn end_mirror(&self) {
        let (mirror, wire, watch) = {
            let mut s = self.s.borrow_mut();
            let Some((_, sink)) = s.mirror.take() else {
                return;
            };
            s.secret = None;
            (sink, s.wire.take(), s.wire_watch.take())
        };
        drop(watch);
        mirror.close().await;
        if let Some(wire) = wire {
            wire.close("closed");
        }
    }

    // ---- teardown ---------------------------------------------------------------------------------

    async fn close_now(self: &Rc<Self>) {
        if self.is_closed() || self.closing.replace(true) {
            return;
        }
        self.end_mirror().await;
        if self.is_closed() {
            return;
        }
        let (playing, wire) = {
            let s = self.s.borrow();
            (s.playback.is_some(), s.wire.clone())
        };
        let legacy = !self.profile().is_airplay2;
        self.begin_load();
        self.s.borrow_mut().closed = true;
        if let Some(wire) = wire.filter(|w| legacy && playing && !w.is_closed()) {
            let options = self.legacy_headers(&[]).timeout(Duration::from_secs(2));
            let _ = wire.request("POST", "/stop", options).await;
        }
        self.drop_wire();
        self.close_pcm().await;
        self.events.send(ConnectionEvent::Closed {
            by_receiver: false,
            reason: "closed".into(),
        });
    }

    fn lose(&self, by_receiver: bool, reason: String) {
        if self.is_closed() {
            return;
        }
        self.begin_load();
        let pcm = {
            let mut s = self.s.borrow_mut();
            s.closed = true;
            s.pcm.take()
        };
        self.drop_wire();
        if let Some(pcm) = pcm {
            spawn_logged("airplay sound close", async move {
                pcm.session.close().await;
                Ok(())
            });
        }
        self.events.send(ConnectionEvent::Closed {
            by_receiver,
            reason,
        });
    }
}

/// Ends live sound and keeps the connection.
struct PcmSinkOf {
    conn: Weak<Conn>,
    id: u64,
    session: Rc<dyn RaopSession>,
}

impl MediaSink for PcmSinkOf {
    fn close(&self) -> Task<()> {
        if let Some(conn) = self.conn.upgrade() {
            let mut s = conn.s.borrow_mut();
            if s.pcm.as_ref().is_some_and(|p| p.id == self.id) {
                s.pcm = None;
            }
        }
        self.session.close()
    }
}

/// Ends mirroring, then the control connection it used.
struct MirrorSinkOf {
    conn: Weak<Conn>,
    id: u64,
    inner: Rc<dyn MediaSink>,
}

impl MediaSink for MirrorSinkOf {
    fn close(&self) -> Task<()> {
        let (conn, id, inner) = (self.conn.clone(), self.id, self.inner.clone());
        Box::pin(async move {
            inner.close().await;
            let Some(conn) = conn.upgrade() else { return };
            let ours = {
                let mut s = conn.s.borrow_mut();
                let ours = s.mirror.as_ref().is_some_and(|(m, _)| *m == id);
                if ours {
                    s.mirror = None;
                }
                ours
            };
            if ours {
                conn.drop_wire();
            }
        })
    }
}

/// What sessions hold: the trait on top of [`Conn`].
pub struct AirplayConnection(pub Rc<Conn>);

impl ReceiverConnection for AirplayConnection {
    fn features(&self) -> ConnectionFeatures {
        let p = self.0.profile();
        ConnectionFeatures {
            subtitle: false,
            pcm: p.raop.is_some(),
            rtc: false,
            mirror: mirroring::AVAILABLE && can_mirror(p),
        }
    }

    fn load(&self, request: LoadRequest) -> Task<Result<()>> {
        let conn = self.0.clone();
        Box::pin(async move { conn.load(request).await })
    }

    fn play(&self) -> Task<Result<()>> {
        let conn = self.0.clone();
        Box::pin(async move { conn.rate(1.0).await })
    }

    fn pause(&self) -> Task<Result<()>> {
        let conn = self.0.clone();
        Box::pin(async move { conn.rate(0.0).await })
    }

    fn seek(&self, position_sec: f64) -> Task<Result<()>> {
        let conn = self.0.clone();
        Box::pin(async move { conn.seek_now(position_sec).await })
    }

    fn stop(&self) -> Task<Result<()>> {
        let conn = self.0.clone();
        Box::pin(async move { conn.stop_now().await })
    }

    fn set_volume(&self, level: f64) -> Task<Result<()>> {
        let conn = self.0.clone();
        Box::pin(async move { conn.set_volume_now(level).await })
    }

    fn set_muted(&self, muted: bool) -> Task<Result<()>> {
        let conn = self.0.clone();
        Box::pin(async move { conn.set_muted_now(muted).await })
    }

    /// Subtitles of URL playback are the receiver's own business: nothing to switch from here.
    fn set_subtitle(&self, _index: Option<usize>) -> Task<Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn open_pcm(&self, sample_rate: u32, _block_frames: u32) -> Task<Result<PcmLink>> {
        let conn = self.0.clone();
        Box::pin(async move { conn.open_pcm_now(sample_rate).await })
    }

    fn open_mirror(&self, want: MirrorFormat, audio: bool) -> Task<Result<MirrorLink>> {
        let conn = self.0.clone();
        Box::pin(async move { conn.open_mirror_now(want, audio).await })
    }

    fn close(&self) -> Task<()> {
        let conn = self.0.clone();
        Box::pin(async move { conn.close_now().await })
    }
}

/// GET with a size cap and a time limit, for pictures that our own server serves.
pub async fn fetch_bytes(url: &str, max_bytes: u64, limit: Duration) -> Result<Vec<u8>> {
    let invalid = || error(ErrorCode::Invalid, "The picture address is not valid.");
    let parsed = url::Url::parse(url).map_err(|_| invalid())?;
    if parsed.scheme() != "http" {
        return Err(invalid());
    }
    let unreadable = || rejected("The picture could not be read.".into());
    let client = farscreen_net::http::Client::default();
    let request = farscreen_net::http::Request::get(url)
        .max_body(max_bytes)
        .timeout(limit);
    match client.send(request).await {
        Ok(res) if res.status.as_u16() == 200 => Ok(res.body.to_vec()),
        Ok(_) => Err(unreadable()),
        Err(farscreen_net::http::HttpError::TooLarge(_)) => {
            Err(rejected("The picture is too large to show.".into()))
        }
        Err(farscreen_net::http::HttpError::Timeout(_)) => {
            Err(rejected("The picture could not be read in time.".into()))
        }
        Err(e) => Err(unreadable().with_source(e)),
    }
}
