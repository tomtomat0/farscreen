//! Receivers that need exactly the same live stream share one encoder.
//!
//! A stream has one listener (rule 7 of section 2.3): its entry here reads its events and passes
//! them on to every lease. The end is kept, so a lease that subscribes late hears of it at once.

use crate::plan::{LivePlan, same_shape};
use farscreen_core::{
    EngineInput, EventStream, Events, Lease, LiveFormat, LiveStream, LiveStreamEvent,
    LiveStreamRequest, LiveStreamService, PipelineChange, Result, Task, events, spawn_logged,
    spawn_scoped,
};
use farscreen_model::{ErrorCode, FarscreenError};
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use tokio::sync::Notify;

/// Who holds a lease: one id per session, and the plan it wants now.
#[derive(Clone)]
pub struct Holder {
    /// Unique among the holders.
    pub id: u64,
    /// Key of the plan this holder wants now. It may not have got around to it yet.
    pub wanted: Rc<dyn Fn() -> Option<String>>,
}

/// Every live stream that sessions use.
pub struct SharedStreams {
    me: Weak<Self>,
    live: Rc<dyn LiveStreamService>,
    entries: RefCell<Vec<Rc<Entry>>>,
    tokens: Cell<u64>,
}

struct Entry {
    key: RefCell<String>,
    plan: RefCell<LivePlan>,
    /// A file played for one receiver is never shared.
    shareable: bool,
    stream: RefCell<Option<Rc<dyn LiveStream>>>,
    failed: RefCell<Option<(ErrorCode, String)>>,
    started: Notify,
    holders: RefCell<Vec<(u64, Holder)>>,
    paused: Cell<bool>,
    stopped: Cell<bool>,
    /// The desktop may still ask whether the stream shall show what `plan` says.
    asked: Cell<bool>,
    /// The last event, once it came.
    end: RefCell<Option<LiveStreamEvent>>,
    events: Events<LiveStreamEvent>,
    /// Start, then reading the events. Dropped with the entry.
    work: RefCell<Option<Lease>>,
}

impl Entry {
    fn is_settled(&self) -> bool {
        self.stream.borrow().is_some() || self.failed.borrow().is_some() || self.stopped.get()
    }
}

impl SharedStreams {
    /// No streams yet.
    pub fn new(live: Rc<dyn LiveStreamService>) -> Rc<Self> {
        Rc::new_cyclic(|me| Self {
            me: me.clone(),
            live,
            entries: RefCell::default(),
            tokens: Cell::new(0),
        })
    }

    /// A lease on a stream for `plan`, shared with others that want the same. Dropping the task
    /// leaves nothing behind. A `paused` one starts so, and is never shared.
    pub fn acquire(
        &self,
        plan: LivePlan,
        holder: Holder,
        paused: bool,
    ) -> Task<Result<StreamLease>> {
        let Some(me) = self.me.upgrade() else {
            return Box::pin(async { Err(stopping()) });
        };
        Box::pin(async move {
            if !matches!(
                plan.format,
                LiveFormat::Http { .. } | LiveFormat::Hls { .. }
            ) {
                let text = "This is not a stream format.";
                return Err(FarscreenError::new(ErrorCode::Internal, text));
            }
            let entry = me.entry_for(plan, paused);
            let token = me.tokens.get() + 1;
            me.tokens.set(token);
            entry.holders.borrow_mut().push((token, holder.clone()));
            // Gives the place back when the caller goes away first.
            let mut lease = StreamLease {
                streams: Rc::downgrade(&me),
                entry,
                token,
                holder: holder.id,
            };
            loop {
                let started = lease.entry.started.notified();
                if lease.entry.is_settled() {
                    break;
                }
                started.await;
            }
            if let Some((code, text)) = lease.entry.failed.borrow().clone() {
                return Err(FarscreenError::new(code, text));
            }
            if lease.entry.stream.borrow().is_none() {
                // Ended before it started: only possible when everybody left.
                return Err(stopping());
            }
            lease.holder = holder.id;
            Ok(lease)
        })
    }

    fn entry_for(&self, plan: LivePlan, paused: bool) -> Rc<Entry> {
        // Every receiver that gets a file played here controls its own player.
        let shareable = !matches!(plan.input, EngineInput::File(_));
        let found = (self.entries.borrow().iter())
            .find(|e| {
                shareable
                    && !paused
                    && e.shareable
                    && *e.key.borrow() == plan.key
                    && !e.paused.get()
                    && !e.stopped.get()
                    // It repeats the last picture of another source until the desktop has its answer.
                    && !e.asked.get()
            })
            .cloned();
        if let Some(entry) = found {
            return entry;
        }
        let request = LiveStreamRequest {
            format: plan.format.clone(),
            input: plan.input.clone(),
            video: plan.video,
            audio: plan.audio,
            paused,
        };
        let entry = Rc::new(Entry {
            key: RefCell::new(plan.key.clone()),
            plan: RefCell::new(plan),
            shareable,
            stream: RefCell::default(),
            failed: RefCell::default(),
            started: Notify::new(),
            holders: RefCell::default(),
            paused: Cell::new(paused),
            stopped: Cell::new(false),
            asked: Cell::new(false),
            end: RefCell::default(),
            events: Events::new(),
            work: RefCell::default(),
        });
        self.entries.borrow_mut().push(entry.clone());
        let creating = self.live.create(request);
        let (weak, me) = (Rc::downgrade(&entry), self.me.clone());
        let work = spawn_scoped("a live stream", async move {
            let opened = creating.await;
            let (Some(entry), Some(me)) = (weak.upgrade(), me.upgrade()) else {
                return Ok(());
            };
            let mut events = match opened {
                Ok(opened) => {
                    *entry.stream.borrow_mut() = Some(opened.handle);
                    opened.events
                }
                Err(error) => {
                    *entry.failed.borrow_mut() = Some((error.code, error.message.clone()));
                    me.drop_entry(&entry);
                    entry.started.notify_waiters();
                    return Ok(());
                }
            };
            entry.started.notify_waiters();
            drop(entry);
            pump(&weak, &me, &mut events).await;
            Ok(())
        });
        *entry.work.borrow_mut() = Some(work);
        entry
    }

    fn release(&self, entry: &Rc<Entry>, token: u64) {
        let mut holders = entry.holders.borrow_mut();
        holders.retain(|(t, _)| *t != token);
        let empty = holders.is_empty();
        drop(holders);
        if empty {
            self.drop_entry(entry);
        }
    }

    /// Stops the stream. Nobody holds it, or it ended.
    fn drop_entry(&self, entry: &Rc<Entry>) {
        if entry.stopped.replace(true) {
            return;
        }
        self.entries.borrow_mut().retain(|e| !Rc::ptr_eq(e, entry));
        let stream = entry.stream.borrow_mut().take();
        if let Some(stream) = stream {
            spawn_logged("stopping a live stream", async move {
                stream.stop().await;
                Ok(())
            });
        }
        // Ends a start that nobody waits for any more, and the reading of the events.
        let work = entry.work.borrow_mut().take();
        drop(work);
        entry.started.notify_waiters();
    }

    /// Streams that are starting or running.
    pub fn count(&self) -> usize {
        self.entries.borrow().len()
    }
}

/// Passes the events of a stream on to its leases until the last one.
async fn pump(
    entry: &Weak<Entry>,
    me: &Rc<SharedStreams>,
    events: &mut EventStream<LiveStreamEvent>,
) {
    loop {
        let event = events.recv().await.unwrap_or_else(|| {
            let text = "The live stream stopped.";
            LiveStreamEvent::Ended(Some(Rc::new(FarscreenError::new(
                ErrorCode::Internal,
                text,
            ))))
        });
        let Some(entry) = entry.upgrade() else { return };
        if let LiveStreamEvent::Ended(_) = event {
            *entry.end.borrow_mut() = Some(event.clone());
            // The stream is over: dropping it stops nothing more, and it is no longer offered.
            entry.stream.borrow_mut().take();
            entry.events.emit(event);
            me.entries.borrow_mut().retain(|e| !Rc::ptr_eq(e, &entry));
            entry.stopped.set(true);
            return;
        }
        if let LiveStreamEvent::Shows(shown) = &event {
            let mut plan = entry.plan.borrow_mut();
            if plan.follow(shown, entry.asked.get()) {
                entry.asked.set(false);
            }
            entry.key.borrow_mut().clone_from(&plan.key);
        }
        entry.events.emit(event);
    }
}

fn stopping() -> FarscreenError {
    FarscreenError::new(ErrorCode::Cancelled, "Farscreen is stopping.")
}

/// A place at a stream. Dropping it gives the place back; the stream stops when nobody is left.
pub struct StreamLease {
    streams: Weak<SharedStreams>,
    entry: Rc<Entry>,
    token: u64,
    holder: u64,
}

impl StreamLease {
    /// `None` once the stream ended.
    pub fn stream(&self) -> Option<Rc<dyn LiveStream>> {
        self.entry.stream.borrow().clone()
    }

    /// The events of the stream from now on. After its end, only the end.
    pub fn events(&self) -> EventStream<LiveStreamEvent> {
        if let Some(end) = self.entry.end.borrow().clone() {
            let (send, stream) = events();
            send.send(end);
            return stream;
        }
        self.entry.events.subscribe()
    }

    /// Nobody else uses the stream. Counts holders, not leases.
    pub fn sole(&self) -> bool {
        let holders = self.entry.holders.borrow();
        holders.iter().all(|(_, h)| h.id == self.holder)
    }

    /// The stream was switched, and its desktop has not said yet that it shows the new source.
    pub fn asked(&self) -> bool {
        self.entry.asked.get()
    }

    /// The desktop asks for something new in place of the same.
    pub fn asks_anew(&self) {
        self.entry.asked.set(true);
    }

    /// It repeats the picture at which it was paused, and nobody else watches it.
    pub fn is_still(&self) -> bool {
        self.entry.paused.get() && self.sole() && self.stream().is_some()
    }

    /// What the stream shows, also when that has changed since the holder last heard of it.
    pub fn plan(&self) -> LivePlan {
        self.entry.plan.borrow().clone()
    }

    /// Switches the stream to another plan without a new one. Possible when the format stays and
    /// everybody who uses the stream wants the same change.
    pub fn retarget(&self, plan: &LivePlan) -> bool {
        let entry = &self.entry;
        if entry.stopped.get() {
            return false;
        }
        if *entry.key.borrow() == plan.key {
            return true;
        }
        if !same_shape(&entry.plan.borrow(), plan) {
            return false;
        }
        let others: Vec<Holder> = (entry.holders.borrow().iter())
            .filter(|(_, h)| h.id != self.holder)
            .map(|(_, h)| h.clone())
            .collect();
        if others
            .iter()
            .any(|h| (h.wanted)().as_deref() != Some(plan.key.as_str()))
        {
            return false;
        }
        let file = matches!(plan.input, EngineInput::File(_));
        if let Some(streams) = self.streams.upgrade()
            && !file
            && (streams.entries.borrow().iter())
                // One that is paused is for nobody else, and no reason to load another stream.
                .filter(|e| !Rc::ptr_eq(e, entry) && !e.stopped.get() && !e.paused.get())
                .any(|e| *e.key.borrow() == plan.key)
        {
            return false;
        }
        *entry.key.borrow_mut() = plan.key.clone();
        let old = entry.plan.replace(plan.clone());
        if old.source_id() != plan.source_id() {
            entry.asked.set(plan.portal().is_some());
        }
        if let Some(stream) = self.stream() {
            stream.update(PipelineChange {
                input: Some(plan.input.clone()),
                video: Some(plan.video),
                audio: Some(plan.audio),
            });
        }
        true
    }

    /// Only for sole users: a paused stream is not offered to others.
    pub fn set_paused(&self, paused: bool) {
        if self.entry.stopped.get() {
            return;
        }
        self.entry.paused.set(paused);
        if let Some(stream) = self.stream() {
            stream.set_paused(paused);
        }
    }
}

impl Drop for StreamLease {
    fn drop(&mut self) {
        if let Some(streams) = self.streams.upgrade() {
            streams.release(&self.entry, self.token);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use farscreen_core::testing::{FakeLive, settle};
    use farscreen_core::{LiveContainer, VideoParams};

    fn plan(key: &str) -> LivePlan {
        LivePlan {
            input: EngineInput::Desktop {
                source_id: "screen:1".into(),
                audio: true,
            },
            video: Some(VideoParams {
                max_width: 1920,
                max_height: 1080,
                max_fps: 30,
                bitrate_kbps: 4500,
                motion: false,
                underscan_percent: 0.0,
            }),
            audio: None,
            format: LiveFormat::Hls {
                segments: LiveContainer::MpegTs,
                video: true,
                audio: false,
            },
            key: key.into(),
        }
    }

    fn holder(id: u64, key: &'static str) -> Holder {
        Holder {
            id,
            wanted: Rc::new(move || Some(key.into())),
        }
    }

    /// "a lease given up late does not end the stream a newer lease of the same holder uses"
    #[tokio::test(flavor = "local", start_paused = true)]
    async fn a_lease_given_up_late_does_not_end_the_stream_a_newer_lease_of_the_same_holder_uses() {
        let live = FakeLive::new();
        let start = live.create_answers.hold();
        let shared = SharedStreams::new(live.clone());
        let first = tokio::task::spawn_local(shared.acquire(plan("A"), holder(1, "A"), false));
        let second = tokio::task::spawn_local(shared.acquire(plan("A"), holder(1, "A"), false));
        settle().await;
        assert_eq!(live.streams.borrow().len(), 1);
        start.release();
        let (old, current) = (
            first.await.unwrap().unwrap(),
            second.await.unwrap().unwrap(),
        );
        drop(old);
        settle().await;
        assert!(!live.last().stopped.get());
        assert!(current.sole());
        drop(current);
        settle().await;
        assert!(live.last().stopped.get());
    }

    /// "sole counts receivers, not leases"
    #[tokio::test(flavor = "local", start_paused = true)]
    async fn sole_counts_receivers_not_leases() {
        let live = FakeLive::new();
        let shared = SharedStreams::new(live.clone());
        let a = shared
            .acquire(plan("A"), holder(1, "A"), false)
            .await
            .unwrap();
        let b = shared
            .acquire(plan("A"), holder(2, "A"), false)
            .await
            .unwrap();
        assert_eq!(live.streams.borrow().len(), 1);
        assert!(!a.sole() && !b.sole());
        drop(b);
        assert!(a.sole());
        drop(a);
        settle().await;
        assert!(live.last().stopped.get());
        assert_eq!(shared.count(), 0);
    }

    /// New: a viewer that joins a finished shared stream hears of its end.
    #[tokio::test(flavor = "local", start_paused = true)]
    async fn a_viewer_that_joins_a_finished_stream_hears_of_its_end() {
        let live = FakeLive::new();
        let shared = SharedStreams::new(live.clone());
        let a = shared
            .acquire(plan("A"), holder(1, "A"), false)
            .await
            .unwrap();
        let mut early = a.events();
        let gone = FarscreenError::new(ErrorCode::SourceGone, "The window is no longer there.");
        live.last()
            .events
            .send(LiveStreamEvent::Ended(Some(Rc::new(gone))));
        settle().await;
        let ended = |event: Option<LiveStreamEvent>| matches!(event, Some(LiveStreamEvent::Ended(Some(e))) if e.code == ErrorCode::SourceGone);
        assert!(ended(early.recv().await));
        // Subscribing after the end.
        let mut late = a.events();
        assert!(ended(late.recv().await));
        assert_eq!(late.recv().await.map(|_| ()), None);
        // A new viewer of the same plan gets a new stream.
        let b = shared
            .acquire(plan("A"), holder(2, "A"), false)
            .await
            .unwrap();
        assert_eq!(live.streams.borrow().len(), 2);
        assert!(b.sole() && a.sole());
    }

    #[tokio::test(flavor = "local", start_paused = true)]
    async fn a_start_nobody_waits_for_is_given_up() {
        let live = FakeLive::new();
        let start = live.create_answers.hold();
        let shared = SharedStreams::new(live.clone());
        let waiting = tokio::task::spawn_local(shared.acquire(plan("A"), holder(1, "A"), false));
        settle().await;
        waiting.abort();
        settle().await;
        assert!(start.is_cancelled());
        assert_eq!(shared.count(), 0);
    }
}
