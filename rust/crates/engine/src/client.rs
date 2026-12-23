//! The core thread's side of the engine: [`EngineClient`] and the pipeline handles. Everything here
//! only sends messages to the control thread, so nothing on the core thread ever waits for media.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use farscreen_core::{
    EngineCapabilities, EngineClient, Events, Lease, Opened, Pipeline, PipelineChange,
    PipelineEvent, PipelineSpec, PlayerAction, PreviewReady, Result, Task, events, spawn_logged,
    spawn_scoped,
};
use farscreen_model::{ErrorCode, FarscreenError, RtcSignal};
use futures_util::FutureExt;
use futures_util::future::Shared;
use tokio::sync::{mpsc, oneshot, watch};

use crate::control::{self, Backend, Command, Id, Msg, Note, Notes, Post};

/// Finds out what this computer can do. Blocks; runs on a thread of its own.
pub(crate) type Probe = Arc<dyn Fn() -> EngineCapabilities + Send + Sync>;
type Make<B> = Box<dyn FnOnce(Post<B>) -> B + Send>;

/// [`EngineClient`] over any backend.
pub(crate) struct Client<B: Backend> {
    inner: Rc<Inner<B>>,
}

struct Inner<B: Backend> {
    make: RefCell<Option<Make<B>>>,
    post: RefCell<Option<Post<B>>>,
    next_id: Cell<Id>,
    refusing: Cell<bool>,
    standby: watch::Sender<()>,
    probe: Probe,
    capabilities: Cell<Option<EngineCapabilities>>,
    probing: RefCell<Option<Shared<Task<EngineCapabilities>>>>,
    previews: RefCell<PreviewStore>,
    preview_events: Events<PreviewReady>,
    preview_task: RefCell<Option<Lease>>,
}

#[derive(Default)]
struct PreviewStore {
    sources: Vec<String>,
    pictures: HashMap<String, (Bytes, u64)>,
    version: u64,
    generation: u64,
}

impl<B: Backend> Client<B> {
    pub(crate) fn new(make: impl FnOnce(Post<B>) -> B + Send + 'static, probe: Probe) -> Self {
        Self {
            inner: Rc::new(Inner {
                make: RefCell::new(Some(Box::new(make))),
                post: RefCell::new(None),
                next_id: Cell::new(1),
                refusing: Cell::new(false),
                standby: watch::Sender::new(()),
                probe,
                capabilities: Cell::new(None),
                probing: RefCell::new(None),
                previews: RefCell::default(),
                preview_events: Events::new(),
                preview_task: RefCell::new(None),
            }),
        }
    }

    /// Runs `job` on the control thread, if there is one yet.
    #[cfg(target_os = "linux")]
    pub(crate) fn job(&self, job: impl FnOnce(&mut B) + Send + 'static) {
        self.inner.send(Msg::Job(Box::new(job)));
    }

    /// Runs `look` on the control thread and returns its answer. For tests.
    #[cfg(test)]
    pub(crate) async fn inspect<R: Send + 'static>(
        &self,
        look: impl FnOnce(&mut B) -> R + Send + 'static,
    ) -> Option<R> {
        let post = self.inner.post().ok()?;
        let (send, answer) = oneshot::channel();
        post.job(move |backend| {
            let _ = send.send(look(backend));
        });
        answer.await.ok()
    }
}

impl<B: Backend> Inner<B> {
    /// The control thread, started on first use.
    fn post(self: &Rc<Self>) -> Result<Post<B>> {
        if let Some(post) = &*self.post.borrow() {
            return Ok(post.clone());
        }
        let make = self.make.borrow_mut().take();
        let Some(make) = make else {
            return Err(FarscreenError::new(
                ErrorCode::Internal,
                "The capture engine could not start.",
            ));
        };
        let (shots, mut taken) = mpsc::channel(16);
        let post = control::start(make, shots).map_err(|err| {
            FarscreenError::new(ErrorCode::Internal, "The capture engine could not start.")
                .with_source(err)
        })?;
        *self.post.borrow_mut() = Some(post.clone());
        let weak = Rc::downgrade(self);
        let lease = spawn_scoped("previews", async move {
            while let Some((generation, source, jpeg)) = taken.recv().await {
                let Some(inner) = weak.upgrade() else { break };
                inner.preview_arrived(generation, source, jpeg);
            }
            Ok(())
        });
        *self.preview_task.borrow_mut() = Some(lease);
        Ok(post)
    }

    fn preview_arrived(&self, generation: u64, source: String, jpeg: Bytes) {
        let mut store = self.previews.borrow_mut();
        if generation != store.generation || !store.sources.contains(&source) {
            return;
        }
        store.version += 1;
        let version = store.version;
        store.pictures.insert(source.clone(), (jpeg, version));
        drop(store);
        self.preview_events.emit(PreviewReady {
            source_id: source,
            version,
        });
    }

    fn send(&self, msg: Msg<B>) {
        if let Some(post) = &*self.post.borrow() {
            post.send(msg);
        }
    }
}

impl<B: Backend> Drop for Inner<B> {
    fn drop(&mut self) {
        // The control thread closes what is left and ends; nobody waits for it.
        if let Some(post) = self.post.get_mut() {
            post.send(Msg::End);
        }
    }
}

/// Closes a pipeline whose start was given up.
struct CloseOnDrop<B: Backend>(Option<(Post<B>, Id)>);

impl<B: Backend> Drop for CloseOnDrop<B> {
    fn drop(&mut self) {
        if let Some((post, id)) = self.0.take() {
            post.send(Msg::Close { id, done: None });
        }
    }
}

fn cancelled() -> FarscreenError {
    FarscreenError::new(ErrorCode::Cancelled, "The capture was stopped.")
}

impl<B: Backend> EngineClient for Client<B> {
    fn capabilities(&self) -> Task<EngineCapabilities> {
        if let Some(known) = self.inner.capabilities.get() {
            return Box::pin(std::future::ready(known));
        }
        let shared = self.inner.probing.borrow().clone();
        let shared = shared.unwrap_or_else(|| {
            let probe = self.inner.probe.clone();
            let weak = Rc::downgrade(&self.inner);
            let task: Task<EngineCapabilities> = Box::pin(async move {
                let (send, answer) = oneshot::channel();
                let spawned = std::thread::Builder::new()
                    .name("farscreen-probe".into())
                    .spawn(move || {
                        let _ = send.send(probe());
                    });
                let found = match spawned {
                    Ok(_) => answer.await.ok(),
                    Err(_) => None,
                };
                let found = found.unwrap_or(EngineCapabilities {
                    video: false,
                    system_audio: false,
                });
                if let Some(inner) = weak.upgrade() {
                    inner.capabilities.set(Some(found));
                    inner.probing.borrow_mut().take();
                }
                found
            });
            let shared = task.shared();
            *self.inner.probing.borrow_mut() = Some(shared.clone());
            shared
        });
        Box::pin(shared)
    }

    fn known_capabilities(&self) -> Option<EngineCapabilities> {
        self.inner.capabilities.get()
    }

    fn start(&self, spec: PipelineSpec) -> Task<Result<Opened<dyn Pipeline, PipelineEvent>>> {
        let inner = self.inner.clone();
        Box::pin(async move {
            if inner.refusing.get() {
                return Err(control::refused());
            }
            let post = inner.post()?;
            let id = inner.next_id.get();
            inner.next_id.set(id + 1);
            let mut standby = inner.standby.subscribe();
            drop(inner);
            let limit = crate::backend::start_limit(&spec.input);
            let (notes, mut taken) = Notes::new();
            post.send(Msg::Open { id, spec, notes });
            let mut close = CloseOnDrop(Some((post.clone(), id)));
            let (sender, events) = events::<PipelineEvent>();
            let deadline = tokio::time::sleep(limit);
            tokio::pin!(deadline);
            loop {
                let note = tokio::select! {
                    biased;
                    _ = standby.changed() => return Err(cancelled()),
                    _ = &mut deadline => return Err(control::start_timed_out()),
                    note = taken.recv() => note,
                };
                match note {
                    None => {
                        return Err(FarscreenError::new(
                            ErrorCode::Internal,
                            "The capture engine could not be started.",
                        ));
                    }
                    Some(Note::Stopped(error)) => return Err(error.unwrap_or_else(cancelled)),
                    Some(note) => {
                        let running = matches!(note, Note::Running { .. });
                        sender.send(note.into_event());
                        if running {
                            break;
                        }
                    }
                }
            }
            close.0 = None;
            spawn_logged("pipeline events", async move {
                while let Some(note) = taken.recv().await {
                    let last = matches!(note, Note::Stopped(_));
                    if !sender.send(note.into_event()) || last {
                        break;
                    }
                }
                Ok(())
            });
            let handle: Rc<dyn Pipeline> = Rc::new(Handle { id, post });
            Ok(Opened { handle, events })
        })
    }

    fn set_preview_sources(&self, sources: &[String], every: Duration, max_width: u32) {
        let mut store = self.inner.previews.borrow_mut();
        store.sources = sources.to_vec();
        store.pictures.retain(|source, _| sources.contains(source));
        store.generation += 1;
        let generation = store.generation;
        drop(store);
        if sources.is_empty() && self.inner.post.borrow().is_none() {
            return;
        }
        let Ok(post) = self.inner.post() else { return };
        post.send(Msg::Previews {
            generation,
            sources: sources.to_vec(),
            every,
            max_width,
        });
    }

    fn preview(&self, source_id: &str) -> Option<(Bytes, u64)> {
        self.inner
            .previews
            .borrow()
            .pictures
            .get(source_id)
            .cloned()
    }

    fn previews(&self) -> &Events<PreviewReady> {
        &self.inner.preview_events
    }

    fn stop_all(&self) -> Task<()> {
        self.inner.refusing.set(true);
        self.inner.standby.send_replace(());
        let (done, stopped) = oneshot::channel();
        self.inner.send(Msg::StopAll { done });
        Box::pin(async move {
            let _ = stopped.await;
        })
    }

    fn allow_start(&self) {
        self.inner.refusing.set(false);
        self.inner.send(Msg::AllowStart);
    }
}

/// What core holds of a pipeline: a sender to the control thread, also in its `Drop`.
struct Handle<B: Backend> {
    id: Id,
    post: Post<B>,
}

impl<B: Backend> Handle<B> {
    fn command(&self, command: Command) {
        self.post.send(Msg::Command(self.id, command));
    }
}

impl<B: Backend> Pipeline for Handle<B> {
    fn update(&self, change: PipelineChange) {
        self.command(Command::Update(change));
    }

    fn set_paused(&self, paused: bool) {
        self.command(Command::Paused(paused));
    }

    fn request_key_frame(&self) {
        self.command(Command::KeyFrame);
    }

    fn signal(&self, signal: RtcSignal) {
        self.post.signal(self.id, signal);
    }

    fn player(&self, action: PlayerAction) {
        self.command(Command::Player(action));
    }

    fn stop(&self) -> Task<()> {
        let (done, stopped) = oneshot::channel();
        self.post.send(Msg::Close {
            id: self.id,
            done: Some(done),
        });
        Box::pin(async move {
            let _ = stopped.await;
        })
    }
}

impl<B: Backend> Drop for Handle<B> {
    fn drop(&mut self) {
        self.post.send(Msg::Close {
            id: self.id,
            done: None,
        });
    }
}
