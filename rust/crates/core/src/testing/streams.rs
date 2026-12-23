use super::engine::shown_after;
use super::{Answers, PipelineCall};
use crate::{
    EngineCapabilities, EngineInput, EventSender, Events, Lease, LiveFormat, LiveStream,
    LiveStreamEvent, LiveStreamRequest, LiveStreamService, LoadRequest, MediaLibrary, Opened,
    PipelineChange, PlayerAction, PreparedMedia, ReceiverDriver, Result, Task, events,
};
use farscreen_model::{
    ErrorCode, FarscreenError, MediaItem, MediaQueueState, PlaybackStatus, Receiver, RepeatMode,
    ToolsInfo,
};
use std::cell::{Cell, RefCell};
use std::net::IpAddr;
use std::path::PathBuf;
use std::rc::{Rc, Weak};

#[derive(Default)]
pub struct FakeLive {
    me: Weak<Self>,
    pub create_answers: Answers,
    /// Newest last, also those whose start failed or was cancelled.
    pub streams: RefCell<Vec<Rc<FakeStream>>>,
}

impl FakeLive {
    pub fn new() -> Rc<Self> {
        Rc::new_cyclic(|me| Self {
            me: me.clone(),
            ..Self::default()
        })
    }

    /// The stream made last.
    ///
    /// # Panics
    /// When there is none.
    pub fn last(&self) -> Rc<FakeStream> {
        let streams = self.streams.borrow();
        streams.last().expect("a stream was made").clone()
    }
}

impl LiveStreamService for FakeLive {
    fn create(
        &self,
        request: LiveStreamRequest,
    ) -> Task<Result<Opened<dyn LiveStream, LiveStreamEvent>>> {
        let me = self.me.upgrade().expect("it is being used");
        Box::pin(async move {
            let (send, events) = events();
            let stream = Rc::new(FakeStream {
                id: format!("stream-{}", me.streams.borrow().len() + 1),
                mime: RefCell::new("video/mp4".into()),
                has_video: Cell::new(request.video.is_some()),
                input: RefCell::new(request.input.clone()),
                asks: Cell::new(false),
                request,
                calls: RefCell::default(),
                urls: Cell::new(0),
                stopped: Cell::new(false),
                events: send,
            });
            me.streams.borrow_mut().push(stream.clone());
            let handle: Rc<dyn LiveStream> = Rc::new(StreamHandle(stream));
            me.create_answers.next().await?;
            Ok(Opened { handle, events })
        })
    }
    /// The first one.
    fn pick_format(&self, formats: &[LiveFormat], _can: &EngineCapabilities) -> Option<LiveFormat> {
        formats.first().cloned()
    }
}

pub struct FakeStream {
    id: String,
    pub request: LiveStreamRequest,
    pub mime: RefCell<String>,
    pub has_video: Cell<bool>,
    pub calls: RefCell<Vec<PipelineCall>>,
    pub urls: Cell<u32>,
    /// Stopped, or its last handle was dropped.
    pub stopped: Cell<bool>,
    /// As started, then as changed by updates.
    pub input: RefCell<EngineInput>,
    /// As in `FakePipeline`.
    pub asks: Cell<bool>,
    pub events: EventSender<LiveStreamEvent>,
}

struct StreamHandle(Rc<FakeStream>);

impl StreamHandle {
    fn record(&self, call: PipelineCall) {
        self.0.calls.borrow_mut().push(call);
    }
}

impl LiveStream for StreamHandle {
    fn id(&self) -> &str {
        &self.0.id
    }
    fn url_for(&self, remote: Option<IpAddr>) -> String {
        self.0.urls.set(self.0.urls.get() + 1);
        let remote = remote.map_or_else(|| "any".to_owned(), |r| r.to_string());
        format!("http://me/{remote}/{}/{}", self.0.id, self.0.urls.get())
    }
    fn mime(&self) -> String {
        self.0.mime.borrow().clone()
    }
    fn is_hls(&self) -> bool {
        matches!(self.0.request.format, LiveFormat::Hls { .. })
    }
    fn has_video(&self) -> bool {
        self.0.has_video.get()
    }
    fn update(&self, change: PipelineChange) {
        if let Some(video) = &change.video {
            self.0.has_video.set(video.is_some());
        }
        if let Some(input) = &change.input {
            let old = self.0.input.replace(input.clone());
            if let Some(shown) = shown_after(&old, input).filter(|_| !self.0.asks.get()) {
                self.0.events.send(LiveStreamEvent::Shows(shown));
            }
        }
        self.record(PipelineCall::Update(change));
    }
    fn set_paused(&self, paused: bool) {
        self.record(PipelineCall::Paused(paused));
    }
    fn player(&self, action: PlayerAction) {
        self.record(PipelineCall::Player(action));
    }
    fn stop(&self) -> Task<()> {
        let stream = self.0.clone();
        Box::pin(async move {
            stream.calls.borrow_mut().push(PipelineCall::Stop);
            stream.stopped.set(true);
            stream.events.send(LiveStreamEvent::Ended(None));
        })
    }
}

impl Drop for StreamHandle {
    fn drop(&mut self) {
        self.0.stopped.set(true);
    }
}

/// One `prepare` of [`FakeMedia`].
#[derive(Debug, Clone, PartialEq)]
pub struct Prepared {
    pub item_id: String,
    pub receiver_id: String,
    pub start_sec: f64,
    /// The result is still held.
    pub in_use: bool,
}

type HowPrepared = Box<dyn Fn(&MediaItem, &Receiver, f64) -> Option<PreparedMedia>>;

/// A queue in memory without shuffle. Receivers play every file as it is, until `how` is set.
pub struct FakeMedia {
    me: Weak<Self>,
    pub state: RefCell<MediaQueueState>,
    pub tools: RefCell<ToolsInfo>,
    pub prepared: RefCell<Vec<Prepared>>,
    pub prepare_answers: Answers,
    /// `None` from it means the ordinary way.
    pub how: RefCell<HowPrepared>,
    events: Events<()>,
}

impl FakeMedia {
    pub fn new(items: Vec<MediaItem>) -> Rc<Self> {
        Rc::new_cyclic(|me| Self {
            me: me.clone(),
            state: RefCell::new(MediaQueueState {
                items,
                current_id: None,
                repeat: RepeatMode::Off,
                shuffle: false,
                subtitle_id: None,
                playback: PlaybackStatus::IDLE,
            }),
            tools: RefCell::default(),
            prepared: RefCell::default(),
            prepare_answers: Answers::default(),
            how: RefCell::new(Box::new(|_, _, _| None)),
            events: Events::new(),
        })
    }

    fn change(&self, change: impl FnOnce(&mut MediaQueueState)) {
        change(&mut self.state.borrow_mut());
        self.events.emit(());
    }

    fn beside_current(&self, step: isize) -> Option<MediaItem> {
        let state = self.state.borrow();
        let current = state.current_id.as_deref()?;
        let at = state.items.iter().position(|i| i.id == current)?;
        state.items.get(at.checked_add_signed(step)?).cloned()
    }

    fn release(&self, number: usize) {
        if let Some(entry) = self.prepared.borrow_mut().get_mut(number) {
            entry.in_use = false;
        }
    }
}

impl MediaLibrary for FakeMedia {
    fn queue(&self) -> MediaQueueState {
        self.state.borrow().clone()
    }
    fn tools(&self) -> ToolsInfo {
        self.tools.borrow().clone()
    }
    /// Names the items after their files.
    fn add(&self, paths: Vec<PathBuf>) -> Task<Result<Vec<MediaItem>>> {
        let me = self.me.upgrade().expect("it is being used");
        Box::pin(async move {
            let item = |p: &PathBuf| Some(super::media_item(&p.file_stem()?.to_string_lossy()));
            let items: Option<Vec<_>> = paths.iter().map(item).collect();
            let items = items
                .ok_or_else(|| FarscreenError::new(ErrorCode::Invalid, "That is not a file."))?;
            me.change(|state| state.items.extend(items.iter().cloned()));
            Ok(items)
        })
    }
    fn remove(&self, item_id: &str) {
        self.change(|state| state.items.retain(|i| i.id != item_id));
    }
    fn clear(&self) {
        self.change(|state| {
            state.items.clear();
            state.current_id = None;
        });
    }
    fn move_to(&self, item_id: &str, index: usize) {
        self.change(|state| {
            if let Some(from) = state.items.iter().position(|i| i.id == item_id) {
                let item = state.items.remove(from);
                state.items.insert(index.min(state.items.len()), item);
            }
        });
    }
    fn get(&self, item_id: &str) -> Option<MediaItem> {
        let state = self.state.borrow();
        state.items.iter().find(|i| i.id == item_id).cloned()
    }
    fn set_current(&self, item_id: Option<&str>) {
        self.change(|state| state.current_id = item_id.map(str::to_owned));
    }
    fn set_repeat(&self, repeat: RepeatMode) {
        self.change(|state| state.repeat = repeat);
    }
    fn set_shuffle(&self, shuffle: bool) {
        self.change(|state| state.shuffle = shuffle);
    }
    fn set_subtitle(&self, subtitle_id: Option<&str>) {
        self.change(|state| state.subtitle_id = subtitle_id.map(str::to_owned));
    }
    fn next_item(&self, manual: bool) -> Option<MediaItem> {
        let again = !manual && self.state.borrow().repeat == RepeatMode::One;
        self.beside_current(if again { 0 } else { 1 })
    }
    fn previous_item(&self) -> Option<MediaItem> {
        self.beside_current(-1)
    }
    fn prepare(
        &self,
        item: &MediaItem,
        receiver: &Receiver,
        _driver: Rc<dyn ReceiverDriver>,
        start_sec: f64,
    ) -> Task<Result<PreparedMedia>> {
        let me = self.me.upgrade().expect("it is being used");
        let (item, receiver) = (item.clone(), receiver.clone());
        Box::pin(async move {
            let number = me.prepared.borrow().len();
            me.prepared.borrow_mut().push(Prepared {
                item_id: item.id.clone(),
                receiver_id: receiver.id.clone(),
                start_sec,
                in_use: true,
            });
            let library = me.clone();
            let lease = Lease::new(move || library.release(number));
            me.prepare_answers.next().await?;
            let special = (me.how.borrow())(&item, &receiver, start_sec);
            Ok(special.unwrap_or_else(|| PreparedMedia::Url {
                request: load_request(&item, start_sec),
                converted: false,
                lease,
            }))
        })
    }
    fn refresh_tools(&self) -> Task<ToolsInfo> {
        let tools = self.tools();
        Box::pin(async move { tools })
    }
    fn events(&self) -> &Events<()> {
        &self.events
    }
}

/// The request with which a receiver plays `item` from our server.
pub fn load_request(item: &MediaItem, start_sec: f64) -> LoadRequest {
    LoadRequest {
        url: format!("http://me/{}", item.id),
        mime: item.mime.clone(),
        kind: item.kind,
        live: false,
        title: item.title.clone(),
        duration_sec: item.duration_sec,
        start_sec: Some(start_sec),
        size_bytes: Some(item.size_bytes),
        seekable: true,
        subtitles: Vec::new(),
        active_subtitle: None,
        art_url: None,
        width: item.width,
        height: item.height,
    }
}
