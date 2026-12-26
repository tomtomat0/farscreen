//! Shares a screen or window through the desktop's portal, for Wayland.
//!
//! There is one session with the portal for each [`Choice`], on a thread of its own. It opens the
//! desktop's dialog if need be, and everybody who wants the same choice meanwhile waits for the
//! same answer. When nobody wants its pictures any more, the session stays for a few seconds, so
//! that a pipeline that starts over after a failure does not ask the user again.
//!
//! While the desktop asks what to show instead, a pipeline holds its [`Share`], so that the session is
//! still there when the user does not choose anything else.
//!
//! The dialog belongs to a wish of the user, see [`crate::portal::may_ask`]. A start without one, for
//! a receiver that was away for example, takes up what was shared before or fails.

use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::pin::{Pin, pin};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use ashpd::PortalError;
use ashpd::desktop::screencast::{
    CursorMode, Screencast, SelectSourcesOptions, SourceType, Streams,
};
use ashpd::desktop::{PersistMode, Response, ResponseError, Session};
use ashpd::enumflags2::BitFlags;
use ashpd::zbus::fdo::DBusProxy;
use ashpd::zbus::proxy::MethodFlags;
use ashpd::zbus::zvariant::serialized::Context;
use ashpd::zbus::zvariant::{LE, ObjectPath, Value, to_bytes};
use ashpd::zbus::{self, Proxy};
use futures_util::StreamExt;
use parking_lot::Mutex;
use tokio::sync::{Notify, oneshot};

use super::pipewire::{Copier, Stream, Taken, Unfinished, check_installed, lost};
use super::{Board, Grabber, Picture};
use crate::capture::next_id;
use crate::clock::Timestamp;
use crate::error::{Result, VideoError, catch};
use crate::geometry::Size;
use crate::portal::{Choice, Offer, PORTAL, connect, is_slow, keep_token, look, runtime, token};

/// How a desktop recognises this program: the name of its desktop file.
const APP_ID: &str = "app.farscreen";
/// For everything before the dialog. The portal may have to be started first.
const PREPARE: Duration = Duration::from_secs(30);
/// Nobody answers a dialog as fast as this.
const AT_ONCE: Duration = Duration::from_millis(400);
/// How long the desktop's part of the portal gets to say what it shares after it was started.
const WAKE_UP: Duration = Duration::from_secs(3);
/// For everything after the dialog, until the first picture can come.
const OPEN: Duration = Duration::from_secs(20);
/// For saying that nothing is wanted any more.
const CLOSE: Duration = Duration::from_secs(1);
/// How long a session stays without anybody who wants its pictures.
const KEEP: Duration = Duration::from_secs(10);
/// The time between two pictures meanwhile.
const IDLE_STEP: Duration = Duration::from_secs(1);
/// The first picture usually comes at once. A window that is minimised may have none for long.
const LATE: Duration = Duration::from_secs(5);
/// How long an empty picture is held back while another one may still be drawn.
const EMPTY: Duration = Duration::from_secs(1);
/// How soon to look again when every buffer is in use.
const RETRY_BUFFER: Duration = Duration::from_millis(4);

/// How long a wish of the user counts. The receiver may first want a code that is typed in.
const WISH_COUNTS: Duration = Duration::from_secs(180);
/// How long the desktop may take to share again without a question. After that it has opened its
/// dialog all the same, as for a window that is closed now.
const UNASKED: Duration = Duration::from_secs(4);

/// How often and how soon to try again to begin, before the dialog. The part of the portal that
/// belongs to GNOME 46 crashes when a dialog is withdrawn, and takes a moment to come back.
const RETRIES: u32 = 4;
const RETRY: Duration = Duration::from_millis(500);

/// How long a portal that has gone may stay away until a start without a click starts it. It mostly goes
/// with the whole desktop, and would come back in the middle of that. How often to look meanwhile.
const AWAY: Duration = Duration::from_secs(10);
const AWAY_STEP: Duration = Duration::from_millis(200);

/// How long a stream that has answered is left alone before it is asked again whether it still works.
const ASK: Duration = Duration::from_secs(5);
/// How long the answer may take, in seconds. It comes at once unless the computer is very busy.
const ANSWER: u32 = 10;

/// Without PipeWire the desktop closes the session, or the stream ends. So long the connection may take
/// to show that this was the reason, and not the user.
const TELL_APART: Duration = Duration::from_millis(250);

/// GNOME makes the extra screen as large as its first reader wants it.
const EXTRA_SCREEN: Size = Size::new(1920, 1080);

/// What an error is about, for the log.
const WHAT: &str = "ask the desktop to share the screen";

/// The sessions of this process.
static CASTS: Mutex<Vec<Entry>> = Mutex::new(Vec::new());

/// What the user chose to send last, if nothing has started for that yet, and since when. There is only one,
/// so that no click from before counts for a start that nobody wished for. The end of a share takes it
/// away too: a click from before that must not bring back what the user has just stopped.
static WISH: Mutex<Option<Wish>> = Mutex::new(None);
/// How often the user has chosen something, which ends the wait for a portal that has gone.
static CLICKS: AtomicU32 = AtomicU32::new(0);
/// The desktop has ended a share, and nobody has started one since. Without the extra screen, then the
/// extra screen.
static STOPPED: [AtomicBool; 2] = [const { AtomicBool::new(false) }; 2];

struct Wish {
    choice: Choice,
    since: Instant,
    /// The user chose it earlier, and it only starts over.
    again: bool,
}

fn stopped(choice: Choice) -> &'static AtomicBool {
    &STOPPED[usize::from(choice == Choice::Virtual)]
}

/// See [`crate::portal::may_ask`], and [`crate::portal::may_ask_again`] for `again`.
pub(crate) fn may_ask(choice: Choice, again: bool) {
    if !again {
        CLICKS.fetch_add(1, Ordering::Release);
    }
    // Whoever starts now joins in, and the wish would be left for a start that nobody wished for. Not so
    // something new, see `let_go`.
    let shared =
        choice != Choice::New && (CASTS.lock().iter()).any(|e| e.users > 0 && e.is_usable(choice));
    *WISH.lock() = (!shared).then(|| Wish {
        choice,
        since: Instant::now(),
        again,
    });
}

/// See [`crate::portal::nothing_chosen`].
pub(crate) fn nothing_chosen() {
    *WISH.lock() = None;
}

fn take_wish(choice: Choice) -> Option<Wish> {
    let mut wish = WISH.lock();
    wish.take_if(|wish| wish.choice == choice || wish.since.elapsed() >= WISH_COUNTS)
        .filter(|wish| wish.since.elapsed() < WISH_COUNTS)
}

#[cfg(test)]
pub(crate) fn forget_wishes() {
    nothing_chosen();
    for stopped in &STOPPED {
        stopped.store(false, Ordering::Release);
    }
}

struct Entry {
    id: u64,
    choice: Choice,
    cast: Arc<Cast>,
    users: usize,
    /// How many may come back to it.
    shares: usize,
    /// Since when there are none.
    idle: Option<Instant>,
}

impl Entry {
    fn join(&mut self) -> (Arc<Board>, Portal) {
        self.users += 1;
        self.idle = None;
        let cast = Arc::clone(&self.cast);
        (Arc::clone(&cast.board), Portal { cast })
    }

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

    /// How long the session may still go on; None while somebody wants it or may come back.
    fn rest(self: &Arc<Self>) -> Option<Duration> {
        let mut casts = CASTS.lock();
        let Some(index) = casts.iter().position(|e| Arc::ptr_eq(&e.cast, self)) else {
            return Some(Duration::ZERO);
        };
        if casts[index].shares > 0 {
            return None;
        }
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
    let wish = take_wish(choice);
    let clicks = CLICKS.load(Ordering::Acquire);
    // Only a click starts a portal that has gone at once.
    let patience = (wish.as_ref())
        .is_none_or(|wish| wish.again)
        .then_some(clicks);
    let wished = wish.is_some();
    let mut casts = CASTS.lock();
    let mut found = casts.iter().position(|entry| entry.is_usable(choice));
    if found.is_none() && choice == Choice::Last {
        // What was chosen last may be shared already, as something new.
        found = (casts.iter())
            .position(|entry| entry.is_usable(Choice::New) && !entry.cast.board.is_asking());
    }
    if let Some(index) = found {
        return Ok(casts[index].join());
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
            let work = || runtime()?.block_on(serve(&own, choice, wished, patience));
            let result = catch("the portal thread", work).and_then(|result| result);
            if let Err(err) = &result {
                tracing::info!(%err, ?choice, "sharing the screen ended");
            }
            own.board.close(result.err());
            // Nobody will come for its last picture.
            (CASTS.lock()).retain(|e| e.users > 0 || !Arc::ptr_eq(&e.cast, &own));
        })
        .map_err(|err| VideoError::Thread(err.to_string()))?;
    // One that has ended is of no use to anybody new.
    casts.retain(|entry| entry.choice != choice || entry.is_outdated());
    casts.push(Entry {
        id: next_id(),
        choice,
        cast: Arc::clone(&cast),
        users: 1,
        shares: 0,
        idle: None,
    });
    Ok((board, Portal { cast }))
}

/// Goes on with a session, also when something else was chosen since. One that has ended is not opened anew,
/// whatever is allowed: whoever comes back to it has not asked for that, and perhaps the user has ended it.
pub(super) fn go_on(id: ShareId) -> Result<(Arc<Board>, Portal)> {
    let mut casts = CASTS.lock();
    let open = |entry: &&mut Entry| entry.id == id.0 && !entry.cast.board.is_closed();
    let entry = casts.iter_mut().find(open);
    entry.map(Entry::join).ok_or(VideoError::SourceGone)
}

/// Whoever starts from now on gets a session of its own, with a dialog, and one that a stopped pipeline left
/// behind ends. See [`crate::portal::ask_again`].
pub(crate) fn let_go(choice: Choice) {
    let mut casts = CASTS.lock();
    casts.retain(|entry| {
        if entry.choice != choice {
            return true;
        }
        let used = entry.users > 0 || entry.shares > 0;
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

    fn share(&self) -> Option<Share> {
        let mut casts = CASTS.lock();
        let mut casts = casts.iter_mut();
        let entry = casts.find(|e| Arc::ptr_eq(&e.cast, &self.cast))?;
        entry.shares += 1;
        Some(Share {
            cast: Arc::clone(&self.cast),
            id: ShareId(entry.id, entry.choice),
        })
    }
}

/// One session with the portal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ShareId(u64, Choice);

impl ShareId {
    /// The name for it later on: what was new is what was chosen last then.
    pub(crate) fn choice(self) -> Choice {
        match self.1 {
            Choice::New => Choice::Last,
            choice => choice,
        }
    }
}

/// Keeps what the desktop shares, for a pipeline that may come back to it. Costs next to nothing
/// meanwhile.
pub struct Share {
    cast: Arc<Cast>,
    id: ShareId,
}

impl Share {
    pub fn id(&self) -> ShareId {
        self.id
    }

    /// The desktop shares it no more: nobody can come back to it.
    pub fn is_over(&self) -> bool {
        self.cast.board.is_closed()
    }
}

impl std::fmt::Debug for Share {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.id.fmt(f)
    }
}

impl Clone for Share {
    fn clone(&self) -> Self {
        let mut casts = CASTS.lock();
        if let Some(entry) = casts.iter_mut().find(|e| e.id == self.id.0) {
            entry.shares += 1;
        }
        Self {
            cast: Arc::clone(&self.cast),
            id: self.id,
        }
    }
}

impl Drop for Share {
    fn drop(&mut self) {
        let mut casts = CASTS.lock();
        // It may have ended.
        let Some(index) = casts.iter().position(|e| e.id == self.id.0) else {
            return;
        };
        casts[index].shares -= 1;
        if casts[index].users == 0 && casts[index].shares == 0 && casts[index].is_outdated() {
            self.cast.stop.store(true, Ordering::Release);
            casts.remove(index);
        }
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
        let left = casts[index].is_outdated() && casts[index].shares == 0;
        let board = &self.cast.board;
        *board.step.lock() = IDLE_STEP;
        if board.is_asking() || board.is_closed() || left {
            // An open dialog goes away with those who wanted the answer, and nobody comes back to
            // what was replaced.
            self.cast.stop.store(true, Ordering::Release);
            casts.remove(index);
        }
        self.cast.wake.notify_one();
    }
}

/// The body of the thread. An error is what the board tells about the end. The dialog may only open
/// when the user `wished` for this. With `patience`, a portal that has gone gets time to come by itself, until
/// the user has clicked more often than that.
async fn serve(
    cast: &Arc<Cast>,
    choice: Choice,
    wished: bool,
    patience: Option<u32>,
) -> Result<()> {
    match share(cast, choice, wished, patience).await {
        // Nobody was asked, so this was not an answer. After the end of PipeWire, it and the desktop
        // may need another moment.
        Err(VideoError::System { detail, .. } | VideoError::NoAnswer(detail)) if !wished => {
            Err(VideoError::Interrupted(detail))
        }
        end => end,
    }
}

async fn share(
    cast: &Arc<Cast>,
    choice: Choice,
    wished: bool,
    patience: Option<u32>,
) -> Result<()> {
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
        prepared = async {
            if let Some(clicks) = patience {
                let _ = tokio::time::timeout(AWAY, is_back(clicks)).await;
            }
            Talk::prepare(choice, wished).await
        } => prepared,
    };
    let mut talk = prepared?;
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
        let (node, place, remote) = answer.map_err(|err| refused(err, choice))?;
        let line = remote.try_clone().map_err(failed)?;
        let mut lost = pin!(lost(line));
        let stream = tokio::select! {
            biased;
            () = cast.stopped() => return Ok(()),
            () = &mut lost => return Err(interrupted()),
            stream = open(remote, node, choice, Arc::clone(&cast.wake)) => stream?,
        };
        if wished {
            stopped(choice).store(false, Ordering::Release);
        }
        cast.board.asking.store(false, Ordering::Release);
        cast.board.listeners.wake();
        tracing::info!(?choice, node, "the desktop shares the screen");
        let end = show(cast, &stream, place, &mut talk.closed, lost).await;
        if let Err(err @ (VideoError::SourceGone | VideoError::Interrupted(_))) = &end {
            if matches!(err, VideoError::SourceGone) {
                // Before anybody can hear of it and start again.
                stopped(choice).store(true, Ordering::Release);
                nothing_chosen();
            }
            // Taking down the stream needs a moment, in which nobody may come back to it.
            cast.board.close(Some(err.clone()));
        }
        end
    };
    let end = shared.await;
    talk.close().await;
    end
}

/// The error for a call to the portal, which may only have taken too long.
fn call_failed(err: zbus::Error) -> VideoError {
    match is_slow(&err) {
        true => VideoError::NoAnswer(err.to_string()),
        false => failed(err),
    }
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
        ashpd::Error::Zbus(err) | ashpd::Error::Portal(PortalError::ZBus(err)) => call_failed(err),
        err => failed(err),
    }
}

async fn in_time<T>(work: impl Future<Output = T>) -> Result<T> {
    let done = tokio::time::timeout(PREPARE, work).await;
    let late = format!("nothing within {} seconds", PREPARE.as_secs());
    done.map_err(|_| VideoError::NoAnswer(late))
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

/// Puts pictures on the board until the session ends or nobody wants it any more. `place` is where the
/// desktop says that the shared monitor is.
async fn show(
    cast: &Arc<Cast>,
    stream: &Stream,
    place: Option<(i32, i32)>,
    closed: &mut Closed,
    mut lost: Pin<&mut impl Future<Output = ()>>,
) -> Result<()> {
    let copier = Copier::new();
    let mut due = Timestamp::now();
    let mut waiting = None;
    let mut size = None;
    // Used only while there is nothing better.
    let mut unfinished: Option<Unfinished> = None;
    // An empty picture that came meanwhile, and until when it is held back.
    let mut empty: Option<(Picture, Instant)> = None;
    let mut late = Some(Instant::now() + LATE);
    let mut hangs = pin!(hangs(stream));
    loop {
        if size.is_none() && late.is_some_and(|late| Instant::now() > late) {
            late = None;
            tracing::warn!("the desktop shares the screen, but no picture has come yet");
        }
        let rest = cast.rest();
        if rest == Some(Duration::ZERO) || cast.stop.load(Ordering::Acquire) {
            return Ok(());
        }
        let now = Timestamp::now();
        if now >= due {
            // While a buffer was missing, something newer may have come.
            waiting = stream.take().or(waiting);
            match waiting
                .as_ref()
                .map(|sample| copier.copy(sample, stream.turn()))
            {
                Some(Taken::Picture(picture)) => {
                    waiting = None;
                    // Something may be drawn in the unfinished one, while the portal says of an empty one
                    // that it is good, see there.
                    if unfinished.is_some() && picture.is_empty() {
                        if size.is_none() {
                            let until = empty.map_or(Instant::now() + EMPTY, |(_, until)| until);
                            empty = Some((picture, until));
                            continue;
                        }
                    } else {
                        (unfinished, empty) = (None, None);
                    }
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
                Some(Taken::Damaged) => {
                    let sample = waiting.take();
                    // Holding more than one could leave the desktop without buffers.
                    if size.is_none() && unfinished.as_ref().is_none_or(Unfinished::is_empty) {
                        unfinished = (sample.as_ref()).and_then(|s| Unfinished::of(s, place));
                    }
                    continue;
                }
                Some(Taken::Unreadable(err)) => return Err(err),
                None => {}
            }
        }
        if let Some(held) = &mut unfinished
            && Instant::now() >= held.next
            && let Some(picture) = held.look(&copier, stream.turn())
        {
            tracing::info!("no good picture has come, so one that was marked as damaged is used");
            (unfinished, empty) = (None, None);
            size = Some(picture.size);
            cast.board.show(picture);
        }
        // The screen may really be black.
        if let Some((picture, _)) = empty.take_if(|(_, until)| Instant::now() >= *until) {
            size = Some(picture.size);
            cast.board.show(picture);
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
        let first = late.filter(|_| size.is_none()).into_iter();
        let first = first.chain(unfinished.as_ref().map(|held| held.next));
        let first = first.chain(empty.as_ref().map(|(_, until)| *until));
        let first = first.map(|at| at.saturating_duration_since(Instant::now()));
        let next = rest.into_iter().chain(next).chain(first).min();
        tokio::select! {
            biased;
            () = &mut lost => return Err(interrupted()),
            () = &mut *closed => return Err(why_gone(lost).await),
            () = &mut hangs => {
                tracing::error!("GStreamer's plugin for PipeWire hangs, so this share is given up");
                return Err(VideoError::Interrupted("GStreamer's plugin for PipeWire hangs".into()));
            }
            () = cast.wake.notified() => {
                // A new rate counts from the last picture on.
                let step = *cast.board.step.lock();
                due = due.min(Timestamp::now() + step);
            }
            () = tokio::time::sleep(next.unwrap_or_default()), if next.is_some() => {}
        }
    }
}

/// Returns when the stream does not work any more although nobody has ended it.
async fn hangs(stream: &Stream) {
    loop {
        tokio::time::sleep(ASK).await;
        let mut answer = stream.ask();
        let mut waited = 0;
        // Second by second: after a standstill of the whole program the time alone would say "too long".
        while tokio::time::timeout(Duration::from_secs(1), &mut answer)
            .await
            .is_err()
        {
            waited += 1;
            if waited == ANSWER {
                return;
            }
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
    /// Everything up to [`Talk::answer`]. Where the desktop asks earlier than others, this waits for the
    /// user too.
    async fn prepare(choice: Choice, wished: bool) -> Result<Self> {
        let (portal, offer) = in_time(meet(choice)).await??;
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
        let select = |token: Option<&str>| select(&portal, options(token), choice, wished);
        let token = token(choice);
        let mut session = select(token.as_deref()).await?;
        for _ in 0..RETRIES {
            let Err(ashpd::Error::Response(ResponseError::Other)) = &session else {
                break;
            };
            tokio::time::sleep(RETRY).await;
            session = select(token.as_deref()).await?;
        }
        // A damaged token must not be an obstacle for ever. Nobody was asked yet.
        if let Err(ashpd::Error::Portal(PortalError::InvalidArgument(err))) = &session
            && token.is_some()
        {
            tracing::info!(err, "the portal does not take the kept permission");
            keep_token(choice, None);
            session = select(None).await?;
        }
        let (session, closed) = session.map_err(|err| refused(err, choice))?;
        let (handle, request) = in_time(request(&portal)).await?.map_err(failed)?;
        Ok(Self {
            portal,
            session,
            choice,
            request,
            handle,
            closed,
        })
    }

    /// Opens the dialog if the desktop needs one, and waits for the answer: the node, where on the desktop it
    /// is if that is known, and a connection to PipeWire that may see it.
    async fn answer(&mut self) -> Result<(u32, Option<(i32, i32)>, OwnedFd), ashpd::Error> {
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
        Ok((node, stream.position(), remote.await?))
    }

    /// Closes the dialog.
    async fn cancel(self) {
        let closing = say_goodbye(&self.request);
        if !matches!(tokio::time::timeout(CLOSE, closing).await, Ok(Ok(_))) {
            tracing::debug!("the dialog could not be closed by itself");
        }
        self.close().await;
    }

    async fn close(self) {
        end_session(&self.portal, &self.session).await;
    }
}

/// Returns when the portal runs, when the user has clicked since, or when there is no telling. Does not start
/// the portal.
async fn is_back(clicks: u32) -> zbus::Result<()> {
    let bus = connect().await?;
    let names = DBusProxy::new(&bus).await?;
    while CLICKS.load(Ordering::Acquire) == clicks
        && !names.name_has_owner(PORTAL.try_into()?).await?
    {
        tokio::time::sleep(AWAY_STEP).await;
    }
    Ok(())
}

/// The portal, if it can do this.
async fn meet(choice: Choice) -> Result<(Screencast, Offer)> {
    let bus = connect().await.map_err(call_failed)?;
    let mut offer = look(&bus).await.map_err(|err| {
        tracing::warn!(%err, "no portal");
        match is_slow(&err) {
            true => call_failed(err),
            false => VideoError::Missing("xdg-desktop-portal with its part for this desktop"),
        }
    })?;
    // Newer desktops want to know who asks. Older ones find out by themselves or do not know
    // this call, and none knows a program that is not installed.
    if let Ok(id) = APP_ID.parse()
        && let Err(err) = ashpd::register_host_app_with_connection(bus.clone(), id).await
    {
        tracing::debug!(%err, "the portal does not register this program");
    }
    let portal = Screencast::with_connection(bus).await.map_err(failed)?;
    if offer.is_empty() {
        offer = match woken(&portal).await.map_err(|err| refused(err, choice)) {
            Ok(offer) => offer,
            Err(late @ VideoError::NoAnswer(_)) => return Err(late),
            Err(err) => {
                tracing::info!(%err, "the desktop's part of the portal does not start");
                offer
            }
        };
    }
    match offer.has(choice) {
        true => Ok((portal, offer)),
        false if offer.is_empty() => Err(VideoError::Asleep),
        false => Err(VideoError::CaptureUnsupported),
    }
}

/// The portal offers nothing while the desktop's part of it does not run, as after a crash. A session
/// starts that part.
async fn woken(portal: &Screencast) -> Result<Offer, ashpd::Error> {
    let session = portal.create_session(Default::default()).await?;
    let until = Instant::now() + WAKE_UP;
    let mut offer = look(portal.connection()).await?;
    while offer.is_empty() && Instant::now() < until {
        tokio::time::sleep(Duration::from_millis(100)).await;
        offer = look(portal.connection()).await?;
    }
    end_session(portal, &session).await;
    Ok(offer)
}

/// A new session that knows what is wanted. Most desktops open no dialog yet; those with wlroots do it
/// here and not in "Start", so the answer may take as long as the user does. What ends with the session is
/// watched from here on, as an answer never comes from a portal that has gone.
async fn select(
    portal: &Screencast,
    options: SelectSourcesOptions,
    choice: Choice,
    wished: bool,
) -> Result<Result<(Rc<Session<Screencast>>, Closed), ashpd::Error>> {
    let session = match in_time(portal.create_session(Default::default())).await? {
        Ok(session) => Rc::new(session),
        Err(err) => return Ok(Err(err)),
    };
    let closed = in_time(watch(portal, Rc::clone(&session))).await?;
    let mut closed = closed.map_err(failed)?;
    let asked = Instant::now();
    let selecting = async { portal.select_sources(&session, options).await?.response() };
    let selected = tokio::select! {
        biased;
        selected = selecting => selected,
        () = &mut closed => return Err(failed("the desktop has closed the session")),
        () = tokio::time::sleep(UNASKED), if !wished => {
            tracing::info!(?choice, "the desktop asks what to share, but nobody has started it");
            keep_token(choice, None);
            end_session(portal, &session).await;
            return Err(VideoError::NeedsDialog);
        }
    };
    let Err(err) = selected else {
        return Ok(Ok((session, closed)));
    };
    end_session(portal, &session).await;
    if matches!(err, ashpd::Error::Response(ResponseError::Cancelled)) && asked.elapsed() < AT_ONCE
    {
        // The portal for wlroots runs a program for this and does not say when there is none.
        tracing::warn!("the desktop asked nobody what to share");
        return Err(VideoError::Missing(
            "a program to choose the screen with, such as slurp,",
        ));
    }
    Ok(Err(err))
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

async fn end_session(portal: &Screencast, session: &Session<Screencast>) {
    let closing = async {
        // `Session::close` would start a portal that has gone, and the session does not tell its path.
        let path = to_bytes(Context::new_dbus(LE, 0), session)?;
        let (path, _) = path.deserialize::<ObjectPath<'_>>()?;
        let bus = portal.connection();
        let session = Proxy::new(bus, PORTAL, path, "org.freedesktop.portal.Session").await?;
        say_goodbye(&session).await
    };
    // Fails when the desktop has closed it.
    let _ = tokio::time::timeout(CLOSE, closing).await;
}

/// Closes a session or a dialog. When the desktop ends, the portal may have gone, and starting it again
/// for this would be in the way of that end.
async fn say_goodbye(to: &Proxy<'_>) -> zbus::Result<()> {
    let flags = MethodFlags::NoAutoStart.into();
    let closed = to.call_with_flags::<_, _, ()>("Close", flags, &()).await;
    closed.map(drop)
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
