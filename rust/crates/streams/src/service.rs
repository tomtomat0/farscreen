//! Live streams over HTTP: one engine pipeline per stream, packaged here and served either as an
//! endless answer (`/live/<id>/…`) or as live HLS (`/hls/<id>/…`).

use crate::aac::AacConfig;
use crate::broadcast::Broadcaster;
use crate::hls::{HlsOptions, HlsWindow};
use crate::packets::{Container, Item, Packager, Tracks};
use crate::web::{other_method, peer_address, put, send_buffer, status};
use farscreen_core::{
    AudioParams, BaseDeps, Body, EngineCapabilities, EngineClient, EngineInput, EventSender,
    EventStream, HttpHandler, HttpReply, HttpRequest, HttpService, Lease, LiveContainer,
    LiveFormat, LiveStream, LiveStreamEvent, LiveStreamRequest, LiveStreamService, MediaPacket,
    Opened, Pipeline, PipelineChange, PipelineEvent, PipelineOutput, PipelineSpec, PlayerAction,
    Result, Task, VideoParams, events, ids, spawn_scoped, within,
};
use farscreen_model::{ErrorCode, FarscreenError};
use http::header;
use http::{Method, StatusCode};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;
use std::rc::{Rc, Weak};
use std::time::Duration;
use tokio::sync::{Notify, mpsc};
use tokio::time::Instant;

/// Packets the engine may queue for one stream before it drops pictures.
const QUEUE: usize = 256;
/// One key frame per second, so that receivers can join at any second.
const KEY_FRAME_EVERY: Duration = Duration::from_secs(1);
/// HLS has no lasting connection: whoever asked for something this recently counts as a client.
const HLS_CLIENT_TTL: Duration = Duration::from_secs(15);
const HLS_CLIENT_CHECK: Duration = Duration::from_secs(5);
const HLS_MIME: &str = "application/vnd.apple.mpegurl";

/// Limits and sizes; the defaults are those of the TypeScript version.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LiveOptions {
    /// How long to wait for the first picture or sound.
    pub init_timeout: Duration,
    /// How long a playlist request may wait for the first segments.
    pub playlist_wait: Duration,
    /// Segments that must exist before the playlist is handed out.
    pub min_segments: usize,
    /// Rate of the AAC frames of the engine. The contract does not carry it yet.
    pub aac_sample_rate: u32,
    /// Sizes of the HLS window.
    pub hls: HlsOptions,
}

impl Default for LiveOptions {
    fn default() -> Self {
        Self {
            init_timeout: Duration::from_secs(15),
            playlist_wait: Duration::from_secs(12),
            min_segments: 2,
            aac_sample_rate: 48000,
            hls: HlsOptions::default(),
        }
    }
}

/// What the service is made with.
#[derive(Clone)]
pub struct LiveDeps {
    /// State, commands and clock.
    pub base: BaseDeps,
    /// Serves `/live` and `/hls`.
    pub http: Rc<dyn HttpService>,
    /// Makes the pictures and sound.
    pub engine: Rc<dyn EngineClient>,
}

/// The live stream service.
pub struct LiveStreams {
    deps: LiveDeps,
    options: LiveOptions,
    streams: RefCell<Vec<Weak<Stream>>>,
    closed: Cell<bool>,
}

impl LiveStreams {
    /// With the usual limits.
    pub fn new(deps: LiveDeps) -> Rc<Self> {
        Self::with_options(deps, LiveOptions::default())
    }

    /// With other limits, for tests.
    pub fn with_options(deps: LiveDeps, options: LiveOptions) -> Rc<Self> {
        Rc::new(Self {
            deps,
            options,
            streams: RefCell::default(),
            closed: Cell::new(false),
        })
    }

    /// For shutdown: stops every stream and refuses new ones.
    pub fn close(&self) -> Task<()> {
        self.closed.set(true);
        let streams: Vec<Rc<Stream>> = (self.streams.take().iter())
            .filter_map(Weak::upgrade)
            .collect();
        Box::pin(async move {
            for stream in streams {
                stream.stop().await;
            }
        })
    }
}

fn error(code: ErrorCode, text: &str) -> FarscreenError {
    FarscreenError::new(code, text)
}

/// What the stream carries, given what the receiver takes and what the source has.
fn wanted_tracks(
    format: (bool, bool),
    input: &EngineInput,
    video: Option<VideoParams>,
    audio: Option<AudioParams>,
) -> Tracks {
    let (has_video, has_audio) = match input {
        EngineInput::Desktop { audio, .. } => (true, *audio),
        EngineInput::Audio => (false, true),
        EngineInput::File(file) => (file.has_video, true),
    };
    Tracks {
        video: format.0 && has_video && video.is_some(),
        audio: format.1 && has_audio && audio.is_some(),
    }
}

impl LiveStreamService for LiveStreams {
    fn create(
        &self,
        request: LiveStreamRequest,
    ) -> Task<Result<Opened<dyn LiveStream, LiveStreamEvent>>> {
        let closed = self.closed.get();
        let (deps, options) = (self.deps.clone(), self.options);
        let made = if closed {
            Err(error(ErrorCode::Cancelled, "Farscreen is shutting down."))
        } else {
            Stream::new(request, &deps, options)
        };
        if let Ok((stream, _, _)) = &made {
            let mut streams = self.streams.borrow_mut();
            streams.retain(|s| s.strong_count() > 0);
            streams.push(Rc::downgrade(stream));
        }
        Box::pin(async move {
            let (stream, spec, events) = made?;
            let mut guard = StopGuard(Some(stream.clone()));
            let opened = deps.engine.start(spec.0).await?;
            if stream.dead.get() {
                return Err(error(ErrorCode::Cancelled, "The stream was stopped."));
            }
            *stream.pipeline.borrow_mut() = Some(opened.handle);
            let (mut packets, mut pipeline) = (spec.1, opened.events);
            let first = stream.first_header(&mut packets, &mut pipeline);
            let late = || {
                let text = "The video encoder did not deliver any data.";
                error(ErrorCode::Internal, text)
            };
            within(options.init_timeout, first, late).await?;
            let pump = pump(Rc::downgrade(&stream), packets, pipeline);
            *stream.pump.borrow_mut() = Some(spawn_scoped("live stream", pump));
            guard.0 = None;
            let handle: Rc<dyn LiveStream> = Rc::new(StreamHandle(stream));
            Ok(Opened { handle, events })
        })
    }

    fn pick_format(&self, formats: &[LiveFormat], can: &EngineCapabilities) -> Option<LiveFormat> {
        formats
            .iter()
            .find(|format| match format {
                LiveFormat::WebRtc | LiveFormat::Pcm { .. } => true,
                LiveFormat::AirplayMirror { .. } => can.video,
                LiveFormat::Http { video, audio, .. } | LiveFormat::Hls { video, audio, .. } => {
                    (*video || *audio) && (!*video || can.video)
                }
            })
            .cloned()
    }
}

/// Stops a stream whose start failed or was given up.
struct StopGuard(Option<Rc<Stream>>);

impl Drop for StopGuard {
    fn drop(&mut self) {
        if let Some(stream) = self.0.take() {
            stream.stop_now();
        }
    }
}

enum Output {
    Http(Broadcaster),
    Hls(RefCell<HlsWindow>),
}

struct Settings {
    input: EngineInput,
    video: Option<VideoParams>,
    audio: Option<AudioParams>,
}

struct Stream {
    id: String,
    base: String,
    format: LiveFormat,
    /// The receiver takes a picture, sound.
    takes: (bool, bool),
    http: Rc<dyn HttpService>,
    options: LiveOptions,
    events: EventSender<LiveStreamEvent>,
    packager: RefCell<Packager>,
    output: Output,
    settings: RefCell<Settings>,
    mime: RefCell<String>,
    has_video: Cell<bool>,
    headers: Cell<u32>,
    dead: Cell<bool>,
    ended: Cell<bool>,
    url_count: Cell<u32>,
    /// A segment was completed, or the stream stopped.
    segments: Notify,
    stopped: Notify,
    pipeline: RefCell<Option<Rc<dyn Pipeline>>>,
    route: RefCell<Option<Lease>>,
    pump: RefCell<Option<Lease>>,
    hls_clients: RefCell<BTreeMap<IpAddr, Instant>>,
    /// Receivers that were handed the playlist URL and have not asked for anything since.
    hls_expected: RefCell<BTreeSet<IpAddr>>,
    hls_timer: RefCell<Option<Lease>>,
}

type Made = (
    Rc<Stream>,
    (PipelineSpec, mpsc::Receiver<MediaPacket>),
    EventStream<LiveStreamEvent>,
);

impl Stream {
    fn new(request: LiveStreamRequest, deps: &LiveDeps, options: LiveOptions) -> Result<Made> {
        let (takes, container, hls) = match request.format {
            LiveFormat::Http {
                container,
                video,
                audio,
            } => ((video, audio), container, false),
            LiveFormat::Hls {
                segments,
                video,
                audio,
            } => ((video, audio), segments, true),
            _ => {
                let text = "This format cannot be sent as a live stream.";
                return Err(error(ErrorCode::Invalid, text));
            }
        };
        let video = request.video.filter(|_| takes.0);
        let audio = request.audio.filter(|_| takes.1);
        let tracks = wanted_tracks(takes, &request.input, video, audio);
        if !tracks.video && !tracks.audio {
            return Err(error(ErrorCode::Invalid, "There is nothing to send."));
        }
        let (send, events) = events();
        let id = ids::new_id();
        let base = format!("/{}/{id}/", if hls { "hls" } else { "live" });
        let kind = match container {
            LiveContainer::Mp4 => Container::Mp4,
            LiveContainer::MpegTs => Container::Ts,
        };
        let aac = AacConfig::stereo(options.aac_sample_rate);
        let output = if hls {
            let window = HlsWindow::new(kind == Container::Mp4, options.hls);
            Output::Hls(RefCell::new(window))
        } else {
            let broadcaster = Broadcaster::new(send.clone());
            broadcaster.set_bitrate(bitrate(video, audio));
            Output::Http(broadcaster)
        };
        let (to, packets) = mpsc::channel(QUEUE);
        let spec = PipelineSpec {
            input: request.input.clone(),
            video,
            audio,
            output: PipelineOutput::Packets {
                to,
                key_frame_every: KEY_FRAME_EVERY,
            },
            paused: request.paused,
        };
        let stream = Rc::new(Self {
            id,
            base,
            format: request.format,
            takes,
            http: deps.http.clone(),
            options,
            events: send,
            packager: RefCell::new(Packager::new(kind, tracks, aac)),
            output,
            settings: RefCell::new(Settings {
                input: request.input,
                video,
                audio,
            }),
            mime: RefCell::new(String::new()),
            has_video: Cell::new(tracks.video),
            headers: Cell::new(0),
            dead: Cell::new(false),
            ended: Cell::new(false),
            url_count: Cell::new(0),
            segments: Notify::new(),
            stopped: Notify::new(),
            pipeline: RefCell::new(None),
            route: RefCell::new(None),
            pump: RefCell::new(None),
            hls_clients: RefCell::default(),
            hls_expected: RefCell::default(),
            hls_timer: RefCell::new(None),
        });
        stream.update_mime();
        let weak = Rc::downgrade(&stream);
        let handler: HttpHandler = Rc::new(move |request| {
            let stream = weak.upgrade();
            Box::pin(async move {
                match stream {
                    Some(stream) => {
                        stream.start_hls_timer();
                        Ok(stream.serve(request).await)
                    }
                    None => Ok(HttpReply::new(StatusCode::NOT_FOUND, Body::Empty)),
                }
            })
        });
        let route = deps.http.route(&stream.base, handler);
        *stream.route.borrow_mut() = Some(route);
        Ok((stream, (spec, packets), events))
    }

    fn container(&self) -> Option<LiveContainer> {
        match self.format {
            LiveFormat::Http { container, .. } => Some(container),
            _ => None,
        }
    }

    /// Waits until the packager made its first header.
    async fn first_header(
        &self,
        packets: &mut mpsc::Receiver<MediaPacket>,
        pipeline: &mut EventStream<PipelineEvent>,
    ) -> Result<()> {
        let mut open = true;
        loop {
            let stopped = self.stopped.notified();
            if self.dead.get() {
                return Err(error(ErrorCode::Cancelled, "The stream was stopped."));
            }
            tokio::select! {
                packet = packets.recv(), if open => match packet {
                    Some(packet) => {
                        self.process(packet);
                        if self.headers.get() > 0 {
                            return Ok(());
                        }
                    }
                    None => open = false,
                },
                event = pipeline.recv() => match event {
                    Some(PipelineEvent::Stopped(Some(cause))) => {
                        return Err(FarscreenError::new(cause.code, cause.message.clone()));
                    }
                    Some(PipelineEvent::Stopped(None)) => {
                        return Err(error(ErrorCode::Cancelled, "The stream was stopped."));
                    }
                    Some(event) => self.forward(event),
                    None => {
                        let text = "The capture stopped unexpectedly.";
                        return Err(error(ErrorCode::Internal, text));
                    }
                },
                () = stopped => {}
            }
        }
    }

    /// Passes statistics, player state and what is shown on.
    fn forward(&self, event: PipelineEvent) {
        match event {
            PipelineEvent::Stats(stats) => drop(self.events.send(LiveStreamEvent::Stats(stats))),
            PipelineEvent::Player(status) => {
                self.events.send(LiveStreamEvent::Player(status));
            }
            PipelineEvent::Shows(shown) => drop(self.events.send(LiveStreamEvent::Shows(shown))),
            _ => {}
        }
    }

    fn process(&self, packet: MediaPacket) {
        let items = self.packager.borrow_mut().push(packet);
        self.deliver(items);
    }

    fn deliver(&self, items: Vec<Item>) {
        for item in items {
            match item {
                Item::Header {
                    data,
                    compatible,
                    first,
                } => {
                    self.headers.set(self.headers.get() + 1);
                    self.update_mime();
                    match &self.output {
                        Output::Http(broadcaster) => {
                            broadcaster.set_header(data, compatible || first);
                        }
                        Output::Hls(window) => window.borrow_mut().header(data),
                    }
                }
                Item::Packet(packet) => match &self.output {
                    Output::Http(broadcaster) => broadcaster.push(&packet),
                    Output::Hls(window) => {
                        if window.borrow_mut().push(&packet) {
                            self.segments.notify_waiters();
                        }
                    }
                },
            }
        }
    }

    fn update_mime(&self) {
        let packager = self.packager.borrow();
        let tracks = packager.tracks();
        self.has_video.set(tracks.video);
        let mime = match (&self.output, self.container()) {
            (Output::Hls(_), _) => HLS_MIME.to_owned(),
            (_, Some(LiveContainer::MpegTs)) => "video/mp2t".to_owned(),
            _ => {
                let kind = if tracks.video { "video" } else { "audio" };
                let codecs = packager.codecs();
                if codecs.is_empty() {
                    format!("{kind}/mp4")
                } else {
                    format!("{kind}/mp4; codecs=\"{}\"", codecs.join(", "))
                }
            }
        };
        drop(packager);
        *self.mime.borrow_mut() = mime;
    }

    async fn serve(&self, request: HttpRequest) -> HttpReply {
        if self.dead.get() {
            return HttpReply::new(StatusCode::NOT_FOUND, Body::Empty);
        }
        let window = match &self.output {
            Output::Http(broadcaster) => {
                let mime = self.mime.borrow().clone();
                return broadcaster.handle(&request, &mime);
            }
            Output::Hls(window) => window,
        };
        if let Some(reply) = other_method(&request) {
            return reply;
        }
        let path = request.uri.path();
        let name = path.strip_prefix(&self.base).unwrap_or_default().to_owned();
        self.seen_hls_client(peer_address(&request));
        if name == "index.m3u8" {
            let get = request.method == Method::GET;
            if get {
                self.wait_for_segments(window).await;
            }
            let empty = window.borrow().size() == 0;
            if self.dead.get() || (get && empty) {
                let code = if self.dead.get() {
                    StatusCode::NOT_FOUND
                } else {
                    StatusCode::SERVICE_UNAVAILABLE
                };
                let mut reply = status(&request, code);
                put(&mut reply.headers, header::RETRY_AFTER, "1");
                return reply;
            }
            let playlist = window.borrow().playlist();
            return send_buffer(&request, playlist.into(), HLS_MIME, false);
        }
        let Some(file) = window.borrow().file(&name) else {
            return status(&request, StatusCode::NOT_FOUND);
        };
        let mime = if name.ends_with(".ts") {
            "video/mp2t"
        } else if self.has_video.get() {
            "video/mp4"
        } else {
            "audio/mp4"
        };
        send_buffer(&request, file, mime, true)
    }

    async fn wait_for_segments(&self, window: &RefCell<HlsWindow>) {
        let ready = || self.dead.get() || window.borrow().size() >= self.options.min_segments;
        let wait = async {
            loop {
                let completed = self.segments.notified();
                if ready() {
                    return;
                }
                completed.await;
            }
        };
        let _ = tokio::time::timeout(self.options.playlist_wait, wait).await;
    }

    fn seen_hls_client(&self, address: IpAddr) {
        self.events.send(LiveStreamEvent::Fetched(address));
        let mut clients = self.hls_clients.borrow_mut();
        let before = clients.len();
        clients.insert(address, Instant::now());
        let expected = self.hls_expected.borrow_mut().remove(&address);
        let count = clients.len();
        drop(clients);
        if count != before || expected {
            self.events.send(LiveStreamEvent::Clients(count));
        }
    }

    fn start_hls_timer(self: &Rc<Self>) {
        if self.hls_timer.borrow().is_some() || !matches!(self.output, Output::Hls(_)) {
            return;
        }
        let weak = Rc::downgrade(self);
        let timer = spawn_scoped("hls clients", async move {
            loop {
                tokio::time::sleep(HLS_CLIENT_CHECK).await;
                let Some(stream) = weak.upgrade() else {
                    return Ok(());
                };
                let mut clients = stream.hls_clients.borrow_mut();
                let before = clients.len();
                clients.retain(|_, at| at.elapsed() <= HLS_CLIENT_TTL);
                let count = clients.len();
                drop(clients);
                if count != before {
                    stream.events.send(LiveStreamEvent::Clients(count));
                }
            }
        });
        *self.hls_timer.borrow_mut() = Some(timer);
    }

    fn apply(&self, change: &PipelineChange) {
        let mut settings = self.settings.borrow_mut();
        if let Some(input) = &change.input {
            settings.input = input.clone();
        }
        if let Some(video) = change.video {
            settings.video = video.filter(|_| self.takes.0);
        }
        if let Some(audio) = change.audio {
            settings.audio = audio.filter(|_| self.takes.1);
        }
        let tracks = wanted_tracks(self.takes, &settings.input, settings.video, settings.audio);
        let kbps = bitrate(settings.video, settings.audio);
        drop(settings);
        if let Output::Http(broadcaster) = &self.output {
            broadcaster.set_bitrate(kbps);
        }
        let items = self.packager.borrow_mut().set_tracks(tracks);
        self.deliver(items);
        self.update_mime();
    }

    /// Ends everything at once and without a word.
    fn stop_now(&self) {
        if self.dead.replace(true) {
            return;
        }
        drop(self.pump.take());
        drop(self.pipeline.take());
        if let Output::Http(broadcaster) = &self.output {
            broadcaster.close();
        }
        self.segments.notify_waiters();
        self.stopped.notify_waiters();
        drop(self.route.take());
        drop(self.hls_timer.take());
    }

    /// The pipeline ended by itself.
    fn finish(&self, cause: Option<Rc<FarscreenError>>) {
        if self.dead.get() {
            return;
        }
        self.stop_now();
        self.end(cause);
    }

    fn end(&self, cause: Option<Rc<FarscreenError>>) {
        if !self.ended.replace(true) {
            self.events.send(LiveStreamEvent::Ended(cause));
        }
    }

    fn stop(&self) -> Task<()> {
        let pipeline = self.pipeline.take();
        self.stop_now();
        self.end(None);
        Box::pin(async move {
            if let Some(pipeline) = pipeline {
                pipeline.stop().await;
            }
        })
    }
}

fn bitrate(video: Option<VideoParams>, audio: Option<AudioParams>) -> u32 {
    video.map_or(0, |v| v.bitrate_kbps) + audio.map_or(0, |a| a.bitrate_kbps)
}

/// Feeds the packager and passes the pipeline's events on until it stops.
async fn pump(
    stream: Weak<Stream>,
    mut packets: mpsc::Receiver<MediaPacket>,
    mut pipeline: EventStream<PipelineEvent>,
) -> Result<()> {
    let mut open = true;
    loop {
        tokio::select! {
            packet = packets.recv(), if open => match packet {
                Some(packet) => match stream.upgrade() {
                    Some(stream) => stream.process(packet),
                    None => return Ok(()),
                },
                None => open = false,
            },
            event = pipeline.recv() => {
                let Some(stream) = stream.upgrade() else { return Ok(()) };
                match event {
                    Some(PipelineEvent::Stopped(cause)) => {
                        stream.finish(cause);
                        return Ok(());
                    }
                    Some(event) => stream.forward(event),
                    None => {
                        let text = "The capture stopped unexpectedly.";
                        stream.finish(Some(Rc::new(error(ErrorCode::Internal, text))));
                        return Ok(());
                    }
                }
            }
        }
    }
}

/// What the listener holds. Dropping it stops the stream.
struct StreamHandle(Rc<Stream>);

impl LiveStream for StreamHandle {
    fn id(&self) -> &str {
        &self.0.id
    }

    fn url_for(&self, remote: Option<IpAddr>) -> String {
        let stream = &self.0;
        let name = match stream.container() {
            None => {
                // A receiver that fetched recently is still a client: its next request counts anew.
                if let Some(remote) = remote {
                    stream.hls_expected.borrow_mut().insert(remote);
                }
                "index.m3u8".to_owned()
            }
            Some(container) => {
                // Receivers may cache by URL, so every load gets its own name.
                let count = stream.url_count.get() + 1;
                stream.url_count.set(count);
                let ext = match container {
                    LiveContainer::Mp4 => "mp4",
                    LiveContainer::MpegTs => "ts",
                };
                format!("stream-{count}.{ext}")
            }
        };
        format!("{}{}{name}", stream.http.base_url_for(remote), stream.base)
    }

    fn mime(&self) -> String {
        self.0.mime.borrow().clone()
    }

    fn is_hls(&self) -> bool {
        matches!(self.0.format, LiveFormat::Hls { .. })
    }

    fn has_video(&self) -> bool {
        self.0.has_video.get()
    }

    fn update(&self, change: PipelineChange) {
        if self.0.dead.get() {
            return;
        }
        let mut change = change;
        // Never ask the engine for what the receiver cannot take.
        if !self.0.takes.0 {
            change.video = change.video.map(|_| None);
        }
        if !self.0.takes.1 {
            change.audio = change.audio.map(|_| None);
        }
        self.0.apply(&change);
        let pipeline = self.0.pipeline.borrow().clone();
        if let Some(pipeline) = pipeline {
            pipeline.update(change);
        }
    }

    fn set_paused(&self, paused: bool) {
        let pipeline = self.0.pipeline.borrow().clone();
        if let Some(pipeline) = pipeline.filter(|_| !self.0.dead.get()) {
            pipeline.set_paused(paused);
        }
    }

    fn player(&self, action: PlayerAction) {
        let pipeline = self.0.pipeline.borrow().clone();
        if let Some(pipeline) = pipeline.filter(|_| !self.0.dead.get()) {
            pipeline.player(action);
        }
    }

    fn stop(&self) -> Task<()> {
        self.0.stop()
    }
}

impl Drop for StreamHandle {
    fn drop(&mut self) {
        self.0.stop_now();
        self.0.end(None);
    }
}
