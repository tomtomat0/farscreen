//! Pointer and keyboard input for the phone remote. The core thread turns commands into actions,
//! limits their rate and keeps the input thread alive while it is used; the thread sends them.

#[cfg(target_os = "linux")]
pub(crate) mod linux;
pub(crate) mod map;
#[cfg(windows)]
pub(crate) mod send;
pub(crate) mod worker;

use farscreen_core::{Lease, Notices, Task, spawn_scoped};
use farscreen_model::{Command, NoticeLevel};
use map::{Action, PointerAccel, WheelAccumulator, discrete_action};
use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError, sync_channel};
use std::time::Duration;
use tokio::time::Instant;
use worker::{Msg, Reports, Sink, ThreadTiming};

/// Actions waiting for the thread. Motion beyond that is dropped: the thread is behind.
const QUEUE: usize = 256;
/// The same notice about ignored input comes at most this often. On Linux it says what to do or which
/// text was lost, so it is there each time: one that is still shown stays for longer.
const BLOCKED_EVERY: Duration = Duration::from_secs(if cfg!(windows) { 300 } else { 1 });
/// Reports that wait for their notice. One text can have several.
const REPORTS: usize = 8;
#[cfg(windows)]
pub(crate) const BLOCKED: &str = "Windows ignored input from the remote for the window in front. Programs running as administrator do not accept remote input.";
#[cfg(target_os = "linux")]
pub(crate) const BLOCKED: &str = "This computer did not take input from the remote.";
/// How long the end of the program waits for the input thread, which may have to put the keyboard
/// back in order.
#[cfg(target_os = "linux")]
const THREAD_END: Duration = Duration::from_millis(450);
/// Who delivers the steps, for the log.
#[cfg(windows)]
const SENDER: &str = "SendInput";
#[cfg(target_os = "linux")]
const SENDER: &str = "the desktop";

#[derive(Debug, Clone, Copy)]
pub(crate) struct InputTiming {
    pub thread: ThreadTiming,
    /// The thread ends after this long without input.
    pub idle: Duration,
    /// Clicks, keys and texts per second; bursts up to the same number.
    pub per_second: f64,
}

impl Default for InputTiming {
    fn default() -> Self {
        Self {
            thread: ThreadTiming {
                flush: Duration::from_millis(8),
                hold_release: Duration::from_secs(30),
            },
            idle: Duration::from_secs(60),
            per_second: 40.0,
        }
    }
}

struct Running {
    mailbox: SyncSender<Msg>,
    /// Set when the sink is to be closed with the thread.
    off: Arc<AtomicBool>,
    /// Closed when the thread has ended.
    #[cfg(target_os = "linux")]
    ended: tokio::sync::oneshot::Receiver<()>,
    _idle: Lease,
}

type Shown = Rc<RefCell<Vec<(Cow<'static, str>, Instant)>>>;

pub(crate) struct Input {
    me: Weak<Self>,
    sink: Arc<dyn Sink>,
    timing: InputTiming,
    running: RefCell<Option<Running>>,
    accel: RefCell<PointerAccel>,
    wheel: RefCell<WheelAccumulator>,
    /// Tokens of the rate limit and when they were counted.
    tokens: Cell<(f64, Instant)>,
    last: Cell<Instant>,
    blocked: Reports,
    /// What was said about ignored input, and when.
    shown: Shown,
    _reports: Lease,
    closed: Cell<bool>,
}

impl Input {
    pub fn new(sink: Arc<dyn Sink>, timing: InputTiming, notices: Rc<Notices>) -> Rc<Self> {
        let (blocked, mut reports) = tokio::sync::mpsc::channel::<Cow<'static, str>>(REPORTS);
        sink.report_to(blocked.clone());
        let shown = Shown::default();
        let reports = spawn_scoped("input reports", {
            let shown = shown.clone();
            async move {
                while let Some(text) = reports.recv().await {
                    let mut shown = shown.borrow_mut();
                    shown.retain(|(_, at)| at.elapsed() < BLOCKED_EVERY);
                    if !shown.iter().any(|(known, _)| *known == text) {
                        notices.add(NoticeLevel::Info, text.clone(), None);
                        shown.push((text, Instant::now()));
                    }
                }
                Ok(())
            }
        });
        Rc::new_cyclic(|me| Self {
            me: me.clone(),
            sink,
            timing,
            running: RefCell::new(None),
            accel: RefCell::default(),
            wheel: RefCell::default(),
            tokens: Cell::new((timing.per_second, Instant::now())),
            last: Cell::new(Instant::now()),
            blocked,
            shown,
            _reports: reports,
            closed: Cell::new(false),
        })
    }

    /// One `input.*` command. Never fails; what cannot be sent is dropped.
    pub fn handle(&self, command: &Command) {
        if self.closed.get() {
            return;
        }
        self.last.set(Instant::now());
        let action = match command {
            Command::InputPointerMove { dx, dy } => {
                let (dx, dy) = self.accel.borrow_mut().apply(*dx, *dy);
                (dx != 0 || dy != 0).then_some(Action::Move { dx, dy })
            }
            Command::InputScroll { dx, dy } => {
                let (v, h) = self.wheel.borrow_mut().apply(*dx, *dy);
                (v != 0 || h != 0).then_some(Action::Wheel { v, h })
            }
            other => match discrete_action(other) {
                Some(action) if self.take_token() => Some(action),
                Some(_) => {
                    tracing::debug!("input rate limit reached; event dropped");
                    None
                }
                None => None,
            },
        };
        if let Some(action) = action {
            self.send(Msg::Act(action));
        }
    }

    /// Ends the thread after letting go of held buttons, and closes the sink. The next input
    /// starts both again.
    pub fn stop(&self) {
        // Who switches it on again starts anew.
        if cfg!(target_os = "linux") {
            self.shown.borrow_mut().clear();
        }
        drop(self.end(true));
    }

    /// The user has switched remote input on.
    pub fn switched_on(&self) {
        self.sink.check();
    }

    /// Returns the thread that was told to end.
    fn end(&self, off: bool) -> Option<Running> {
        let running = self.running.borrow_mut().take();
        if let Some(running) = &running {
            running.off.store(off, Ordering::Release);
            if off {
                self.sink.interrupt();
            }
            // When the queue is full, dropping the sender ends the thread after it.
            let _ = running.mailbox.try_send(Msg::Stop);
        } else if off {
            self.sink.close();
        }
        *self.accel.borrow_mut() = PointerAccel::default();
        *self.wheel.borrow_mut() = WheelAccumulator::default();
        running
    }

    /// For shutdown: stops at once and takes no more input. The task waits until everything is as
    /// it was, on X11 also the keyboard, which would otherwise stay changed after the program.
    pub fn close(&self) -> Task<()> {
        self.closed.set(true);
        let running = self.end(true);
        #[cfg(target_os = "linux")]
        if let Some(Running { mailbox, ended, .. }) = running {
            drop(mailbox);
            return Box::pin(async move {
                if tokio::time::timeout(THREAD_END, ended).await.is_err() {
                    tracing::warn!("the input thread did not end in time");
                }
            });
        }
        #[cfg(windows)]
        drop(running);
        Box::pin(std::future::ready(()))
    }

    /// Whether the input thread runs.
    #[cfg(test)]
    pub fn is_running(&self) -> bool {
        self.running.borrow().is_some()
    }

    fn take_token(&self) -> bool {
        let (tokens, at) = self.tokens.get();
        let now = Instant::now();
        let rate = self.timing.per_second;
        let tokens = (tokens + now.duration_since(at).as_secs_f64() * rate).min(rate);
        if tokens < 1.0 {
            self.tokens.set((tokens, now));
            return false;
        }
        self.tokens.set((tokens - 1.0, now));
        true
    }

    fn send(&self, msg: Msg) {
        let mailbox = self.running.borrow().as_ref().map(|r| r.mailbox.clone());
        let msg = match mailbox {
            Some(mailbox) => match mailbox.try_send(msg) {
                Ok(()) => return,
                Err(TrySendError::Full(_)) => {
                    tracing::debug!("input thread is behind; event dropped");
                    return;
                }
                // The thread ended (a panic): start another one.
                Err(TrySendError::Disconnected(msg)) => msg,
            },
            None => msg,
        };
        self.running.borrow_mut().take();
        let Some(mailbox) = self.start() else { return };
        let _ = mailbox.try_send(msg);
    }

    fn start(&self) -> Option<SyncSender<Msg>> {
        let (mailbox, inbox) = sync_channel(QUEUE);
        let (sink, timing, blocked) = (self.sink.clone(), self.timing.thread, self.blocked.clone());
        let off = Arc::new(AtomicBool::new(false));
        #[cfg(target_os = "linux")]
        let (ends, ended) = tokio::sync::oneshot::channel::<()>();
        let spawned = std::thread::Builder::new()
            .name("farscreen-input".into())
            .spawn({
                let off = off.clone();
                move || {
                    worker::run(inbox, sink, timing, blocked, &off);
                    #[cfg(target_os = "linux")]
                    drop(ends);
                }
            });
        if let Err(e) = spawned {
            tracing::warn!("could not start the input thread: {e}");
            return None;
        }
        let idle = spawn_scoped("input idle", {
            let (me, idle) = (self.me.clone(), self.timing.idle);
            async move {
                loop {
                    let Some(due) = me.upgrade().map(|me| me.last.get() + idle) else {
                        return Ok(());
                    };
                    tokio::time::sleep_until(due).await;
                    let Some(me) = me.upgrade() else {
                        return Ok(());
                    };
                    if me.last.get() + idle <= Instant::now() {
                        tracing::debug!("input thread idle; ending it");
                        drop(me.end(false));
                        return Ok(());
                    }
                }
            }
        });
        *self.running.borrow_mut() = Some(Running {
            mailbox: mailbox.clone(),
            off,
            #[cfg(target_os = "linux")]
            ended,
            _idle: idle,
        });
        Some(mailbox)
    }
}
