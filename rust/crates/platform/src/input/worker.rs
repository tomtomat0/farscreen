//! The input thread: sends actions in order (`SendInput` on Windows, XTEST or a portal on Linux), merges pointer motion and lets go
//! of buttons that a vanished remote left pressed.

use super::SENDER;
use super::map::{Action, MAX_MOVE, MAX_WHEEL, Step, steps};
use farscreen_model::{PointerAction, PointerButton};
use std::borrow::Cow;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

/// Texts for the user.
pub(crate) type Reports = tokio::sync::mpsc::Sender<Cow<'static, str>>;

/// Hands steps to the system.
pub(crate) trait Sink: Send + Sync {
    /// Returns how many were delivered.
    fn send(&self, steps: &[Step]) -> usize;
    /// Where to say what the user should know besides that.
    fn report_to(&self, _: Reports) {}
    /// Remote input was switched on. Says so when it cannot work here. Called on the core thread.
    fn check(&self) {}
    /// What the user reads when some were not.
    fn blocked(&self) -> &'static str {
        super::BLOCKED
    }
    /// The input thread is about to be stopped, so a long text ends here. Called on the core thread.
    fn interrupt(&self) {}
    /// The input thread ends, because nothing came for a while or because of `close`.
    fn rest(&self) {}
    /// Remote input was switched off or the program ends. Called on the input thread, or on the
    /// core thread when there is none: must not wait.
    fn close(&self) {}
}

pub(crate) enum Msg {
    Act(Action),
    Stop,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct ThreadTiming {
    /// Motion is merged and sent at most this often.
    pub flush: Duration,
    /// Buttons still down after this long without input are let go.
    pub hold_release: Duration,
}

const BUTTONS: [PointerButton; 3] = [
    PointerButton::Left,
    PointerButton::Right,
    PointerButton::Middle,
];

#[derive(Default)]
struct Pending {
    dx: i32,
    dy: i32,
    v: i32,
    h: i32,
}

struct Worker {
    sink: Arc<dyn Sink>,
    blocked: Reports,
    pending: Pending,
    held: [bool; 3],
}

/// Runs until `Stop` or until the sender is gone, then lets go of held buttons. `off` says whether
/// the sink is closed as well.
pub(crate) fn run(
    inbox: Receiver<Msg>,
    sink: Arc<dyn Sink>,
    timing: ThreadTiming,
    blocked: Reports,
    off: &AtomicBool,
) {
    let mut w = Worker {
        sink,
        blocked,
        pending: Pending::default(),
        held: [false; 3],
    };
    // The system keeps a pressed button down until it hears otherwise, also after a panic here.
    let served = std::panic::catch_unwind(AssertUnwindSafe(|| serve(&mut w, &inbox, timing, off)));
    if served.is_err() {
        tracing::error!("the input thread broke; letting go of held buttons");
    }
    w.release_held();
    w.sink.rest();
    if off.load(Ordering::Acquire) {
        w.sink.close();
    }
}

/// Sends what comes in until `Stop` or until the sender is gone.
fn serve(w: &mut Worker, inbox: &Receiver<Msg>, timing: ThreadTiming, off: &AtomicBool) {
    let mut flush_at: Option<Instant> = None;
    let mut last = Instant::now();
    loop {
        let now = Instant::now();
        let wait = match flush_at {
            Some(at) => at.saturating_duration_since(now),
            None if w.held.contains(&true) => {
                (last + timing.hold_release).saturating_duration_since(now)
            }
            None => Duration::from_secs(3600),
        };
        match inbox.recv_timeout(wait) {
            // Typing takes a while on X11. What waits behind it must not come out after the end.
            Ok(Msg::Act(_)) if cfg!(target_os = "linux") && off.load(Ordering::Acquire) => break,
            Ok(Msg::Act(action)) => {
                last = Instant::now();
                match action {
                    Action::Move { dx, dy } => {
                        w.pending.dx = (w.pending.dx + dx).clamp(-MAX_MOVE, MAX_MOVE);
                        w.pending.dy = (w.pending.dy + dy).clamp(-MAX_MOVE, MAX_MOVE);
                        flush_at.get_or_insert(last + timing.flush);
                    }
                    Action::Wheel { v, h } => {
                        w.pending.v = (w.pending.v + v).clamp(-MAX_WHEEL, MAX_WHEEL);
                        w.pending.h = (w.pending.h + h).clamp(-MAX_WHEEL, MAX_WHEEL);
                        flush_at.get_or_insert(last + timing.flush);
                    }
                    other => {
                        // Pending motion first, so a click lands where the pointer is.
                        w.flush();
                        flush_at = None;
                        w.note_buttons(&other);
                        w.deliver(&other);
                    }
                }
            }
            Ok(Msg::Stop) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {
                let now = Instant::now();
                if flush_at.is_some_and(|at| at <= now) {
                    w.flush();
                    flush_at = None;
                }
                // A remote that vanished mid-drag must not leave a button pressed.
                if now >= last + timing.hold_release {
                    w.release_held();
                }
            }
        }
    }
}

impl Worker {
    fn flush(&mut self) {
        let p = std::mem::take(&mut self.pending);
        if p.dx != 0 || p.dy != 0 {
            self.deliver(&Action::Move { dx: p.dx, dy: p.dy });
        }
        if p.v != 0 || p.h != 0 {
            self.deliver(&Action::Wheel { v: p.v, h: p.h });
        }
    }

    fn note_buttons(&mut self, action: &Action) {
        if let Action::Button(button, act) = action {
            let i = BUTTONS.iter().position(|b| b == button).unwrap_or(0);
            self.held[i] = *act == PointerAction::Down;
        }
    }

    fn release_held(&mut self) {
        for (i, button) in BUTTONS.iter().enumerate() {
            if std::mem::take(&mut self.held[i]) {
                self.deliver(&Action::Button(*button, PointerAction::Up));
            }
        }
    }

    fn deliver(&self, action: &Action) {
        let steps = steps(action);
        if steps.is_empty() {
            return;
        }
        let sent = self.sink.send(&steps);
        if sent < steps.len() {
            tracing::debug!("{SENDER} delivered {sent} of {}", steps.len());
            // Full means that reports are already waiting.
            let _ = self.blocked.try_send(self.sink.blocked().into());
        }
    }
}
