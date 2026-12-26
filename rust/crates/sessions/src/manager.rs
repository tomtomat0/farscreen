//! Sessions with receivers: what is sent where, and the commands that change it.

use crate::plan::LIVE_SETTINGS;
use crate::queue::{CurrentMedia, Member, QueuePlayer};
use crate::session::{Host, Services, Session, SessionTimeouts, Waited, portal};
use farscreen_core::{
    BaseDeps, Drivers, EngineClient, Events, Lease, LiveStreamService, MediaLibrary,
    ReceiverRegistry, RegistryEvent, Result, SourcesService, Task, spawn_logged, spawn_scoped,
};
use farscreen_model::{
    AppState, AuthPrompt, AuthPromptKind, CaptureSource, CaptureSourceKind, Command, CommandOrigin,
    CommandType, ErrorCode, FarscreenError, MediaItem, MediaQueueState, NoticeLevel, PlaybackState,
    PlaybackStatus, PortalSource, Session as SessionView, SourceSpec, same_source,
    validate::saved_source,
};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::future::{pending, ready};
use std::rc::{Rc, Weak};
use std::time::Duration;
use tokio::time::Instant;

const SETTINGS_DEBOUNCE: Duration = Duration::from_millis(250);
/// "Previous" goes back to the start of the item first when more than this was played.
const RESTART_AFTER_SEC: f64 = 5.0;
const STORE_KEY: &str = "selectedSource";
/// A source that ends again right after each new capture is not captured again for ever.
const RECAPTURE_WINDOW: Duration = Duration::from_secs(60);
const MAX_RECAPTURES: usize = 3;
/// After the desktop's dialog was closed without the choice that it was opened for.
pub(crate) const WENT_BACK: &str = "The change was not confirmed in your desktop's dialog. Farscreen still sends \
                         the same as before.";

/// What the sessions use. The network and the HTTP server of `wiring.ts` are not needed here:
/// streams and the media library publish what receivers fetch.
pub struct SessionDeps {
    /// Settings, state, commands, notices and clock.
    pub base: BaseDeps,
    /// Captures and players.
    pub engine: Rc<dyn EngineClient>,
    /// The screens and windows that can be sent.
    pub sources: Rc<dyn SourcesService>,
    /// The receivers that were found.
    pub registry: Rc<dyn ReceiverRegistry>,
    /// One driver per receiver family.
    pub drivers: Drivers,
    /// Live streams over HTTP.
    pub live: Rc<dyn LiveStreamService>,
    /// The queue and its files.
    pub media: Rc<dyn MediaLibrary>,
}

/// Checks a source that came from a command, maybe sent by a phone, or from disk.
pub fn valid_source(source: &SourceSpec) -> Option<SourceSpec> {
    saved_source(&serde_json::to_value(source).ok()?)
}

/// Whether the listed sources still contain `source`. Display source ids are positions, so after
/// a monitor is unplugged another one can take the same id: the display id tells them apart when
/// both are known.
fn still_listed(source: &SourceSpec, sources: &[CaptureSource]) -> bool {
    let (id, display) = match source {
        SourceSpec::Display {
            source_id,
            display_id,
        } => (source_id, display_id.as_ref()),
        SourceSpec::Window { source_id } => (source_id, None),
        _ => return false,
    };
    let Some(listed) = sources.iter().find(|s| s.source_id == *id) else {
        return false;
    };
    match (display, &listed.display_id) {
        (Some(wanted), Some(listed)) => wanted == listed,
        _ => true,
    }
}

/// Runs the same wish on several receivers; fails only when it worked nowhere.
async fn all(tasks: Vec<Task<Result<()>>>) -> Result<()> {
    let count = tasks.len();
    let results = futures_util::future::join_all(tasks).await;
    let mut errors = results
        .into_iter()
        .filter_map(|r| r.err())
        .collect::<Vec<_>>();
    if count > 0 && errors.len() == count {
        return Err(errors.swap_remove(0));
    }
    Ok(())
}

/// The sessions that said that their source has ended, and whether they were running.
type Reporters = Vec<(Rc<Session>, bool)>;

/// Every session that plays the queue, or sends something.
pub struct Sessions {
    me: Weak<Self>,
    svc: Rc<Services>,
    sessions: RefCell<Vec<Rc<Session>>>,
    /// Sessions that are ending; a new one with the same receiver waits for them.
    leaving: RefCell<Vec<Rc<Session>>>,
    player: RefCell<QueuePlayer>,
    selected: RefCell<Option<SourceSpec>>,
    ending: Cell<bool>,
    closed: Cell<bool>,
    /// Sources that have ended.
    checking: RefCell<HashMap<String, Reporters>>,
    /// The warning that what was sent has ended. It stays until something is sent again.
    warned: RefCell<Option<String>>,
    /// The warning that a change did not happen. It stays until the next choice, or until nothing is
    /// sent any more.
    went_back: RefCell<Option<String>>,
    recaptures: RefCell<HashMap<String, Vec<Instant>>>,
    events: Events<()>,
    listening: RefCell<Option<Lease>>,
}

impl Sessions {
    /// Sessions with the default time limits; registers the commands and state.
    pub fn new(deps: SessionDeps) -> Rc<Self> {
        Self::with_timeouts(deps, SessionTimeouts::default())
    }

    /// For tests that want other time limits.
    pub fn with_timeouts(deps: SessionDeps, timeouts: SessionTimeouts) -> Rc<Self> {
        let SessionDeps {
            base,
            engine,
            sources,
            registry,
            drivers,
            live,
            media,
        } = deps;
        let saved = base.store.value(STORE_KEY);
        let selected = saved.as_ref().and_then(saved_source);
        let svc = Rc::new(Services::new(
            base,
            engine,
            registry,
            drivers,
            live,
            media.clone(),
            sources,
            timeouts,
        ));
        let me = Rc::new_cyclic(|me| Self {
            me: me.clone(),
            svc,
            sessions: RefCell::default(),
            leaving: RefCell::default(),
            player: RefCell::new(QueuePlayer::new(media)),
            selected: RefCell::new(selected),
            ending: Cell::new(false),
            closed: Cell::new(false),
            checking: RefCell::default(),
            warned: RefCell::default(),
            went_back: RefCell::default(),
            recaptures: RefCell::default(),
            events: Events::new(),
            listening: RefCell::default(),
        });
        me.provide();
        me.register_commands();
        let listening = spawn_scoped("listening for changes", listen(Rc::downgrade(&me)));
        *me.listening.borrow_mut() = Some(listening);
        me
    }

    fn base(&self) -> &BaseDeps {
        &self.svc.base
    }

    fn provide(&self) {
        let state = &self.base().state;
        let me = self.me.clone();
        state.provide("selectedSource", move |s: &mut AppState| {
            if let Some(me) = me.upgrade() {
                s.selected_source = me.selected_source();
            }
        });
        let me = self.me.clone();
        state.provide("sessions", move |s: &mut AppState| {
            if let Some(me) = me.upgrade() {
                s.sessions = me.list();
            }
        });
        let me = self.me.clone();
        state.provide("authPrompt", move |s: &mut AppState| {
            if let Some(me) = me.upgrade() {
                s.auth_prompt = me.auth_prompt();
            }
        });
        let me = self.me.clone();
        state.provide("queue", move |s: &mut AppState| {
            if let Some(me) = me.upgrade() {
                s.queue = MediaQueueState {
                    playback: me.playback(),
                    ..me.svc.media.queue()
                };
            }
        });
    }

    // ---- state ----------------------------------------------------------------------------------

    /// What every receiver gets, in the order they were connected.
    pub fn list(&self) -> Vec<SessionView> {
        self.all_sessions().iter().map(|s| s.view()).collect()
    }

    /// The source the user chose last, if any. While the desktop may ask about it and something else is
    /// still sent, that is named.
    pub fn selected_source(&self) -> Option<SourceSpec> {
        let wish = self.wish()?;
        let changes = |s: &Rc<Session>| s.is_changing() && s.desired().is_same(&wish);
        let Some(changing) = self.all_sessions().into_iter().find(changes) else {
            return Some(wish);
        };
        // The desktop shares nothing where there is only sound.
        Some(self.shared().unwrap_or_else(|| changing.view().source))
    }

    /// The source the user chose last, also while the desktop asks about it.
    fn wish(&self) -> Option<SourceSpec> {
        self.selected.borrow().clone()
    }

    /// One name for everything that the desktop shares now. Where receivers get different things, it is
    /// the one with which the desktop asks each time, so that the next start sends nothing unasked.
    fn shared(&self) -> Option<SourceSpec> {
        let sessions = self.all_sessions();
        self.one_name(sessions.iter().filter_map(|s| s.shared()).collect())
    }

    fn one_name(&self, shared: Vec<SourceSpec>) -> Option<SourceSpec> {
        let first = shared.first()?;
        if shared.iter().all(|s| s.is_same(first)) {
            return Some(first.clone());
        }
        let extra = |s: &SourceSpec| s.portal() == Some(PortalSource::Virtual);
        let new = PortalSource::New.id();
        // It is missing only where there is nothing yet that could be sent unasked.
        let listed = self.svc.sources.list().iter().any(|s| s.source_id == new);
        Some(portal(match shared.iter().any(extra) && listed {
            true => PortalSource::New,
            false => PortalSource::Chosen,
        }))
    }

    /// The queue's playback, put together from every receiver that plays it.
    pub fn playback(&self) -> PlaybackStatus {
        let members = self.queue_members();
        self.player.borrow().status(&members, self.svc.now())
    }

    /// The oldest question to the user.
    pub fn auth_prompt(&self) -> Option<AuthPrompt> {
        let prompts = self
            .all_sessions()
            .iter()
            .filter_map(|s| s.prompt())
            .collect::<Vec<_>>();
        prompts
            .into_iter()
            .min_by_key(|(order, _)| *order)
            .map(|(_, p)| p)
    }

    /// Fires after every change of the state above.
    pub fn events(&self) -> &Events<()> {
        &self.events
    }

    /// Marks every session as ending before it returns; the task waits for them.
    pub fn stop_all(&self, reason: Option<String>) -> Task<()> {
        let sessions = self.all_sessions();
        if !sessions.is_empty() {
            let why = reason.map(|r| format!(": {r}")).unwrap_or_default();
            tracing::info!("stopping everything{why}");
        }
        self.ending.set(true);
        let mut waiting: Vec<Task<()>> = sessions.iter().map(|s| s.close()).collect();
        let leaving = self.leaving.borrow().clone();
        waiting.extend(leaving.iter().map(|s| s.close()));
        let me = self.me.clone();
        let done = tokio::task::spawn_local(async move {
            futures_util::future::join_all(waiting).await;
            if let Some(me) = me.upgrade() {
                me.ending.set(false);
            }
        });
        Box::pin(async move {
            let _ = done.await;
        })
    }

    /// Ends every session and stops listening.
    pub fn close(&self) -> Task<()> {
        self.closed.set(true);
        self.listening.borrow_mut().take();
        self.stop_all(Some("shutting down".into()))
    }

    fn all_sessions(&self) -> Vec<Rc<Session>> {
        self.sessions.borrow().clone()
    }

    fn find(&self, receiver_id: &str) -> Option<Rc<Session>> {
        let sessions = self.sessions.borrow();
        sessions
            .iter()
            .find(|s| s.receiver_id == receiver_id)
            .cloned()
    }

    fn session(&self, receiver_id: &str) -> Result<Rc<Session>> {
        self.find(receiver_id).ok_or_else(|| {
            let text = "Nothing is being sent to this receiver.";
            FarscreenError::new(ErrorCode::Invalid, text)
        })
    }

    fn notify(&self) {
        // A failed session holds nothing open, so its receiver may age out of the list.
        for s in self.all_sessions() {
            self.svc.registry.set_in_use(&s.receiver_id, !s.failed());
        }
        self.base().state.invalidate();
        self.events.emit(());
    }

    fn select(&self, source: SourceSpec) {
        if same_source(self.selected.borrow().as_ref(), Some(&source)) {
            return;
        }
        // Window ids mean nothing after a restart.
        if !matches!(source, SourceSpec::Window { .. }) {
            let value = serde_json::to_value(&source).ok();
            self.base().store.set_value(STORE_KEY, value);
        }
        *self.selected.borrow_mut() = Some(source);
        self.notify();
    }

    fn default_display(&self) -> Option<SourceSpec> {
        let list = self.svc.sources.list();
        let displays: Vec<&CaptureSource> = list
            .iter()
            .filter(|s| s.kind == CaptureSourceKind::Display)
            .collect();
        let display = (displays.iter())
            .find(|s| s.primary == Some(true))
            .or(displays.first())?;
        Some(SourceSpec::Display {
            source_id: display.source_id.clone(),
            display_id: display.display_id.clone(),
        })
    }

    /// "Something new" was chosen once, for the sending that has ended. The next one shows the same
    /// again, and does not ask each time.
    ///
    /// Whoever stops while the desktop still asks about the change from the extra screen to a real one
    /// has not made it. The next start could send a screen that was chosen some time ago.
    ///
    /// Receivers that only get sound do not count: nobody was asked for them.
    fn settle_choice(&self, ended: &Session) {
        if ended.only_sound() {
            return;
        }
        let wish = ended.desired();
        let extra = ended.before().and_then(|s| s.portal()) == Some(PortalSource::Virtual);
        let next = match wish.portal() {
            Some(PortalSource::New) if ended.was_shown() => PortalSource::Chosen,
            Some(PortalSource::Chosen) if !ended.was_shown() && extra => PortalSource::Virtual,
            _ => return,
        };
        if same_source(self.wish().as_ref(), Some(&wish))
            && !(self.all_sessions().iter()).any(|s| s.desired().is_same(&wish) && !s.only_sound())
        {
            let next = portal(next);
            self.select(next.clone());
            for s in self.all_sessions() {
                s.rename_sound(&wish, &next);
            }
        }
    }

    /// Something sensible is always selected; a display that was unplugged is replaced.
    ///
    /// Not so what the desktop's dialog picks: it is not listed while the desktop's portal starts, or
    /// after a crash. In its place, what was chosen some time ago would be sent, and nobody would be asked.
    fn ensure_selection(&self) {
        let sources = self.svc.sources.list();
        if sources.is_empty() {
            return;
        }
        let selected = self.wish();
        let asks = |s: &CaptureSource| PortalSource::of(&s.source_id).is_some();
        let waits = |s: &SourceSpec| s.portal().is_some() && sources.iter().any(asks);
        let stale = (selected.as_ref()).is_some_and(|s| {
            matches!(s, SourceSpec::Display { .. }) && !still_listed(s, &sources) && !waits(s)
        });
        if selected.is_some() && !stale {
            return;
        }
        if let Some(selected) = &selected
            && self
                .all_sessions()
                .iter()
                .any(|s| s.desired().is_same(selected))
        {
            return;
        }
        if let Some(fallback) = self.default_display() {
            self.select(fallback);
        }
    }

    // ---- sessions -------------------------------------------------------------------------------

    /// Sessions a new source can be applied to: not those that never got a connection.
    fn reachable(&self) -> Vec<Rc<Session>> {
        let all = self.all_sessions();
        all.into_iter()
            .filter(|s| !s.failed() || s.connected())
            .collect()
    }

    fn members(&self) -> Vec<Rc<Session>> {
        self.reachable()
            .into_iter()
            .filter(|s| s.plays_queue())
            .collect()
    }

    fn queue_members(&self) -> Vec<Member> {
        let all = self.all_sessions();
        all.iter()
            .filter(|s| s.plays_queue())
            .map(|s| s.member())
            .collect()
    }

    fn start_session(&self, receiver_id: &str, source: SourceSpec) -> Rc<Session> {
        let after = (self.leaving.borrow().iter())
            .rev()
            .find(|s| s.receiver_id == receiver_id)
            .cloned();
        let host: Weak<dyn Host> = self.me.clone();
        let session = Session::start(
            self.svc.clone(),
            host,
            receiver_id.to_owned(),
            source,
            after,
        );
        self.sessions.borrow_mut().push(session.clone());
        session
    }

    fn connect(
        &self,
        receiver_id: String,
        wanted: Option<SourceSpec>,
        origin: CommandOrigin,
    ) -> Task<Result<()>> {
        let me = self.me.clone();
        Box::pin(async move {
            let Some(me) = me.upgrade() else {
                return Err(stopping());
            };
            if me.ending.get() || me.closed.get() {
                return Err(stopping());
            }
            if me.svc.registry.get(&receiver_id).is_none() {
                let text = "This receiver is no longer available.";
                return Err(FarscreenError::new(ErrorCode::Unreachable, text));
            }
            let source = match wanted {
                None => {
                    if me.wish().is_none() && me.svc.sources.list().is_empty() {
                        me.svc.sources.refresh().await;
                    }
                    me.ensure_selection();
                    let Some(selected) = me.wish() else {
                        let text = "Choose what to send first.";
                        return Err(FarscreenError::new(ErrorCode::Invalid, text));
                    };
                    selected
                }
                Some(wanted) => {
                    let Some(source) = valid_source(&wanted) else {
                        return Err(FarscreenError::new(
                            ErrorCode::Invalid,
                            "This cannot be sent.",
                        ));
                    };
                    if me.wish().is_none() {
                        me.select(source.clone());
                    }
                    source
                }
            };
            if source == SourceSpec::Media && me.player.borrow().current().is_none() {
                let Some(first) = me.current_item() else {
                    let text = "Add a file to the queue first.";
                    return Err(FarscreenError::new(ErrorCode::Invalid, text));
                };
                me.player.borrow_mut().set(Some(first), false);
            }
            let existing = me.find(&receiver_id);
            if let Some(session) = &existing
                && !session.failed()
                && (session.desired().is_same(&source) || session.keeps(&source))
            {
                // Asked twice: report the outcome of what is already under way.
                let waiting = session.wait(true);
                return me.settled(session, waiting, origin).await;
            }
            // What was chosen before is still shared for some seconds after its last session. Only
            // together with another receiver is that what the user means by something new.
            let shown = source.portal() == Some(PortalSource::New)
                && (me.all_sessions().iter()).any(|s| {
                    s.receiver_id != receiver_id
                        && s.desired().is_same(&source)
                        && !s.failed()
                        && !s.resuming()
                        && !s.only_sound()
                });
            if !shown {
                me.svc.engine.source_chosen(&source);
            }
            let session = match existing {
                Some(session) => session,
                None => me.start_session(&receiver_id, source.clone()),
            };
            me.svc.registry.set_in_use(&receiver_id, true);
            session.show(source);
            let waiting = session.wait(true);
            me.notify();
            let warned = me.warned.borrow().clone();
            let result = me.settled(&session, waiting, origin).await;
            if let Some(id) = warned.filter(|_| result.is_ok()) {
                me.base().notices.dismiss(&id);
            }
            result
        })
    }

    /// Waits for the wish, but not for a person typing a password.
    async fn settled(
        &self,
        session: &Session,
        waiting: Task<Waited>,
        origin: CommandOrigin,
    ) -> Result<()> {
        match waiting.await {
            Waited::Done(result) => result,
            Waited::Prompted(kind) if origin == CommandOrigin::Remote => {
                let what = match kind {
                    AuthPromptKind::Pin => "the code shown on its screen",
                    AuthPromptKind::Password => "its password",
                };
                let name = (self.svc.registry.get(&session.receiver_id))
                    .map_or_else(|| "This receiver".to_owned(), |r| r.name);
                let text = format!("{name} asks for {what}. Enter it on the computer.");
                Err(FarscreenError::new(ErrorCode::AuthRequired, text))
            }
            Waited::Prompted(_) => Ok(()),
        }
    }

    /// Shows `source` on `session` and waits, but not for a password.
    fn show(session: &Session, source: SourceSpec) -> Task<Result<()>> {
        session.show(source);
        let waiting = session.wait(true);
        Box::pin(async move {
            match waiting.await {
                Waited::Done(result) => result,
                Waited::Prompted(_) => Ok(()),
            }
        })
    }

    fn select_source(&self, requested: SourceSpec) -> Task<Result<()>> {
        let Some(source) = valid_source(&requested) else {
            let error = FarscreenError::new(ErrorCode::Invalid, "This cannot be sent.");
            return Box::pin(ready(Err(error)));
        };
        self.forget_went_back();
        self.select(source.clone());
        let mut targets = self.reachable();
        targets.retain(|s| !s.keeps(&source));
        // Without a receiver nothing starts for this, and the next one makes it a wish of its own.
        if !targets.is_empty() {
            self.svc.engine.source_chosen(&source);
        }
        if source == SourceSpec::Media {
            // Browsing to an empty queue must not interrupt what is on screen.
            if self.player.borrow().current().is_none() {
                let Some(first) = self.current_item() else {
                    return Box::pin(ready(Ok(())));
                };
                if !targets.is_empty() {
                    self.player.borrow_mut().set(Some(first), false);
                }
            }
        } else {
            // Coming back to the queue continues there.
            let position = self.position();
            self.player.borrow_mut().set_start(position);
        }
        // Those that show it already change with the engine, but not one that took it up again
        // without the dialog.
        let new = source.portal() == Some(PortalSource::New);
        if new {
            (targets.iter())
                .filter(|s| !s.failed() && !s.resuming())
                .for_each(|s| s.asks_anew());
        }
        let tasks = (targets.iter())
            .filter(|s| !s.desired().is_same(&source) || s.failed() || new && s.resuming())
            .map(|s| Self::show(s, source.clone()))
            .collect();
        Box::pin(all(tasks))
    }

    fn position(&self) -> f64 {
        let members = self.queue_members();
        self.player.borrow().position(&members, self.svc.now())
    }

    /// `reason` is what the engine said to `session` about the end, which was `running` until then or had
    /// just been started.
    async fn source_ended(
        self: Rc<Self>,
        session: Rc<Session>,
        source: SourceSpec,
        reason: String,
        running: bool,
    ) {
        let id = match &source {
            SourceSpec::Display { source_id, .. } | SourceSpec::Window { source_id } => {
                source_id.clone()
            }
            _ => return,
        };
        // Every session that shows it reports the same event.
        {
            let mut checking = self.checking.borrow_mut();
            let first = !checking.contains_key(&id);
            let told = checking.entry(id.clone()).or_default();
            told.push((session, running));
            if !first {
                return;
            }
        }
        let sources = self.svc.sources.refresh().await;
        let told = (self.checking.borrow_mut().remove(&id)).unwrap_or_default();
        if source.portal().is_some() && told.iter().all(|(_, running)| !running) {
            for (session, _) in &told {
                self.declined(session, &source);
            }
        }
        let affected: Vec<Rc<Session>> = (self.all_sessions().into_iter())
            // Those that wait for the desktop hear its answer themselves, and may go on.
            .filter(|s| s.desired().is_same(&source) && !s.is_asked())
            .collect();
        let affected = match source.portal() {
            Some(_) => Self::unshared(affected, &told),
            None => affected,
        };
        let now = Instant::now();
        let recent: Vec<Instant> = (self.recaptures.borrow().get(&id).into_iter().flatten())
            .filter(|t| now.duration_since(**t) < RECAPTURE_WINDOW)
            .copied()
            .collect();
        // The way to ask the desktop is always listed. Taking it again would open its dialog
        // unasked, or share again what the user has just stopped.
        let asks = source.portal().is_some();
        let listed = !asks && still_listed(&source, &sources);
        if listed && recent.len() < MAX_RECAPTURES {
            // Still there: a display changed its mode, a window moved to another desktop.
            let mut times = recent;
            times.push(now);
            self.recaptures.borrow_mut().insert(id, times);
            for s in affected {
                s.recapture();
            }
            return;
        }
        self.recaptures.borrow_mut().remove(&id);
        let window = matches!(source, SourceSpec::Window { .. });
        if !affected.is_empty() {
            let text = match (listed, window) {
                _ if asks => reason,
                (false, true) => "The window you were sending was closed.".to_owned(),
                (false, false) => "The screen you were sending was disconnected.".to_owned(),
                (true, _) => format!(
                    "The {} you were sending keeps stopping, so Farscreen stopped sending it.",
                    if window { "window" } else { "screen" }
                ),
            };
            // Info is for those who look at the panel. With the panel closed nothing would tell that
            // sending has ended by itself, perhaps while it was being taken up again. Who declines the
            // desktop's dialog knows it.
            let ran = affected.iter().any(|s| s.is_sending());
            let level = match cfg!(target_os = "linux") && ran {
                true => NoticeLevel::Warning,
                false => NoticeLevel::Info,
            };
            let id = self.base().notices.add(level, text, None);
            if level == NoticeLevel::Warning {
                *self.warned.borrow_mut() = Some(id);
            }
        }
        for s in affected {
            drop(s.close());
        }
        if !asks && same_source(self.selected.borrow().as_ref(), Some(&source)) {
            *self.selected.borrow_mut() = None;
            self.ensure_selection();
            self.notify();
        }
    }

    /// The user has declined `wish` in the dialog that `session` waited for.
    fn declined(&self, session: &Session, wish: &SourceSpec) {
        for s in self.all_sessions() {
            if s.number != session.number {
                s.declined(wish);
            }
        }
    }

    /// Which of the sessions with one name for what the desktop shares end when it has ended for those that
    /// have `told` so. The name can stand for several shares, and each receiver may have its own.
    fn unshared(sessions: Vec<Rc<Session>>, told: &[(Rc<Session>, bool)]) -> Vec<Rc<Session>> {
        let has_told = |s: &Rc<Session>| told.iter().any(|(other, _)| Rc::ptr_eq(s, other));
        // Without that, somebody has only declined to share something more.
        let ended = told.iter().any(|(_, running)| *running);
        let goes_on = |s: &Rc<Session>| !has_told(s) && !s.only_sound() && s.is_delivering();
        let shared = sessions.iter().any(goes_on);
        let ends = |s: &Rc<Session>| {
            let with_it = match s.only_sound() {
                // It goes with the last picture.
                true => !shared,
                // Trying again would share what the user has just stopped.
                false => !s.is_delivering(),
            };
            has_told(s) || s.failed() || ended && with_it
        };
        sessions.into_iter().filter(ends).collect()
    }

    fn forget_went_back(&self) {
        let told = self.went_back.borrow_mut().take();
        if let Some(id) = told {
            self.base().notices.dismiss(&id);
        }
    }

    // ---- passwords and codes --------------------------------------------------------------------

    fn prompting(&self, receiver_id: &str) -> Result<Rc<Session>> {
        let found = (self.all_sessions().into_iter())
            .find(|s| s.receiver_id == receiver_id && s.prompt().is_some());
        found.ok_or_else(|| {
            let text = "This receiver is not waiting for a code.";
            FarscreenError::new(ErrorCode::Invalid, text)
        })
    }

    fn submit_auth(&self, receiver_id: &str, secret: String) -> Task<Result<()>> {
        if secret.trim().is_empty() {
            let error = FarscreenError::new(ErrorCode::Invalid, "Enter the code or password.");
            return Box::pin(ready(Err(error)));
        }
        let session = match self.prompting(receiver_id) {
            Ok(session) => session,
            Err(error) => return Box::pin(ready(Err(error))),
        };
        if let Err(error) = session.answer(secret) {
            return Box::pin(ready(Err(error)));
        }
        let waiting = session.wait(true);
        self.notify();
        Box::pin(async move {
            match waiting.await {
                Waited::Done(result) => result,
                Waited::Prompted(_) => {
                    let error = session.prompt().and_then(|(_, p)| p.error);
                    let text = error.unwrap_or_else(|| "That was not accepted. Try again.".into());
                    Err(FarscreenError::new(ErrorCode::AuthFailed, text))
                }
            }
        })
    }

    fn cancel_auth(&self, receiver_id: &str) -> Result<()> {
        self.prompting(receiver_id)?.cancel_auth()?;
        self.notify();
        Ok(())
    }

    // ---- the queue ------------------------------------------------------------------------------

    fn current_item(&self) -> Option<MediaItem> {
        let queue = self.svc.media.queue();
        let current = queue
            .current_id
            .as_deref()
            .and_then(|id| self.svc.media.get(id));
        current.or_else(|| queue.items.first().cloned())
    }

    /// Lets every receiver that plays the queue take up the current item.
    fn start_queue(&self) {
        for s in self.members() {
            drop(Self::show(&s, SourceSpec::Media));
        }
        self.notify();
    }

    fn play(&self, item: MediaItem) -> Task<Result<()>> {
        self.player.borrow_mut().set(Some(item), false);
        self.select(SourceSpec::Media);
        let targets = self.reachable();
        self.notify();
        if targets.is_empty() {
            let error = FarscreenError::new(ErrorCode::Invalid, "Choose a receiver to play on.");
            return Box::pin(ready(Err(error)));
        }
        let tasks = targets
            .iter()
            .map(|s| Self::show(s, SourceSpec::Media))
            .collect();
        Box::pin(all(tasks))
    }

    fn play_command(&self, item_id: Option<String>) -> Task<Result<()>> {
        let item = match &item_id {
            None => self.current_item(),
            Some(id) => self.svc.media.get(id),
        };
        let Some(item) = item else {
            let text = if item_id.is_none() {
                "The queue is empty."
            } else {
                "This file is no longer in the queue."
            };
            return Box::pin(ready(Err(FarscreenError::new(ErrorCode::Invalid, text))));
        };
        let state = self.playback().state;
        let current = self.player.borrow().current();
        let loaded = current.is_some_and(|c| c.item.id == item.id) && !self.members().is_empty();
        use PlaybackState::*;
        if item_id.is_none() && loaded && matches!(state, Paused | Playing | Buffering | Loading) {
            // Plain "play" continues what is loaded instead of starting over.
            self.select(SourceSpec::Media);
            if state == Paused {
                return self.pause_queue(false);
            }
            return Box::pin(ready(Ok(())));
        }
        self.play(item)
    }

    fn pause_queue(&self, paused: bool) -> Task<Result<()>> {
        if self.player.borrow().current().is_none() {
            let error = FarscreenError::new(ErrorCode::Invalid, "Nothing is playing.");
            return Box::pin(ready(Err(error)));
        }
        self.player.borrow_mut().set_paused(paused);
        let tasks = self
            .members()
            .iter()
            .map(|s| s.sync_media_pause())
            .collect();
        self.after(all(tasks))
    }

    /// Tells about the change once `task` is done.
    fn after(&self, task: impl Future<Output = Result<()>> + 'static) -> Task<Result<()>> {
        let me = self.me.clone();
        Box::pin(async move {
            let result = task.await;
            if let Some(me) = me.upgrade() {
                me.notify();
            }
            result
        })
    }

    fn stop_queue(&self) -> Task<Result<()>> {
        if self.player.borrow().current().is_none() {
            return Box::pin(ready(Ok(())));
        }
        self.player.borrow_mut().set(None, false);
        self.notify();
        let tasks = self
            .members()
            .iter()
            .map(|s| Self::show(s, SourceSpec::Media))
            .collect();
        Box::pin(all(tasks))
    }

    fn seek(&self, position: f64) -> Task<Result<()>> {
        if self.player.borrow().current().is_none() {
            let error = FarscreenError::new(ErrorCode::Invalid, "Nothing is playing.");
            return Box::pin(ready(Err(error)));
        }
        if !position.is_finite() {
            let error = FarscreenError::new(ErrorCode::Invalid, "Invalid position.");
            return Box::pin(ready(Err(error)));
        }
        let duration = self.playback().duration_sec.unwrap_or(f64::INFINITY);
        let target = position.max(0.0).min((duration - 0.5).max(0.0));
        self.player.borrow_mut().set_start(target);
        let tasks = self
            .members()
            .iter()
            .map(|s| s.seek_media(target))
            .collect();
        Box::pin(all(tasks))
    }

    fn skip(&self, next: bool) -> Task<Result<()>> {
        let playing = self.player.borrow().current().is_some();
        if !next && playing && self.position() > RESTART_AFTER_SEC {
            return self.seek(0.0);
        }
        let item = if next {
            self.svc.media.next_item(true)
        } else {
            self.svc.media.previous_item()
        };
        let Some(item) = item else {
            let text = if next {
                "This is the last file in the queue."
            } else {
                "This is the first file in the queue."
            };
            return Box::pin(ready(Err(FarscreenError::new(ErrorCode::Invalid, text))));
        };
        self.play(item)
    }

    fn set_subtitle(&self, subtitle_id: Option<String>) -> Task<Result<()>> {
        self.svc.media.set_subtitle(subtitle_id.as_deref());
        let members = self.members();
        let tasks = members
            .iter()
            .map(|s| s.apply_subtitle(subtitle_id.as_deref()))
            .collect();
        self.after(all(tasks))
    }

    fn on_library_change(&self) {
        let current = self.player.borrow().current();
        if let Some(current) = current
            && self.svc.media.get(&current.item.id).is_none()
        {
            let stopping = self.stop_queue();
            spawn_logged("stopping a removed file", async move {
                if let Err(error) = stopping.await {
                    tracing::debug!("stopping a removed file: {error}");
                }
                Ok(())
            });
        }
        self.notify();
    }

    fn volume_session(&self, receiver_id: &str) -> Result<Rc<Session>> {
        let session = self.session(receiver_id)?;
        if let Some(receiver) = self.svc.registry.get(receiver_id)
            && !receiver.capabilities.volume
        {
            let text = format!(
                "The volume of {} cannot be changed from here.",
                receiver.name
            );
            return Err(FarscreenError::new(ErrorCode::Unsupported, text));
        }
        Ok(session)
    }

    // ---- commands -------------------------------------------------------------------------------

    fn register_commands(&self) {
        use CommandType as T;
        let types = [
            T::SourceSelect,
            T::ReceiverConnect,
            T::ReceiverDisconnect,
            T::ReceiverSetVolume,
            T::ReceiverSetMuted,
            T::ReceiverSubmitAuth,
            T::ReceiverCancelAuth,
            T::SessionPause,
            T::SessionResume,
            T::SessionsStopAll,
            T::MediaPlay,
            T::MediaPause,
            T::MediaResume,
            T::MediaStop,
            T::MediaSeek,
            T::MediaNext,
            T::MediaPrevious,
            T::MediaSetSubtitle,
        ];
        let me = self.me.clone();
        self.base()
            .bus
            .register(&types, move |command, origin| match me.upgrade() {
                Some(me) => me.command(command, origin),
                None => Box::pin(ready(Err(stopping()))),
            });
    }

    fn command(&self, command: Command, origin: CommandOrigin) -> Task<Result<()>> {
        let done = |result: Result<()>| -> Task<Result<()>> { Box::pin(ready(result)) };
        let on = |receiver_id: &str, act: &dyn Fn(&Rc<Session>) -> Task<Result<()>>| match self
            .session(receiver_id)
        {
            Ok(session) => act(&session),
            Err(error) => done(Err(error)),
        };
        match command {
            Command::SourceSelect { source } => self.select_source(source),
            Command::ReceiverConnect {
                receiver_id,
                source,
            } => self.connect(receiver_id, source, origin),
            Command::ReceiverDisconnect { receiver_id } => match self.find(&receiver_id) {
                Some(session) => {
                    let closing = session.close();
                    Box::pin(async move {
                        closing.await;
                        Ok(())
                    })
                }
                None => done(Ok(())),
            },
            Command::ReceiverSetVolume { receiver_id, level } => {
                if !level.is_finite() {
                    return done(Err(FarscreenError::new(
                        ErrorCode::Invalid,
                        "Invalid volume.",
                    )));
                }
                match self.volume_session(&receiver_id) {
                    Ok(session) => session.set_volume(level),
                    Err(error) => done(Err(error)),
                }
            }
            Command::ReceiverSetMuted { receiver_id, muted } => {
                match self.volume_session(&receiver_id) {
                    Ok(session) => session.set_muted(muted),
                    Err(error) => done(Err(error)),
                }
            }
            Command::ReceiverSubmitAuth {
                receiver_id,
                secret,
            } => self.submit_auth(&receiver_id, secret),
            Command::ReceiverCancelAuth { receiver_id } => done(self.cancel_auth(&receiver_id)),
            Command::SessionPause { receiver_id } => on(&receiver_id, &|s| s.set_paused(true)),
            Command::SessionResume { receiver_id } => on(&receiver_id, &|s| s.set_paused(false)),
            Command::SessionsStopAll => {
                let stopping = self.stop_all(Some("requested".into()));
                Box::pin(async move {
                    stopping.await;
                    Ok(())
                })
            }
            Command::MediaPlay { item_id } => self.play_command(item_id),
            Command::MediaPause => self.pause_queue(true),
            Command::MediaResume => self.play_command(None),
            Command::MediaStop => self.stop_queue(),
            Command::MediaSeek { position_sec } => self.seek(position_sec),
            Command::MediaNext => self.skip(true),
            Command::MediaPrevious => self.skip(false),
            Command::MediaSetSubtitle { subtitle_id } => self.set_subtitle(subtitle_id),
            _ => done(Err(FarscreenError::new(
                ErrorCode::Internal,
                "This command does not belong to the sessions.",
            ))),
        }
    }
}

fn stopping() -> FarscreenError {
    FarscreenError::new(ErrorCode::Cancelled, "Farscreen is stopping.")
}

impl Host for Sessions {
    fn current_media(&self) -> Option<CurrentMedia> {
        self.player.borrow().current()
    }

    fn media_position(&self) -> f64 {
        self.position()
    }

    fn media_progress(&self) {
        let members = self.queue_members();
        let moved = self.player.borrow_mut().progress(&members);
        if moved {
            self.start_queue();
        }
        self.notify();
    }

    fn changed(&self) {
        self.notify();
    }

    fn source_ended(&self, session: &Rc<Session>, source: SourceSpec, reason: &str, running: bool) {
        if let Some(me) = self.me.upgrade() {
            let ended = me.source_ended(session.clone(), source, reason.to_owned(), running);
            tokio::task::spawn_local(ended);
        }
    }

    fn shows_instead(&self, session: &Session, wish: &SourceSpec, declined: bool) {
        if declined {
            self.declined(session, wish);
        }
        // What the pages name, and what the next start sends, is what is sent now. Without a picture that is
        // the sound.
        let sessions = self.all_sessions();
        let shared = |s: &Rc<Session>| s.shared().or_else(|| s.shared_soon());
        let now = self.one_name(sessions.iter().filter_map(shared).collect());
        let now = now.unwrap_or_else(|| session.desired());
        if same_source(self.wish().as_ref(), Some(wish)) {
            self.select(now.clone());
        }
        for s in self.all_sessions() {
            s.rename_sound(wish, &now);
        }
        if declined {
            // Info goes away by itself, and whoever left the dialog alone would not see it. What is
            // sent still is perhaps what was meant to end.
            let notices = &self.base().notices;
            let id = notices.add(NoticeLevel::Warning, WENT_BACK, None);
            *self.went_back.borrow_mut() = Some(id);
        }
        self.notify();
    }

    fn agreed(&self, session: &Session, wish: &SourceSpec) {
        for s in self.all_sessions() {
            if s.number != session.number {
                s.agreed(wish);
            }
        }
    }

    fn asks_elsewhere(&self, session: &Session) -> bool {
        let wish = session.desired();
        // Sound alone needs no dialog, and one that is away as well has none.
        let asks = |s: &Rc<Session>| {
            let starts = s.is_working() && s.connected();
            s.desired().is_same(&wish)
                && !s.only_sound()
                && (s.is_delivering() || starts || s.is_asked())
        };
        let others = self.all_sessions();
        (others.iter()).any(|s| s.number != session.number && asks(s))
    }

    fn asks_again(&self, session: &Rc<Session>) {
        // Together with another receiver there is still a dialog, or the picture already.
        if !self.asks_elsewhere(session) {
            self.svc.engine.source_tried_again(&session.desired());
        }
    }

    fn asks_nothing(&self) {
        // Else the click would count for a receiver that comes back later, also after the user has stopped
        // the share in the desktop. What only takes up its picture again needs no click.
        let waits = |s: &Rc<Session>| {
            s.is_working() && !s.resuming()
                || s.is_asked()
                // The engine asks again for it by itself.
                || s.is_delivering() && s.desired().portal() == Some(PortalSource::New)
        };
        if !self.all_sessions().iter().any(waits) {
            self.svc.engine.nothing_chosen();
        }
    }

    fn removed(&self, session: &Rc<Session>) {
        let id = session.receiver_id.clone();
        self.sessions
            .borrow_mut()
            .retain(|s| !Rc::ptr_eq(s, session));
        self.leaving.borrow_mut().push(session.clone());
        let ended = session.close();
        let (me, gone) = (self.me.clone(), Rc::downgrade(session));
        tokio::task::spawn_local(async move {
            ended.await;
            if let (Some(me), Some(gone)) = (me.upgrade(), gone.upgrade()) {
                me.leaving.borrow_mut().retain(|s| !Rc::ptr_eq(s, &gone));
            }
        });
        let still = self.find(&id).is_some();
        self.svc.registry.set_in_use(&id, still);
        self.settle_choice(session);
        // It may have ended before anything started, as while its receiver asked for a code.
        self.asks_nothing();
        if self.sessions.borrow().is_empty() {
            self.forget_went_back();
        }
        if session.plays_queue() {
            let members = self.queue_members();
            let media = session.media();
            let moved = (self.player.borrow_mut()).left(media.as_ref(), &members, self.svc.now());
            if moved {
                self.start_queue();
            }
        }
        self.notify();
    }
}

/// Settings, receivers, the queue and the capture sources change the sessions.
async fn listen(me: Weak<Sessions>) -> Result<()> {
    let Some(sessions) = me.upgrade() else {
        return Ok(());
    };
    let mut settings = sessions.base().store.events().subscribe();
    let mut registry = sessions.svc.registry.events().subscribe();
    let mut media = sessions.svc.media.events().subscribe();
    let mut sources = sessions.svc.sources.events().subscribe();
    drop(sessions);
    let mut refresh_at: Option<Instant> = None;
    loop {
        let wait = async {
            match refresh_at {
                Some(at) => tokio::time::sleep_until(at).await,
                None => pending().await,
            }
        };
        tokio::select! {
            changed = settings.recv() => {
                let Some(changed) = changed else { return Ok(()) };
                if changed.changed.iter().any(|k| LIVE_SETTINGS.contains(k)) {
                    refresh_at = Some(Instant::now() + SETTINGS_DEBOUNCE);
                }
            }
            event = registry.recv() => {
                let Some(event) = event else { return Ok(()) };
                let Some(me) = me.upgrade() else { return Ok(()) };
                match event {
                    RegistryEvent::Online(receiver) => {
                        if let Some(session) = me.find(&receiver.id) {
                            session.retry_now();
                        }
                    }
                    RegistryEvent::Changed => {
                        for s in me.all_sessions() {
                            if s.failed() && me.svc.registry.get(&s.receiver_id).is_none() {
                                drop(s.close());
                            }
                        }
                    }
                    RegistryEvent::Offline(_) => {}
                }
            }
            event = media.recv() => {
                if event.is_none() { return Ok(()) }
                let Some(me) = me.upgrade() else { return Ok(()) };
                me.on_library_change();
            }
            event = sources.recv() => {
                if event.is_none() { return Ok(()) }
                let Some(me) = me.upgrade() else { return Ok(()) };
                me.ensure_selection();
            }
            () = wait => {
                refresh_at = None;
                let Some(me) = me.upgrade() else { return Ok(()) };
                for s in me.all_sessions() {
                    s.refresh();
                }
            }
        }
    }
}
