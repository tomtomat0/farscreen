//! The engine's control thread. It opens, changes, stops and drops every object of video, rtc and
//! codec, because some of them take seconds to end and none of that may hold the core thread.

use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use farscreen_core::{
    PipelineChange, PipelineEvent, PipelineSpec, PlayerAction, PlayerStatus, RtcLink, Shown,
};
use farscreen_model::{ErrorCode, FarscreenError, RtcSignal, SessionStats};
use parking_lot::Mutex;
use tokio::sync::{mpsc, oneshot};

/// Names a pipeline for the life of the engine.
pub(crate) type Id = u64;

/// How often the control thread looks at its pipelines without being asked.
const TICK: Duration = Duration::from_millis(500);
/// What standby leaves for closing the encoders of stopped pipelines. Windows gives about two
/// seconds, and the shell waits 1.8 s for all of it.
const RELEASE: Duration = Duration::from_millis(1200);
/// Bound receiver messages waiting for a stalled control thread independently of lifecycle work.
const MAX_PENDING_SIGNALS: usize = 64;

/// What a pipeline tells the core thread: the `Send` form of [`PipelineEvent`].
#[derive(Debug)]
pub(crate) enum Note {
    Running {
        width: u32,
        height: u32,
        sound: bool,
    },
    Signal(RtcSignal),
    Link(RtcLink),
    Stats(SessionStats),
    Player(PlayerStatus),
    /// Only from the desktop's dialog on Linux.
    #[cfg_attr(windows, expect(dead_code))]
    Shows(Shown),
    Stopped(Option<FarscreenError>),
}

impl Note {
    pub(crate) fn into_event(self) -> PipelineEvent {
        match self {
            Self::Running {
                width,
                height,
                sound,
            } => PipelineEvent::Running {
                width,
                height,
                sound,
            },
            Self::Signal(signal) => PipelineEvent::Signal(signal),
            Self::Link(link) => PipelineEvent::Link(link),
            Self::Stats(stats) => PipelineEvent::Stats(stats),
            Self::Player(status) => PipelineEvent::Player(status),
            Self::Shows(shown) => PipelineEvent::Shows(shown),
            Self::Stopped(error) => PipelineEvent::Stopped(error.map(Rc::new)),
        }
    }
}

/// Bounded notifications to the core thread, with space reserved for lifecycle transitions.
#[derive(Clone, Debug)]
pub(crate) struct Notes(Arc<Mutex<NoteOut>>);

#[derive(Debug)]
struct NoteOut {
    send: mpsc::Sender<Note>,
    first_running: Option<mpsc::OwnedPermit<Note>>,
    stopped: Option<mpsc::OwnedPermit<Note>>,
}

impl Notes {
    pub(crate) fn new() -> (Self, mpsc::Receiver<Note>) {
        let (send, received) = mpsc::channel(1024);
        let out = NoteOut {
            first_running: send.clone().try_reserve_owned().ok(),
            stopped: send.clone().try_reserve_owned().ok(),
            send,
        };
        (Self(Arc::new(Mutex::new(out))), received)
    }

    fn is_closed(&self) -> bool {
        self.0.lock().send.is_closed()
    }

    pub(crate) fn send(&self, note: Note) {
        let mut out = self.0.lock();
        if out.stopped.is_none() {
            return;
        }
        if matches!(note, Note::Stopped(_)) {
            if let Some(slot) = out.stopped.take() {
                slot.send(note);
            }
        } else if matches!(note, Note::Running { .. })
            && let Some(slot) = out.first_running.take()
        {
            slot.send(note);
        } else {
            let _ = out.send.try_send(note);
        }
    }
}

/// A change to one pipeline.
#[derive(Debug)]
pub(crate) enum Command {
    Update(PipelineChange),
    Paused(bool),
    KeyFrame,
    Signal(RtcSignal, SignalSlot),
    Player(PlayerAction),
}

/// Work for the control thread that comes from a media thread.
pub(crate) type Job<B> = Box<dyn FnOnce(&mut B) + Send>;

pub(crate) enum Msg<B> {
    Open {
        id: Id,
        spec: PipelineSpec,
        notes: Notes,
    },
    Command(Id, Command),
    Close {
        id: Id,
        done: Option<oneshot::Sender<()>>,
    },
    StopAll {
        done: oneshot::Sender<()>,
    },
    AllowStart,
    Previews {
        generation: u64,
        sources: Vec<String>,
        every: Duration,
        max_width: u32,
    },
    Job(Job<B>),
    End,
}

/// Hands messages to the control thread from any thread, without waiting.
pub(crate) struct Post<B>(Sender<Msg<B>>, Arc<AtomicUsize>);

impl<B> Clone for Post<B> {
    fn clone(&self) -> Self {
        Self(self.0.clone(), self.1.clone())
    }
}

impl<B: 'static> Post<B> {
    /// False when the control thread has ended.
    pub(crate) fn send(&self, msg: Msg<B>) -> bool {
        self.0.send(msg).is_ok()
    }

    pub(crate) fn job(&self, job: impl FnOnce(&mut B) + Send + 'static) {
        self.send(Msg::Job(Box::new(job)));
    }

    /// Validates receiver data before it can consume space in the mailbox.
    pub(crate) fn signal(&self, id: Id, signal: RtcSignal) {
        if !signal_fits(&signal) {
            return;
        }
        if self
            .1
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                (count < MAX_PENDING_SIGNALS).then_some(count + 1)
            })
            .is_ok()
        {
            let slot = SignalSlot(self.1.clone());
            self.send(Msg::Command(id, Command::Signal(signal, slot)));
        }
    }
}

fn signal_fits(signal: &RtcSignal) -> bool {
    match signal {
        RtcSignal::Offer { sdp } | RtcSignal::Answer { sdp } => sdp.len() <= 200_000,
        RtcSignal::Candidate {
            candidate,
            sdp_mid,
            sdp_m_line_index,
        } => {
            candidate.len() <= 2048
                && sdp_mid.as_ref().is_none_or(|mid| mid.len() <= 64)
                && sdp_m_line_index.is_none_or(|index| index <= 64)
        }
        RtcSignal::EndOfCandidates => true,
    }
}

/// Counts an inbound signal until the backend finishes handling it.
#[derive(Debug)]
pub(crate) struct SignalSlot(Arc<AtomicUsize>);

impl Drop for SignalSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// What the control thread does with pipelines. The real one uses video, rtc and codec; tests
/// use a fake that only records.
pub(crate) trait Backend: 'static {
    /// Starts a pipeline. It reports `Running`, or `Stopped` with the reason, through `notes`
    /// once it knows.
    fn open(&mut self, id: Id, spec: PipelineSpec, notes: Notes);
    fn command(&mut self, id: Id, command: Command);
    /// Ends a pipeline and returns its notes if it was still there.
    fn close(&mut self, id: Id) -> Option<Notes>;
    fn ids(&self) -> Vec<Id>;
    /// Releases the active captures and encoders for standby, within one budget.
    fn suspend(&mut self, wait: Duration);
    /// For standby: closes what stopped pipelines left behind, waiting up to `wait`.
    fn release(&mut self, wait: Duration);
    /// Called about every half second.
    fn tick(&mut self, now: Instant);
    /// A JPEG of a running capture of `source`, unless it still shows picture `known`.
    fn snapshot(
        &mut self,
        source: &str,
        max_width: u32,
        known: Option<u64>,
    ) -> Option<(Bytes, u64)>;
}

/// Starts the thread. `make` builds the backend on it.
pub(crate) fn start<B: Backend>(
    make: impl FnOnce(Post<B>) -> B + Send + 'static,
    previews: mpsc::Sender<Preview>,
) -> std::io::Result<Post<B>> {
    let (send, inbox) = crossbeam_channel::unbounded();
    let post = Post(send, Arc::default());
    let own = post.clone();
    std::thread::Builder::new()
        .name("farscreen-engine".into())
        .spawn(move || {
            let backend = catch_unwind(AssertUnwindSafe(|| make(own)));
            match backend {
                Ok(backend) => run(backend, &inbox, &previews),
                Err(_) => tracing::error!("the engine could not start"),
            }
        })?;
    Ok(post)
}

/// The previews to keep up to date.
#[derive(Default)]
struct Previews {
    generation: u64,
    sources: Vec<String>,
    every: Duration,
    max_width: u32,
    due: Option<Instant>,
    /// The picture each preview shows, so that a still screen costs nothing.
    known: HashMap<String, u64>,
}

type Preview = (u64, String, Bytes);

impl Previews {
    fn run<B: Backend>(&mut self, backend: &mut B, now: Instant, out: &mpsc::Sender<Preview>) {
        if self.sources.is_empty() || self.due.is_some_and(|due| now < due) {
            return;
        }
        self.due = now.checked_add(self.every.max(TICK));
        for source in &self.sources {
            let known = self.known.get(source).copied();
            let shot = guarded("a preview", || {
                backend.snapshot(source, self.max_width, known)
            });
            if let Some(Some((jpeg, picture))) = shot
                && out
                    .try_send((self.generation, source.clone(), jpeg))
                    .is_ok()
            {
                self.known.insert(source.clone(), picture);
            }
        }
    }
}

fn run<B: Backend>(mut backend: B, inbox: &Receiver<Msg<B>>, previews: &mpsc::Sender<Preview>) {
    let mut refusing = false;
    let mut shots = Previews::default();
    let mut next_tick = Instant::now() + TICK;
    loop {
        match inbox.recv_deadline(next_tick) {
            Ok(Msg::End) | Err(RecvTimeoutError::Disconnected) => break,
            Ok(msg) => {
                let refusing = &mut refusing;
                let shots = &mut shots;
                guarded("the engine", || handle(&mut backend, msg, refusing, shots));
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
        let now = Instant::now();
        if now >= next_tick {
            next_tick = now + TICK;
            guarded("the engine's tick", || backend.tick(now));
            shots.run(&mut backend, now, previews);
        }
    }
    let ids = backend.ids();
    for id in ids {
        guarded("closing a pipeline", || close(&mut backend, id));
    }
    guarded("the engine's end", || drop(backend));
}

fn handle<B: Backend>(backend: &mut B, msg: Msg<B>, refusing: &mut bool, shots: &mut Previews) {
    match msg {
        Msg::Open { notes, .. } if *refusing => notes.send(Note::Stopped(Some(refused()))),
        Msg::Open { notes, .. } if notes.is_closed() => {}
        Msg::Open { id, spec, notes } => {
            let reply = notes.clone();
            if guarded("opening a pipeline", || backend.open(id, spec, notes)).is_none() {
                guarded("closing a failed pipeline", || backend.close(id));
                reply.send(Note::Stopped(Some(FarscreenError::new(
                    ErrorCode::Internal,
                    "The capture engine stopped unexpectedly. Start sending again.",
                ))));
            }
        }
        Msg::Command(id, command) => backend.command(id, command),
        Msg::Close { id, done } => {
            close(backend, id);
            if let Some(done) = done {
                let _ = done.send(());
            }
        }
        Msg::StopAll { done } => {
            *refusing = true;
            let deadline = Instant::now() + RELEASE;
            guarded("suspending the engine", || backend.suspend(RELEASE));
            for id in backend.ids() {
                guarded("closing a pipeline for standby", || close(backend, id));
            }
            backend.release(deadline.saturating_duration_since(Instant::now()));
            let _ = done.send(());
        }
        Msg::AllowStart => *refusing = false,
        Msg::Previews {
            generation,
            sources,
            every,
            max_width,
        } => {
            *shots = Previews {
                generation,
                sources,
                every,
                max_width,
                ..Previews::default()
            };
        }
        Msg::Job(job) => job(backend),
        Msg::End => {}
    }
}

fn close<B: Backend>(backend: &mut B, id: Id) {
    if let Some(notes) = backend.close(id) {
        notes.send(Note::Stopped(None));
    }
}

pub(crate) fn refused() -> FarscreenError {
    FarscreenError::new(
        ErrorCode::Cancelled,
        "Nothing can be started while the computer goes to sleep or Farscreen ends.",
    )
}

/// Keeps the same start error whether the control thread or the caller reaches the deadline.
pub(crate) fn start_timed_out() -> FarscreenError {
    FarscreenError::new(
        ErrorCode::Internal,
        "The capture did not start in time. Try again.",
    )
}

/// Runs foreign code of the control thread so that a panic ends only that step.
fn guarded<T>(what: &str, work: impl FnOnce() -> T) -> Option<T> {
    match catch_unwind(AssertUnwindSafe(work)) {
        Ok(value) => Some(value),
        Err(panic) => {
            let text = panic
                .downcast_ref::<&str>()
                .map(|s| (*s).to_owned())
                .or_else(|| panic.downcast_ref::<String>().cloned())
                .unwrap_or_default();
            tracing::error!("{what} broke: {text}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_notes_are_bounded_and_keep_the_terminal_event() {
        let (notes, mut received) = Notes::new();
        for _ in 0..1100 {
            notes.send(Note::Signal(RtcSignal::EndOfCandidates));
        }
        notes.send(Note::Stopped(None));
        let mut count = 0;
        let mut stopped = false;
        while let Ok(note) = received.try_recv() {
            count += 1;
            if matches!(note, Note::Stopped(None)) {
                stopped = true;
                break;
            }
        }
        assert!(count <= 1024, "{count} queued notes");
        assert!(stopped);
        assert!(matches!(
            received.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }
}
