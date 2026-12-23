//! Shares a screen or window through the desktop's portal, for Wayland.
//!
//! There is one session with the portal for each [`Choice`], on a thread of its own. It opens the
//! desktop's dialog if need be, and everybody who wants the same choice meanwhile waits for the
//! same answer. When nobody wants its pictures any more, the session stays for a few seconds, so
//! that a pipeline that starts over after a failure does not ask the user again.
//!
//! The dialog belongs to a wish of the user, see [`crate::portal::may_ask`]. A start without one, for
//! a receiver that was away for example, takes up what was shared before or fails.

use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::pin::{Pin, pin};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ashpd::PortalError;
use ashpd::desktop::screencast::{
    CursorMode, Screencast, SelectSourcesOptions, SourceType, Streams,
};
use ashpd::desktop::{PersistMode, Response, ResponseError, Session};
use ashpd::enumflags2::BitFlags;
use ashpd::zbus::zvariant::Value;
use ashpd::zbus::{self, Proxy};
use futures_util::StreamExt;
use parking_lot::Mutex;
use tokio::sync::{Notify, oneshot};

use super::pipewire::{Copier, Stream, Taken, check_installed, lost};
use super::{Board, Grabber};
use crate::capture::next_id;
use crate::clock::Timestamp;
use crate::error::{Result, VideoError, catch};
use crate::geometry::Size;
use crate::portal::{Choice, PORTAL, connect, keep_token, look, runtime, token};

/// How a desktop recognises this program: the name of its desktop file.
const APP_ID: &str = "app.farscreen";
/// For everything before the dialog. The portal may have to be started first.
const PREPARE: Duration = Duration::from_secs(30);
/// For everything after the dialog, until the first picture can come.
const OPEN: Duration = Duration::from_secs(20);
/// For saying that nothing is wanted any more.
const CLOSE: Duration = Duration::from_secs(1);
/// How long a session stays without anybody who wants its pictures.
const KEEP: Duration = Duration::from_secs(10);
/// The time between two pictures meanwhile.
const IDLE_STEP: Duration = Duration::from_secs(1);
/// How soon to look again when every buffer is in use.
const RETRY_BUFFER: Duration = Duration::from_millis(4);

/// How long a wish of the user counts. The receiver may first want a code that is typed in.
const WISH: Duration = Duration::from_secs(180);
/// How long the desktop may take to share again without a question. After that it has opened its
/// dialog all the same, as for a window that is closed now.
const UNASKED: Duration = Duration::from_secs(4);

/// How often and how soon to try again to begin, before the dialog. The part of the portal that
/// belongs to GNOME 46 crashes when a dialog is withdrawn, and takes a moment to come back.
const RETRIES: u32 = 4;
const RETRY: Duration = Duration::from_millis(500);

/// Without PipeWire the desktop closes the session, or the stream ends. So long the connection may take
/// to show that this was the reason, and not the user.
const TELL_APART: Duration = Duration::from_millis(250);

/// GNOME makes the extra screen as large as its first reader wants it.
const EXTRA_SCREEN: Size = Size::new(1920, 1080);

/// What an error is about, for the log.
const WHAT: &str = "ask the desktop to share the screen";

/// The sessions of this process.
static CASTS: Mutex<Vec<Entry>> = Mutex::new(Vec::new());

/// What the user chose to send and nothing has started yet, and since when.
static WISHES: Mutex<Vec<(Choice, Instant)>> = Mutex::new(Vec::new());
/// The user stopped sharing in the desktop while no pipeline was there to hear it. Without the extra
/// screen, then the extra screen.
static STOPPED: [AtomicBool; 2] = [const { AtomicBool::new(false) }; 2];

fn stopped(choice: Choice) -> &'static AtomicBool {
    &STOPPED[usize::from(choice == Choice::Virtual)]
}

/// See [`crate::portal::may_ask`].
pub(crate) fn may_ask(choice: Choice) {
    stopped(choice).store(false, Ordering::Release);
    let shared = (CASTS.lock().iter()).any(|e| e.users > 0 && e.is_usable(choice));
    // Whoever starts now joins in, and the wish would be left for a start that nobody wished for.
    if !shared {
        wish(choice);
    }
}

fn wish(choice: Choice) {
    let mut wishes = WISHES.lock();
    wishes.retain(|(other, _)| *other != choice);
    wishes.push((choice, Instant::now()));
}

fn take_wish(choice: Choice) -> bool {
    let mut wishes = WISHES.lock();
    wishes.retain(|(_, since)| since.elapsed() < WISH);
    let before = wishes.len();
    wishes.retain(|(other, _)| *other != choice);
    wishes.len() < before
}

#[cfg(test)]
pub(crate) fn forget_wishes() {
    WISHES.lock().clear();
    for stopped in &STOPPED {
        stopped.store(false, Ordering::Release);
    }
}

struct Entry {
    choice: Choice,
    cast: Arc<Cast>,
    users: usize,
    /// Since when there are none.
    idle: Option<Instant>,
}

impl Entry {
    fn is_outdated(&self) -> bool {
        self.cast.board.outdated.load(Ordering::Acquire)
    }

    fn is_usable(&self, choice: Choice) -> bool {
        self.choice == choice && !self.is_outdated() && !self.cast.board.is_closed()
    }
}

/// A session, seen from all threads.
struct Cast {
    board: Arc<Board>,
    /// Tells the thread that there is something to look at.
    wake: Arc<Notify>,
    stop: AtomicBool,
}

impl Cast {
    /// Returns when nobody wants the session any more, before it has begun.
    async fn stopped(&self) {
        while !self.stop.load(Ordering::Acquire) {
            self.wake.notified().await;
        }
    }

    /// How long the session may still go on; None while somebody wants it.
    fn rest(self: &Arc<Self>) -> Option<Duration> {
        let mut casts = CASTS.lock();
        let Some(index) = casts.iter().position(|e| Arc::ptr_eq(&e.cast, self)) else {
            return Some(Duration::ZERO);
        };
        let rest = KEEP.saturating_sub(casts[index].idle?.elapsed());
        if rest.is_zero() {
            // Under the lock, so that nobody can take it up again.
            casts.remove(index);
        }
        Some(rest)
    }
}

/// Returns at once. The board tells whether the user is still being asked.
pub(super) fn start(choice: Choice) -> Result<(Arc<Board>, Portal)> {
    // Nobody should have to answer a dialog in vain.
    check_installed()?;
    let wished = take_wish(choice);
    let mut casts = CASTS.lock();
    let mut found = casts.iter().position(|entry| entry.is_usable(choice));
    if found.is_none() && choice == Choice::Last {
        // What was chosen last may be shared already, as something new.
        found = (casts.iter())
            .position(|entry| entry.is_usable(Choice::New) && !entry.cast.board.is_asking());
    }
    if let Some(index) = found {
        let entry = &mut casts[index];
        entry.users += 1;
        entry.idle = None;
        let cast = Arc::clone(&entry.cast);
        return Ok((Arc::clone(&cast.board), Portal { cast }));
    }
    let board = Arc::new(Board::default());
    board.asking.store(true, Ordering::Release);
    let cast = Arc::new(Cast {
        board: Arc::clone(&board),
        wake: Arc::new(Notify::new()),
        stop: AtomicBool::new(false),
    });
    let own = Arc::clone(&cast);
    std::thread::Builder::new()
        .name("farscreen-portal".into())
        .spawn(move || {
            let work = || runtime()?.block_on(serve(&own, choice, wished));
            let result = catch("the portal thread", work).and_then(|result| result);
            if let Err(err) = &result {
                tracing::info!(%err, ?choice, "sharing the screen ended");
            }
            let ended = matches!(result, Err(VideoError::SourceGone));
            own.board.close(result.err());
            // Nobody will come for its last picture.
            CASTS.lock().retain(|entry| {
                let idle = entry.users == 0 && Arc::ptr_eq(&entry.cast, &own);
                if idle && ended {
                    stopped(choice).store(true, Ordering::Release);
                }
                !idle
            });
        })
        .map_err(|err| VideoError::Thread(err.to_string()))?;
    // One that has ended is of no use to anybody new.
    casts.retain(|entry| entry.choice != choice || entry.is_outdated());
    casts.push(Entry {
        choice,
        cast: Arc::clone(&cast),
        users: 1,
        idle: None,
    });
    Ok((board, Portal { cast }))
}

/// Whoever starts from now on gets a session of its own, with a dialog, and one that a stopped pipeline left
/// behind ends. See [`crate::portal::ask_again`].
pub(crate) fn let_go(choice: Choice) {
    stopped(choice).store(false, Ordering::Release);
    wish(choice);
    let mut casts = CASTS.lock();
    casts.retain(|entry| {
        if entry.choice != choice {
            return true;
        }
        let used = entry.users > 0;
        entry.cast.board.outdated.store(true, Ordering::Release);
        if !used {
            entry.cast.wake.notify_one();
        }
        used
    });
}

/// A share in a session.
pub(super) struct Portal {
    cast: Arc<Cast>,
}

impl Grabber for Portal {
    fn set_step(&self, _: Duration) {
        self.cast.wake.notify_one();
    }
}

impl Drop for Portal {
    fn drop(&mut self) {
        let mut casts = CASTS.lock();
        let found = casts.iter().position(|e| Arc::ptr_eq(&e.cast, &self.cast));
        // One that has ended may have been replaced.
        let Some(index) = found else { return };
        casts[index].users -= 1;
        if casts[index].users > 0 {
            return;
        }
        casts[index].idle = Some(Instant::now());
        let board = &self.cast.board;
        *board.step.lock() = IDLE_STEP;
        if board.is_asking() || board.is_closed() || board.outdated.load(Ordering::Acquire) {
            // An open dialog goes away with those who wanted the answer, and nobody comes back to
            // what was replaced.
            self.cast.stop.store(true, Ordering::Release);
            casts.remove(index);
        }
        self.cast.wake.notify_one();
    }
}

/// The body of the thread. An error is what the board tells about the end. The dialog may only open
/// when the user `wished` for this.
async fn serve(cast: &Arc<Cast>, choice: Choice, wished: bool) -> Result<()> {
    match share(cast, choice, wished).await {
        // Nobody was asked, so this was not an answer. After the end of PipeWire, it and the desktop
        // may need another moment.
        Err(VideoError::System { detail, .. }) if !wished => Err(VideoError::Interrupted(detail)),
        end => end,
    }
}

async fn share(cast: &Arc<Cast>, choice: Choice, wished: bool) -> Result<()> {
    if !wished {
        if stopped(choice).load(Ordering::Acquire) {
            return Err(VideoError::SourceGone);
        }
        if token(choice).is_none() {
            return Err(VideoError::NeedsDialog);
        }
    }
    let prepared = tokio::select! {
        biased;
        // The portal ends what has begun when the connection goes away.
        () = cast.stopped() => return Ok(()),
        prepared = tokio::time::timeout(PREPARE, Talk::prepare(choice)) => prepared,
    };
    let mut talk = prepared.map_err(|_| failed("the portal does not answer"))??;
    let answer = tokio::select! {
        biased;
        () = cast.stopped() => {
            tracing::debug!("nobody waits for the desktop's dialog any more");
            talk.cancel().await;
            return Ok(());
        }
        () = tokio::time::sleep(UNASKED), if !wished => {
            tracing::info!(?choice, "the desktop asks what to share, but nobody has started it");
            keep_token(choice, None);
            talk.cancel().await;
            return Err(VideoError::NeedsDialog);
        }
        answer = talk.answer() => answer,
    };
    let shared = async {
        let (node, remote) = answer.map_err(|err| refused(err, choice))?;
        let line = remote.try_clone().map_err(failed)?;
        let mut lost = pin!(lost(line));
        let stream = tokio::select! {
            biased;
            () = cast.stopped() => return Ok(()),
            () = &mut lost => return Err(interrupted()),
            stream = open(remote, node, choice, Arc::clone(&cast.wake)) => stream?,
        };
        cast.board.asking.store(false, Ordering::Release);
        cast.board.listeners.wake();
        tracing::info!(?choice, node, "the desktop shares the screen");
        show(cast, &stream, &mut talk.closed, lost).await
    };
    let end = shared.await;
    talk.close().await;
    end
}

fn failed(detail: impl std::fmt::Display) -> VideoError {
    VideoError::System {
        what: WHAT,
        detail: detail.to_string(),
    }
}

/// What the end of the dialog without a choice means.
fn refused(err: ashpd::Error, choice: Choice) -> VideoError {
    match err {
        ashpd::Error::Response(ResponseError::Cancelled) => {
            // What was shown to the portal does not avoid the dialog, or is used up.
            if choice != Choice::New {
                keep_token(choice, None);
            }
            VideoError::Refused
        }
        ashpd::Error::Response(ResponseError::Other) => failed("the desktop could not do it"),
        err => failed(err),
    }
}

/// Opening blocks until PipeWire answers, so it has a thread of its own.
async fn open(remote: OwnedFd, node: u32, choice: Choice, wake: Arc<Notify>) -> Result<Stream> {
    let wanted = (choice == Choice::Virtual).then_some(EXTRA_SCREEN);
    let (tell, told) = oneshot::channel();
    std::thread::Builder::new()
        .name("farscreen-stream".into())
        .spawn(move || {
            let stream = catch("opening the stream", || {
                Stream::open(remote, node, wanted, wake)
            });
            // Where nobody waits any more, this ends the stream.
            drop(tell.send(stream.and_then(|stream| stream)));
        })
        .map_err(|err| VideoError::Thread(err.to_string()))?;
    match tokio::time::timeout(OPEN, told).await {
        Ok(Ok(stream)) => stream,
        _ => Err(failed("PipeWire does not answer")),
    }
}

/// Puts pictures on the board until the session ends or nobody wants it any more.
async fn show(
    cast: &Arc<Cast>,
    stream: &Stream,
    closed: &mut Closed,
    mut lost: Pin<&mut impl Future<Output = ()>>,
) -> Result<()> {
    let copier = Copier::new();
    let mut due = Timestamp::now();
    let mut waiting = None;
    let mut size = None;
    loop {
        let rest = cast.rest();
        if rest == Some(Duration::ZERO) || cast.stop.load(Ordering::Acquire) {
            return Ok(());
        }
        let now = Timestamp::now();
        if now >= due {
            // While a buffer was missing, something newer may have come.
            waiting = stream.take().or(waiting);
            match waiting.as_ref().map(|sample| copier.copy(sample)) {
                Some(Taken::Picture(picture)) => {
                    waiting = None;
                    if size.replace(picture.size) != Some(picture.size) {
                        tracing::debug!(size = ?picture.size, "the size of the source");
                    }
                    cast.board.show(picture);
                    let step = *cast.board.step.lock();
                    // A picture may come a little late without delaying all that follow.
                    due = due.max(now - step / 4) + step;
                    continue;
                }
                Some(Taken::Busy) => due = now + RETRY_BUFFER,
                Some(Taken::Nothing) => {
                    waiting = None;
                    continue;
                }
                Some(Taken::Unreadable(err)) => return Err(err),
                None => {}
            }
        }
        if let Some(why) = stream.end() {
            // A closed window ends its stream, and the desktop need not say anything else.
            if size.is_none() {
                return Err(failed(why));
            }
            tracing::debug!(why, "no more pictures");
            return Err(why_gone(lost).await);
        }
        let next = (due > now).then(|| due.since(now));
        let next = rest.into_iter().chain(next).min();
        tokio::select! {
            biased;
            () = &mut lost => return Err(interrupted()),
            () = &mut *closed => return Err(why_gone(lost).await),
            () = cast.wake.notified() => {
                // A new rate counts from the last picture on.
                let step = *cast.board.step.lock();
                due = due.min(Timestamp::now() + step);
            }
            () = tokio::time::sleep(next.unwrap_or_default()), if next.is_some() => {}
        }
    }
}

/// The desktop has ended the share: because the user wanted it, or because PipeWire is gone.
async fn why_gone(lost: Pin<&mut impl Future<Output = ()>>) -> VideoError {
    match tokio::time::timeout(TELL_APART, lost).await {
        Ok(()) => interrupted(),
        Err(_) => VideoError::SourceGone,
    }
}

fn interrupted() -> VideoError {
    VideoError::Interrupted("PipeWire has closed it".into())
}

type Closed = Pin<Box<dyn Future<Output = ()>>>;

/// A session with the portal, ready for its dialog.
struct Talk {
    portal: Screencast,
    session: Rc<Session<Screencast>>,
    choice: Choice,
    /// What stands for the question while the dialog is open.
    request: Proxy<'static>,
    handle: String,
    /// Ends when the desktop has closed the session, or when the portal has gone.
    closed: Closed,
}

impl Talk {
    async fn prepare(choice: Choice) -> Result<Self> {
        let bus = connect().await.map_err(failed)?;
        let offer = look(&bus).await.map_err(|err| {
            tracing::warn!(%err, "no portal");
            VideoError::Missing("xdg-desktop-portal with its part for this desktop")
        })?;
        if !offer.has(choice) {
            return Err(VideoError::CaptureUnsupported);
        }
        // Newer desktops want to know who asks. Older ones find out by themselves or do not know
        // this call, and none knows a program that is not installed.
        if let Ok(id) = APP_ID.parse()
            && let Err(err) = ashpd::register_host_app_with_connection(bus.clone(), id).await
        {
            tracing::debug!(%err, "the portal does not register this program");
        }
        let portal = Screencast::with_connection(bus).await.map_err(failed)?;

        let sources = match choice {
            Choice::Virtual => SourceType::Virtual.into(),
            _ => {
                let monitor = offer.has_monitors().then_some(SourceType::Monitor);
                let window = offer.has_windows().then_some(SourceType::Window);
                let both = monitor.into_iter().chain(window);
                both.fold(BitFlags::empty(), |all, one| all | one)
            }
        };
        let options = |token: Option<&str>| {
            SelectSourcesOptions::default()
                .set_sources(sources)
                .set_multiple(false)
                .set_cursor_mode(offer.draws_pointer().then_some(CursorMode::Embedded))
                .set_persist_mode(offer.has_tokens().then_some(PersistMode::ExplicitlyRevoked))
                .set_restore_token(token.filter(|_| offer.has_tokens()))
        };
        let token = token(choice);
        let mut session = select(&portal, options(token.as_deref())).await;
        for _ in 0..RETRIES {
            let Err(ashpd::Error::Response(ResponseError::Other)) = &session else {
                break;
            };
            tokio::time::sleep(RETRY).await;
            session = select(&portal, options(token.as_deref())).await;
        }
        // A damaged token must not be an obstacle for ever. Nobody was asked yet.
        if let Err(ashpd::Error::Portal(PortalError::InvalidArgument(err))) = &session
            && token.is_some()
        {
            tracing::info!(err, "the portal does not take the kept permission");
            keep_token(choice, None);
            session = select(&portal, options(None)).await;
        }
        let session = Rc::new(session.map_err(failed)?);
        let closed = watch(&portal, Rc::clone(&session)).await.map_err(failed)?;
        let (handle, request) = request(&portal).await.map_err(failed)?;
        Ok(Self {
            portal,
            session,
            choice,
            request,
            handle,
            closed,
        })
    }

    /// Opens the dialog if the desktop needs one, and waits for the answer: the node, and a
    /// connection to PipeWire that may see it.
    async fn answer(&mut self) -> Result<(u32, OwnedFd), ashpd::Error> {
        // Not `Screencast::start`, which keeps to itself what is needed to close the dialog.
        let mut answers = self.request.receive_signal("Response").await?;
        let options = HashMap::from([("handle_token", Value::from(self.handle.as_str()))]);
        let wanted = (&*self.session, "", options);
        let started = self.portal.call_method("Start", &wanted);
        started.await.map_err(PortalError::from)?;
        let message = tokio::select! {
            biased;
            message = answers.next() => message.ok_or(ashpd::Error::NoResponse)?,
            () = &mut self.closed => return Err(ashpd::Error::NoResponse),
        };
        let answer = message.body().deserialize::<Response<Streams>>()?;
        let streams = match answer {
            Response::Ok(streams) => streams,
            Response::Err(err) => return Err(err.into()),
        };
        // It is worth nothing any more once it was shown.
        keep_token(self.choice, streams.restore_token());
        let stream = streams.streams().first().ok_or(ashpd::Error::NoResponse)?;
        let node = stream.pipe_wire_node_id();
        let remote = self
            .portal
            .open_pipe_wire_remote(&*self.session, Default::default());
        Ok((node, remote.await?))
    }

    /// Closes the dialog.
    async fn cancel(self) {
        let closing = self.request.call_method("Close", &());
        if !matches!(tokio::time::timeout(CLOSE, closing).await, Ok(Ok(_))) {
            tracing::debug!("the dialog could not be closed by itself");
        }
        self.close().await;
    }

    async fn close(self) {
        // Fails when the desktop has closed it.
        let _ = tokio::time::timeout(CLOSE, self.session.close()).await;
    }
}

/// A new session that knows what is wanted. Opens no dialog yet.
async fn select(
    portal: &Screencast,
    options: SelectSourcesOptions,
) -> Result<Session<Screencast>, ashpd::Error> {
    let session = portal.create_session(Default::default()).await?;
    let selected = portal.select_sources(&session, options).await;
    match selected.and_then(|request| request.response()) {
        Ok(()) => Ok(session),
        Err(err) => {
            let _ = session.close().await;
            Err(err)
        }
    }
}

/// What ends together with the session. It listens already when this returns.
async fn watch(
    portal: &Screencast,
    session: Rc<Session<Screencast>>,
) -> Result<Closed, ashpd::Error> {
    let mut owner = portal.receive_owner_changed().await?;
    let (listening, mut ready) = oneshot::channel();
    let mut closed: Closed = Box::pin(async move {
        let signal = match session.receive_closed().await {
            Ok(signal) => signal,
            Err(err) => return drop(listening.send(Err(err))),
        };
        let _ = listening.send(Ok(()));
        tokio::pin!(signal);
        tokio::select! {
            _ = signal.next() => {}
            _ = owner.next() => tracing::warn!("the portal has gone"),
        }
    });
    tokio::select! {
        biased;
        ready = &mut ready => ready.unwrap_or(Err(ashpd::Error::NoResponse))?,
        () = &mut closed => return Err(ready.try_recv().ok().and_then(Result::err)
            .unwrap_or(ashpd::Error::NoResponse)),
    }
    Ok(closed)
}

/// The name of the question that is asked next, and what the portal will answer on. The portal
/// makes the path from the name in this way, so that no answer can be missed.
async fn request(portal: &Screencast) -> Result<(String, Proxy<'static>), zbus::Error> {
    let handle = format!("farscreen{}", next_id());
    let bus = portal.connection();
    let sender = bus.unique_name().map(|name| name.replace('.', "_"));
    let sender = sender.unwrap_or_default();
    let sender = sender.trim_start_matches(':');
    let path = format!("/org/freedesktop/portal/desktop/request/{sender}/{handle}");
    let request = zbus::proxy::Builder::new(bus)
        .destination(PORTAL)?
        .path(path)?
        .interface("org.freedesktop.portal.Request")?
        // It has none.
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await?;
    Ok((handle, request))
}

#[cfg(test)]
mod tests;
