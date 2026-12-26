use super::Answers;
use crate::{
    AudioParams, EncodedPicture, EngineCapabilities, EngineClient, EngineInput, EventSender,
    Events, Opened, PcmBlock, PcmTarget, PcmWriter, Pipeline, PipelineChange, PipelineEvent,
    PipelineOutput, PipelineSpec, PlayerAction, PreviewReady, Result, Shown, SourcesService, Task,
    VideoParams, VideoWriter, events,
};
use bytes::Bytes;
use farscreen_model::{
    CaptureSource, ErrorCode, FarscreenError, PortalSource, RtcSignal, SourceSpec,
};
use parking_lot::Mutex;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::future::ready;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Clone, PartialEq)]
pub enum PipelineCall {
    Update(PipelineChange),
    Paused(bool),
    KeyFrame,
    Signal(RtcSignal),
    Player(PlayerAction),
    Stop,
}

/// Starts pipelines that do nothing until the test sends their events.
pub struct FakeEngine {
    me: Weak<Self>,
    /// Newest last, also those whose start failed or was cancelled.
    pub pipelines: RefCell<Vec<Rc<FakePipeline>>>,
    pub start_answers: Answers,
    pub capabilities: Cell<EngineCapabilities>,
    pub preview_sources: RefCell<Vec<String>>,
    /// What the user picked.
    pub chosen: RefCell<Vec<SourceSpec>>,
    /// Those of them that only started over.
    pub tried_again: RefCell<Vec<SourceSpec>>,
    /// Something may still start for that.
    pub waits: Cell<bool>,
    asked: Cell<bool>,
    refusing: Cell<bool>,
    jpegs: RefCell<BTreeMap<String, (Bytes, u64)>>,
    previews: Events<PreviewReady>,
}

impl FakeEngine {
    pub fn new() -> Rc<Self> {
        Rc::new_cyclic(|me| Self {
            me: me.clone(),
            pipelines: RefCell::default(),
            start_answers: Answers::default(),
            capabilities: Cell::new(EngineCapabilities {
                video: true,
                system_audio: true,
            }),
            preview_sources: RefCell::default(),
            chosen: RefCell::default(),
            tried_again: RefCell::default(),
            waits: Cell::new(false),
            asked: Cell::new(false),
            refusing: Cell::new(false),
            jpegs: RefCell::default(),
            previews: Events::new(),
        })
    }

    fn me(&self) -> Rc<Self> {
        self.me.upgrade().expect("it is being used")
    }

    /// The pipeline started last.
    ///
    /// # Panics
    /// When there is none.
    pub fn last(&self) -> Rc<FakePipeline> {
        let pipelines = self.pipelines.borrow();
        pipelines.last().expect("a pipeline was started").clone()
    }

    /// Pipelines that still run.
    pub fn running(&self) -> usize {
        let pipelines = self.pipelines.borrow();
        pipelines.iter().filter(|p| !p.stopped.get()).count()
    }

    pub fn set_preview(&self, source_id: &str, jpeg: Bytes) {
        let mut jpegs = self.jpegs.borrow_mut();
        let version = jpegs.get(source_id).map_or(1, |old| old.1 + 1);
        jpegs.insert(source_id.to_owned(), (jpeg, version));
        drop(jpegs);
        self.previews.emit(PreviewReady {
            source_id: source_id.to_owned(),
            version,
        });
    }
}

impl EngineClient for FakeEngine {
    fn capabilities(&self) -> Task<EngineCapabilities> {
        let me = self.me();
        Box::pin(async move {
            me.asked.set(true);
            me.capabilities.get()
        })
    }
    fn known_capabilities(&self) -> Option<EngineCapabilities> {
        self.asked.get().then(|| self.capabilities.get())
    }
    fn start(&self, spec: PipelineSpec) -> Task<Result<Opened<dyn Pipeline, PipelineEvent>>> {
        let me = self.me();
        Box::pin(async move {
            if me.refusing.get() {
                let text = "The computer is going to sleep.";
                return Err(FarscreenError::new(ErrorCode::Cancelled, text));
            }
            let (send, events) = events();
            let pipeline = Rc::new(FakePipeline {
                input: RefCell::new(spec.input),
                video: Cell::new(spec.video),
                audio: Cell::new(spec.audio),
                output: RefCell::new(spec.output),
                started_paused: spec.paused,
                calls: RefCell::default(),
                stopped: Cell::new(false),
                asks: Cell::new(false),
                events: send,
            });
            me.pipelines.borrow_mut().push(pipeline.clone());
            // Stops the pipeline when the start fails or its caller gives up.
            let handle: Rc<dyn Pipeline> = Rc::new(PipelineHandle(pipeline));
            me.start_answers.next().await?;
            Ok(Opened { handle, events })
        })
    }
    fn source_chosen(&self, source: &SourceSpec) {
        self.chosen.borrow_mut().push(source.clone());
        self.waits.set(true);
    }
    fn source_tried_again(&self, source: &SourceSpec) {
        self.tried_again.borrow_mut().push(source.clone());
        self.source_chosen(source);
    }
    fn nothing_chosen(&self) {
        self.waits.set(false);
    }

    fn set_preview_sources(&self, sources: &[String], _every: Duration, _max_width: u32) {
        *self.preview_sources.borrow_mut() = sources.to_vec();
    }
    fn preview(&self, source_id: &str) -> Option<(Bytes, u64)> {
        self.jpegs.borrow().get(source_id).cloned()
    }
    fn previews(&self) -> &Events<PreviewReady> {
        &self.previews
    }
    fn stop_all(&self) -> Task<()> {
        self.refusing.set(true);
        let me = self.me();
        Box::pin(async move {
            let pipelines = me.pipelines.borrow().clone();
            for pipeline in pipelines {
                pipeline.end();
            }
        })
    }
    fn allow_start(&self) {
        self.refusing.set(false);
    }
}

pub struct FakePipeline {
    /// As started, then as changed by updates.
    pub input: RefCell<EngineInput>,
    pub video: Cell<Option<VideoParams>>,
    pub audio: Cell<Option<AudioParams>>,
    /// The test writes media through it.
    pub output: RefCell<PipelineOutput>,
    pub started_paused: bool,
    pub calls: RefCell<Vec<PipelineCall>>,
    pub stopped: Cell<bool>,
    /// The desktop's dialog stays open after a change of the input, and the test sends the answer.
    /// Otherwise the user agrees at once.
    pub asks: Cell<bool>,
    pub events: EventSender<PipelineEvent>,
}

impl FakePipeline {
    fn end(&self) {
        if !self.stopped.replace(true) {
            self.events.send(PipelineEvent::Stopped(None));
        }
    }
}

/// What the engine says about a change to something that the desktop's own dialog picks, once the user
/// has agreed.
pub(super) fn shown_after(old: &EngineInput, new: &EngineInput) -> Option<Shown> {
    let source = |input: &EngineInput| match input {
        EngineInput::Desktop { source_id, .. } => Some(source_id.clone()),
        _ => None,
    };
    let source_id = source(new).filter(|id| PortalSource::of(id).is_some())?;
    (source(old).as_ref() != Some(&source_id)).then_some(Shown {
        source_id,
        instead_of: None,
    })
}

/// Stops the pipeline when dropped, like the real one.
struct PipelineHandle(Rc<FakePipeline>);

impl PipelineHandle {
    fn record(&self, call: PipelineCall) {
        self.0.calls.borrow_mut().push(call);
    }
}

impl Pipeline for PipelineHandle {
    fn update(&self, change: PipelineChange) {
        if let Some(input) = &change.input {
            let old = self.0.input.replace(input.clone());
            if let Some(shown) = shown_after(&old, input).filter(|_| !self.0.asks.get()) {
                self.0.events.send(PipelineEvent::Shows(shown));
            }
        }
        if let Some(video) = change.video {
            self.0.video.set(video);
        }
        if let Some(audio) = change.audio {
            self.0.audio.set(audio);
        }
        self.record(PipelineCall::Update(change));
    }
    fn set_paused(&self, paused: bool) {
        self.record(PipelineCall::Paused(paused));
    }
    fn request_key_frame(&self) {
        self.record(PipelineCall::KeyFrame);
    }
    fn signal(&self, signal: RtcSignal) {
        self.record(PipelineCall::Signal(signal));
    }
    fn player(&self, action: PlayerAction) {
        self.record(PipelineCall::Player(action));
    }
    fn stop(&self) -> Task<()> {
        let pipeline = self.0.clone();
        Box::pin(async move {
            pipeline.calls.borrow_mut().push(PipelineCall::Stop);
            pipeline.end();
        })
    }
}

impl Drop for PipelineHandle {
    fn drop(&mut self) {
        self.0.end();
    }
}

#[derive(Default)]
pub struct FakeSources {
    list: RefCell<Vec<CaptureSource>>,
    pub thumbnails: RefCell<BTreeMap<String, Bytes>>,
    pub watching: Cell<bool>,
    pub refreshes: Cell<u32>,
    events: Events<()>,
}

impl FakeSources {
    pub fn new(list: Vec<CaptureSource>) -> Rc<Self> {
        Rc::new(Self {
            list: RefCell::new(list),
            ..Self::default()
        })
    }

    pub fn set(&self, list: Vec<CaptureSource>) {
        *self.list.borrow_mut() = list;
        self.events.emit(());
    }
}

impl SourcesService for FakeSources {
    fn list(&self) -> Vec<CaptureSource> {
        self.list.borrow().clone()
    }
    fn refresh(&self) -> Task<Vec<CaptureSource>> {
        self.refreshes.set(self.refreshes.get() + 1);
        Box::pin(ready(self.list()))
    }
    fn thumbnail(&self, source_id: &str) -> Option<Bytes> {
        self.thumbnails.borrow().get(source_id).cloned()
    }
    fn set_watching(&self, watching: bool) {
        self.watching.set(watching);
    }
    fn events(&self) -> &Events<()> {
        &self.events
    }
}

/// Keeps what pipelines write, on whatever thread.
#[derive(Clone, Default)]
pub struct FakeWriter(Arc<Mutex<Written>>);

#[derive(Clone, Default)]
pub struct Written {
    pub pictures: Vec<EncodedPicture>,
    pub blocks: Vec<PcmBlock>,
    pub flushes: u32,
}

impl FakeWriter {
    /// What arrived since the last call.
    pub fn take(&self) -> Written {
        std::mem::take(&mut *self.0.lock())
    }

    /// For an output with sound in blocks of `block_frames`.
    pub fn sound(&self, sample_rate: u32, block_frames: u32) -> PcmTarget {
        PcmTarget {
            sample_rate,
            block_frames,
            writer: Box::new(self.clone()),
        }
    }
}

impl VideoWriter for FakeWriter {
    fn write(&mut self, picture: EncodedPicture) {
        self.0.lock().pictures.push(picture);
    }
}

impl PcmWriter for FakeWriter {
    fn write(&mut self, block: PcmBlock) {
        self.0.lock().blocks.push(block);
    }
    fn flush(&mut self) {
        self.0.lock().flushes += 1;
    }
}
