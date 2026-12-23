//! Thumbnails of screens and windows as JPEG. Asking for one can take for ever, on Windows with a
//! window that hangs, so the work runs on a thread that is given up after two seconds; another one
//! takes over and leaves that window out.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::Duration;

use bytes::Bytes;
use crossbeam_channel::{Receiver, Sender, TrySendError};
use farscreen_video::sources::SourceInfo;
use tokio::sync::oneshot;

#[cfg(target_os = "linux")]
pub use linux::grab;
#[cfg(windows)]
pub use windows::grab;

/// Makes the JPEG of one source, or None when it shows nothing now.
pub type Grab = Arc<dyn Fn(&SourceInfo) -> Option<Bytes> + Send + Sync>;

/// Thumbnails fit into this box, as in the Electron version. On Linux video sees to that.
#[cfg(any(windows, test))]
pub(crate) const BOX: (u32, u32) = (320, 200);
/// A thumbnail that takes longer belongs to a window that hangs.
pub(crate) const LIMIT: Duration = Duration::from_secs(2);
/// Threads that may be stuck at once. Beyond that no source is asked until one
/// of them comes back.
pub(crate) const MAX_LOST: i32 = 3;
/// A thread without work ends after this.
const IDLE: Duration = Duration::from_secs(10);

struct Job {
    source: SourceInfo,
    answer: oneshot::Sender<Option<Bytes>>,
    finished_or_abandoned: Arc<AtomicBool>,
}

/// The thumbnail thread, seen from the core thread.
pub(crate) struct Thumbnailer {
    grab: Grab,
    worker: RefCell<Option<Sender<Job>>>,
    /// Threads given up and not yet back.
    lost: Arc<AtomicI32>,
    /// Windows that hung and have not answered since. They keep their last thumbnail.
    hung: RefCell<HashSet<String>>,
    /// Windows whose given-up thread got its answer at last: asked again from the next pass.
    answered: (Sender<String>, Receiver<String>),
}

impl Thumbnailer {
    pub(crate) fn new(grab: Grab) -> Self {
        Self {
            grab,
            worker: RefCell::new(None),
            lost: Arc::default(),
            hung: RefCell::default(),
            answered: crossbeam_channel::unbounded(),
        }
    }

    /// Threads given up so far.
    #[cfg(test)]
    pub(crate) fn lost(&self) -> i32 {
        self.lost.load(Ordering::Relaxed)
    }

    /// Forgets windows that are gone now, and those that hung but answered since.
    pub(crate) fn keep_only(&self, ids: &HashSet<&str>) {
        let mut hung = self.hung.borrow_mut();
        for id in self.answered.1.try_iter() {
            hung.remove(&id);
        }
        hung.retain(|id| ids.contains(id.as_str()));
        #[cfg(target_os = "linux")]
        linux::keep_only(ids);
    }

    /// The thumbnail of `source`, or None when it cannot be had now.
    pub(crate) async fn take(&self, source: &SourceInfo) -> Option<Bytes> {
        if self.lost.load(Ordering::Relaxed) >= MAX_LOST || self.hung.borrow().contains(&source.id)
        {
            return None;
        }
        let (answer, answered) = oneshot::channel();
        let finished_or_abandoned = Arc::new(AtomicBool::new(false));
        self.send(Job {
            source: source.clone(),
            answer,
            finished_or_abandoned: finished_or_abandoned.clone(),
        })?;
        match tokio::time::timeout(LIMIT, answered).await {
            Ok(answer) => answer.ok().flatten(),
            Err(_) => {
                let lost = self.lost.fetch_add(1, Ordering::Relaxed) + 1;
                if finished_or_abandoned.swap(true, Ordering::AcqRel) {
                    // The worker returned right as the timeout fired.
                    self.lost.fetch_sub(1, Ordering::Relaxed);
                } else {
                    self.worker.borrow_mut().take();
                    self.hung.borrow_mut().insert(source.id.clone());
                    tracing::warn!(lost, "a source did not answer for its thumbnail");
                }
                None
            }
        }
    }

    fn send(&self, mut job: Job) -> Option<()> {
        for _ in 0..2 {
            let worker = self.worker.borrow().clone();
            let worker = match worker {
                Some(worker) => worker,
                None => {
                    let worker = self.spawn()?;
                    *self.worker.borrow_mut() = Some(worker.clone());
                    worker
                }
            };
            match worker.try_send(job) {
                Ok(()) => return Some(()),
                // The thread ended after a while without work.
                Err(TrySendError::Disconnected(back) | TrySendError::Full(back)) => {
                    self.worker.borrow_mut().take();
                    job = back;
                }
            }
        }
        None
    }

    fn spawn(&self) -> Option<Sender<Job>> {
        let (send, jobs) = crossbeam_channel::unbounded::<Job>();
        let grab = self.grab.clone();
        let lost = self.lost.clone();
        let answered = self.answered.0.clone();
        let spawned = std::thread::Builder::new()
            .name("farscreen-thumbnails".into())
            .spawn(move || {
                #[cfg(windows)]
                windows::prepare_thread();
                while let Ok(job) = jobs.recv_timeout(IDLE) {
                    let jpeg = grab(&job.source);
                    if job.finished_or_abandoned.swap(true, Ordering::AcqRel) {
                        let _ = answered.send(job.source.id);
                        lost.fetch_sub(1, Ordering::Relaxed);
                        break;
                    }
                    let _ = job.answer.send(jpeg);
                }
            });
        match spawned {
            Ok(_) => Some(send),
            Err(err) => {
                tracing::warn!(%err, "no thread for thumbnails");
                None
            }
        }
    }
}

/// Size of a thumbnail: fits into the box, keeps the shape, never larger than the source.
#[cfg(any(windows, test))]
pub(crate) fn fit(width: u32, height: u32) -> (u32, u32) {
    if width == 0 || height == 0 {
        return (0, 0);
    }
    let scale = (f64::from(BOX.0) / f64::from(width))
        .min(f64::from(BOX.1) / f64::from(height))
        .min(1.0);
    let side = |value: u32| ((f64::from(value) * scale).round() as u32).max(1);
    (side(width), side(height))
}
