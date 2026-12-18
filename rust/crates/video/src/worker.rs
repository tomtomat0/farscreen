//! The thread behind a pipeline. It paces, scales and encodes, follows the source, and moves on to
//! the next encoder when one fails.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crossbeam_channel::{Receiver, TryRecvError};
use windows::Win32::Media::MediaFoundation::IMFDXGIDeviceManager;
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
};

use crate::capture::{CaptureTarget, Picture, Subscription};
use crate::clock::Timestamp;
use crate::convert::{Converter, Still};
use crate::d3d::{Device, adapter_of, adapters};
use crate::encoder::{self, Encoder, EncoderInfo, EncoderSettings, OnUnit, Tag};
use crate::error::{Context, Result, VideoError};
use crate::geometry::{Size, output_size, size_drifted};
use crate::h264::ParsedUnit;
use crate::mf::{Runtime, device_manager};
use crate::pacing::{Pacer, Pacing};
use crate::pipeline::{
    AccessUnit, Counters, EncoderChoice, PipelineSpec, Sink, VideoEngine, VideoEvent, VideoParams,
};
use crate::signal::{PreciseTimer, Signal};

/// Black picture shown while there is no video source.
const BLANK: Size = Size::new(1280, 720);
/// How long to wait for a new source's first picture before showing black.
const FIRST_PICTURE: Duration = Duration::from_millis(1500);
/// How long a source must keep its new size before the stream follows it. Recorders and TVs
/// restart their decoder for that, so they wait longer.
const SETTLE_CONSTANT: Duration = Duration::from_millis(1500);
const SETTLE_LIVE: Duration = Duration::from_millis(300);
/// An encoder that takes or returns nothing for this long is given up.
const STALL: Duration = Duration::from_secs(3);
/// How often an encoder that used to work is opened again before the next one is tried.
const RETRIES: u32 = 2;
/// Failures further apart than this have nothing to do with each other.
const FORGIVE: Duration = Duration::from_secs(60);
/// How soon to look again when every texture is in use.
const RETRY_TEXTURE: Duration = Duration::from_millis(2);

pub(crate) enum Command {
    Source(Option<CaptureTarget>),
    Video(VideoParams),
    Paused(bool),
    Held(bool),
    KeyFrame,
    Stop,
}

/// Everything tied to one graphics device and one encoder. After a failure all of it is replaced.
/// Fields are dropped in order: the encoder first, the device last.
struct Route {
    encoder: Option<Encoder>,
    still: Option<Still>,
    converter: Option<Converter>,
    blank: Option<Arc<Picture>>,
    frozen: Option<Arc<Picture>>,
    capture: Option<Subscription>,
    manager: IMFDXGIDeviceManager,
    device: Arc<Device>,
}

struct Drift {
    to: Size,
    since: Timestamp,
}

pub(crate) struct Worker {
    engine: VideoEngine,
    spec: PipelineSpec,
    inbox: Receiver<Command>,
    signal: Arc<Signal>,
    timer: PreciseTimer,
    sink: Sink,
    counters: Arc<Counters>,

    /// Encoders to try. The first one is in use.
    candidates: VecDeque<EncoderInfo>,
    retries: u32,
    failed_at: Option<Timestamp>,

    pacer: Pacer,
    paused: bool,
    held: bool,
    /// The picture that `Route::still` shows.
    shown: Option<u64>,
    shown_time: Timestamp,
    /// The layout changed, so the still must be drawn again even if the picture is the same.
    redraw: bool,
    /// Output size, kept while the source changes shape until the new one has settled.
    locked: Option<Size>,
    drift: Option<Drift>,
    want_key: bool,
    last_key: Timestamp,
    last_time: Timestamp,
    source_since: Timestamp,
    source_closed: bool,
    blocked_since: Option<Timestamp>,
}

impl Worker {
    pub fn new(
        engine: VideoEngine,
        spec: PipelineSpec,
        inbox: Receiver<Command>,
        signal: Arc<Signal>,
        timer: PreciseTimer,
        sink: Sink,
        counters: Arc<Counters>,
    ) -> Self {
        let now = Timestamp::now();
        Self {
            pacer: Pacer::new(spec.pacing, spec.video.fps, now),
            engine,
            spec,
            inbox,
            signal,
            timer,
            sink,
            counters,
            candidates: VecDeque::new(),
            retries: 0,
            failed_at: None,
            paused: false,
            held: false,
            shown: None,
            shown_time: now,
            redraw: false,
            locked: None,
            drift: None,
            want_key: true,
            last_key: now,
            last_time: now,
            source_since: now,
            source_closed: false,
            blocked_since: None,
        }
    }

    pub fn run(mut self) {
        // A late wake-up is a late picture.
        let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL) };
        if let Err(err) = self.serve() {
            tracing::error!(%err, "video pipeline ended");
            self.emit(VideoEvent::Failed(err));
        }
    }

    /// Runs until the pipeline is stopped or no encoder is left.
    fn serve(&mut self) -> Result<()> {
        // Declared before the route, so that it outlives everything made with it.
        let _runtime = Runtime::enter()?;
        let mut route = None;
        self.find_candidates()?;
        let mut encoder = self.candidate("none found")?;
        loop {
            loop {
                match self.inbox.try_recv() {
                    Ok(Command::Stop) | Err(TryRecvError::Disconnected) => return Ok(()),
                    Ok(command) => self.handle(command, &mut route),
                    Err(TryRecvError::Empty) => break,
                }
            }
            if let Err(err) = self.step(&encoder, &mut route) {
                if self.should_move_on(&err, &encoder, route.take()) {
                    self.candidates.pop_front();
                }
                encoder = self.candidate(&err.to_string())?;
            }
        }
    }

    fn emit(&self, event: VideoEvent) {
        (self.sink.lock())(event);
    }

    fn find_candidates(&mut self) -> Result<()> {
        let adapters = adapters()?;
        let home = adapter_of(self.spec.source, &adapters).map(|adapter| adapter.id);
        self.candidates = encoder::list(&adapters, home).into();
        match &self.spec.encoder {
            EncoderChoice::Auto => {}
            EncoderChoice::Software => self.candidates.retain(|info| !info.is_hardware()),
            EncoderChoice::Named(name) => self.candidates.retain(|info| info.name.contains(name)),
        }
        Ok(())
    }

    /// The best encoder that has not failed yet.
    fn candidate(&self, last_error: &str) -> Result<EncoderInfo> {
        let first = self.candidates.front().cloned();
        first.ok_or_else(|| VideoError::NoEncoder(last_error.into()))
    }

    fn handle(&mut self, command: Command, route: &mut Option<Route>) {
        match command {
            Command::Source(source) => {
                self.spec.source = source;
                self.drift = None;
                if let Some(route) = route {
                    self.attach_source(route);
                }
            }
            Command::Video(video) => self.configure(video, route.as_mut()),
            Command::Paused(paused) if paused != self.paused => {
                self.paused = paused;
                if let Some(route) = route {
                    self.freeze(route);
                }
            }
            Command::Held(held) => self.held = held,
            Command::KeyFrame => self.want_key = true,
            Command::Paused(_) | Command::Stop => {}
        }
    }

    fn configure(&mut self, video: VideoParams, route: Option<&mut Route>) {
        let old = std::mem::replace(&mut self.spec.video, video);
        if old == video {
            return;
        }
        self.redraw = true;
        if (old.max_width, old.max_height) != (video.max_width, video.max_height) {
            self.locked = None;
            self.drift = None;
        }
        let Some(route) = route else {
            self.pacer.set_fps(video.fps);
            return;
        };
        if old.fps != video.fps {
            self.pacer.set_fps(video.fps);
            route.encoder = None;
            if let Some(subscription) = &route.capture {
                subscription.set_fps(video.fps);
            }
        } else if old.bitrate_kbps != video.bitrate_kbps
            && let Some(encoder) = &mut route.encoder
            && !encoder.set_bitrate(video.bitrate_kbps)
        {
            route.encoder = None;
        }
    }

    /// Keeps a copy of the current picture while paused; holding the original would leave the
    /// capture, which others may share, with one buffer less.
    fn freeze(&self, route: &mut Route) {
        route.frozen = None;
        if !self.paused {
            return;
        }
        let latest = route.capture.as_ref().and_then(|s| s.capture.latest());
        if let Some(picture) = latest {
            match picture.detach(&route.device) {
                Ok(copy) => route.frozen = Some(Arc::new(copy)),
                Err(err) => tracing::warn!(%err, "cannot keep the paused picture"),
            }
        }
    }

    /// Sends a picture if one is due, otherwise waits for that moment or for news.
    fn step(&mut self, info: &EncoderInfo, slot: &mut Option<Route>) -> Result<()> {
        let route = match slot {
            Some(route) => route,
            None => slot.insert(self.open_route(info)?),
        };
        if let Some(subscription) = &route.capture
            && subscription.capture.is_closed()
        {
            self.report_source_closed();
        }
        let now = Timestamp::now();
        if self.held {
            // An encoder without pictures is not stuck.
            self.blocked_since = None;
            self.timer
                .wait(&self.signal, now + Duration::from_millis(100));
            return match route.encoder.as_ref().and_then(Encoder::take_failure) {
                Some(err) => Err(err),
                None => Ok(()),
            };
        }
        let due = self.pacer.next(self.is_fresh(route) || self.want_key);
        if let Some(encoder) = &route.encoder {
            if let Some(err) = encoder.take_failure() {
                return Err(err);
            }
            if encoder.is_ready() {
                self.blocked_since = None;
            } else if now >= due {
                // The picture waits here, not in a queue: what leaves next is the newest one.
                let since = *self.blocked_since.get_or_insert_with(|| {
                    self.counters.delayed.fetch_add(1, Ordering::Relaxed);
                    now
                });
                if now.since(since) > STALL {
                    return Err(VideoError::EncoderStalled(encoder.info().name.clone()));
                }
                let check = now + Duration::from_millis(100);
                self.timer.wait(&self.signal, check);
                return Ok(());
            }
        }
        if now < due {
            self.timer.wait(&self.signal, due);
            return Ok(());
        }
        self.send(info, route, now)
    }

    /// There is a picture that has not been sent yet.
    fn is_fresh(&self, route: &Route) -> bool {
        if self.redraw || route.still.is_none() {
            return true;
        }
        let newest = match (&route.frozen, &route.capture) {
            (Some(frozen), _) => Some(frozen.id),
            (None, Some(subscription)) => subscription.capture.latest_id(),
            (None, None) => route.blank.as_ref().map(|blank| blank.id),
        };
        newest.is_some() && newest != self.shown
    }

    fn send(&mut self, info: &EncoderInfo, route: &mut Route, now: Timestamp) -> Result<()> {
        let picture = self.picture(route, now)?;
        if let Some(picture) = &picture {
            let size = self.layout(picture, now);
            self.open_encoder(info, route, size)?;
        }
        let fresh = picture
            .as_ref()
            .is_some_and(|picture| self.redraw || self.shown != Some(picture.id));
        let (Some(converter), Some(encoder)) = (&mut route.converter, &mut route.encoder) else {
            self.pacer.sent(now, false);
            return Ok(());
        };
        if !encoder.is_ready() {
            return Ok(()); // just opened; it signals when it wants the first picture
        }
        if let Some(picture) = &picture
            && (fresh || route.still.is_none())
        {
            // First let go of the old texture, so that it can be used again.
            route.still = None;
            route.still = converter.convert(picture, self.spec.video.underscan_percent)?;
            self.shown = Some(picture.id);
            self.shown_time = picture.time;
            self.redraw = route.still.is_none();
            if self.redraw {
                self.timer.wait(&self.signal, now + RETRY_TEXTURE);
                return Ok(());
            }
        }
        let Some(still) = &route.still else {
            self.pacer.sent(now, false);
            return Ok(()); // a new source, and nothing older to repeat
        };
        let interval = self.spec.key_frame_interval;
        let key = self.want_key || interval.is_some_and(|every| now.since(self.last_key) >= every);
        let time = now.max(Timestamp(self.last_time.0 + 1));
        let tag = Tag {
            time,
            picture_time: self.shown_time,
            repeated: !fresh,
        };
        let duration = Duration::from_secs(1) / self.spec.video.fps.max(1);
        encoder.encode(still, duration, tag, key)?;
        self.last_time = time;
        if key {
            self.want_key = false;
            self.last_key = now;
        }
        self.pacer.sent(now, fresh);
        Ok(())
    }

    /// The picture to show now; None while a new source has not delivered its first one.
    fn picture(&self, route: &mut Route, now: Timestamp) -> Result<Option<Arc<Picture>>> {
        if let Some(frozen) = &route.frozen {
            return Ok(Some(Arc::clone(frozen)));
        }
        if let Some(subscription) = &route.capture {
            if let Some(picture) = subscription.capture.latest() {
                return Ok(Some(picture));
            }
            // A black flash, or a stream that starts in the wrong size, would look broken.
            if now.since(self.source_since) < FIRST_PICTURE {
                return Ok(None);
            }
        }
        if route.blank.is_none() {
            route.blank = Some(Arc::new(Picture::black(&route.device, BLANK)?));
        }
        Ok(route.blank.clone())
    }

    /// Output size for this picture.
    fn layout(&mut self, picture: &Picture, now: Timestamp) -> Size {
        let video = &self.spec.video;
        let max = Size::new(video.max_width, video.max_height);
        let ideal = output_size(picture.size, max);
        if picture.blank {
            return self.locked.unwrap_or(ideal);
        }
        let Some(locked) = self.locked else {
            self.locked = Some(ideal);
            return ideal;
        };
        let (moved, settle) = match self.spec.pacing {
            Pacing::Constant => (size_drifted(locked, ideal), SETTLE_CONSTANT),
            Pacing::Live => (locked != ideal, SETTLE_LIVE),
        };
        if self.paused || !moved {
            self.drift = None;
            return locked;
        }
        match &self.drift {
            Some(drift) if drift.to == ideal => {
                if now.since(drift.since) < settle {
                    return locked;
                }
                tracing::info!(?ideal, "the source changed its shape, following it");
                self.drift = None;
                self.locked = Some(ideal);
                ideal
            }
            _ => {
                // Every change of size restarts the wait.
                self.drift = Some(Drift {
                    to: ideal,
                    since: now,
                });
                locked
            }
        }
    }

    fn open_route(&mut self, info: &EncoderInfo) -> Result<Route> {
        let adapters = adapters()?;
        let adapter = match info.adapter {
            Some(id) => adapters.iter().find(|adapter| adapter.id == id),
            None => adapter_of(self.spec.source, &adapters),
        };
        let adapter = adapter.context("find the graphics card")?;
        let device = self.engine.device(adapter)?;
        let mut route = Route {
            encoder: None,
            still: None,
            converter: None,
            blank: None,
            frozen: None,
            capture: None,
            manager: device_manager(&device)?,
            device,
        };
        self.shown = None;
        self.attach_source(&mut route);
        Ok(route)
    }

    fn attach_source(&mut self, route: &mut Route) {
        self.source_since = Timestamp::now();
        self.source_closed = false;
        let Some(target) = self.spec.source else {
            route.capture = None;
            return;
        };
        match self.engine.capture(&route.device, target) {
            Ok(capture) => {
                // With constant pacing the timer decides, and waking for pictures is a waste.
                let live = self.spec.pacing == Pacing::Live;
                let signal = live.then(|| Arc::clone(&self.signal));
                let fps = self.spec.video.fps;
                // The old share is given up last, so that a capture of the same source stays.
                route.capture = Some(capture.subscribe(signal, fps));
            }
            Err(err) => {
                tracing::warn!(%err, ?target, "cannot capture the source");
                route.capture = None;
                self.report_source_closed();
            }
        }
    }

    fn report_source_closed(&mut self) {
        if !std::mem::replace(&mut self.source_closed, true) {
            tracing::info!("the capture source is closed");
            self.emit(VideoEvent::SourceClosed);
        }
    }

    fn open_encoder(&mut self, info: &EncoderInfo, route: &mut Route, size: Size) -> Result<()> {
        if let Some(encoder) = &route.encoder
            && encoder.settings().size == size
        {
            return Ok(());
        }
        let video = &self.spec.video;
        // One session at a time: graphics cards allow only a few.
        route.encoder = None;
        if route.converter.as_ref().is_none_or(|c| c.output() != size) {
            route.still = None;
            route.converter = None;
            route.converter = Some(Converter::new(
                Arc::clone(&route.device),
                &route.manager,
                size,
                video.fps,
                Encoder::memory(info),
            )?);
        }
        let settings = EncoderSettings {
            size,
            fps: video.fps,
            bitrate_kbps: video.bitrate_kbps,
            profile: self.spec.profile,
            rate_control: self.spec.rate_control,
        };
        let encoder = Encoder::open(
            info,
            settings,
            &route.manager,
            Arc::clone(&self.signal),
            self.deliver(size),
        )?;
        tracing::info!(encoder = info.name, ?size, "video encoder opened");
        self.counters.width.store(size.width, Ordering::Relaxed);
        self.counters.height.store(size.height, Ordering::Relaxed);
        self.emit(VideoEvent::Started {
            encoder: encoder.info().clone(),
            width: size.width,
            height: size.height,
        });
        route.encoder = Some(encoder);
        self.want_key = true;
        self.blocked_since = None;
        Ok(())
    }

    /// What happens to finished pictures, on the encoder's thread.
    fn deliver(&self, size: Size) -> OnUnit {
        let (sink, counters) = (Arc::clone(&self.sink), Arc::clone(&self.counters));
        Box::new(move |unit: ParsedUnit, tag: Tag| {
            let encoded = Timestamp::now();
            let add = |counter: &AtomicU64, value| counter.fetch_add(value, Ordering::Relaxed);
            add(&counters.frames, 1);
            add(&counters.repeated, u64::from(tag.repeated));
            add(&counters.key_frames, u64::from(unit.key));
            add(&counters.bytes, unit.annex_b.len() as u64);
            (sink.lock())(VideoEvent::Frame(AccessUnit {
                time: tag.time,
                picture_time: tag.picture_time,
                encoded,
                key: unit.key,
                repeated: tag.repeated,
                config: unit.config,
                width: size.width,
                height: size.height,
                annex_b: unit.annex_b,
            }));
        })
    }

    /// After a failure everything is opened again. True when that should happen with the next
    /// encoder, because this one does not work or keeps failing.
    fn should_move_on(
        &mut self,
        err: &VideoError,
        info: &EncoderInfo,
        route: Option<Route>,
    ) -> bool {
        let now = Timestamp::now();
        tracing::warn!(%err, encoder = info.name, "video encoding failed");
        let worked = route
            .as_ref()
            .and_then(|route| route.encoder.as_ref())
            .is_some_and(Encoder::has_delivered);
        drop(route);
        if self.failed_at.is_none_or(|at| now.since(at) > FORGIVE) {
            self.retries = 0;
        }
        self.failed_at = Some(now);
        self.want_key = true;
        self.blocked_since = None;
        if worked && self.retries < RETRIES {
            self.retries += 1;
            // After a driver restart the card needs a moment.
            std::thread::sleep(Duration::from_millis(250));
            return false;
        }
        self.retries = 0;
        true
    }
}
