//! The thread behind a pipeline. It paces, scales and encodes, follows the source, and opens the
//! encoder again or moves on to the next one when it fails.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender, TryRecvError};

use crate::capture::{CaptureTarget, Picture, Subscription};
use crate::catalog::{self, EncoderInfo};
use crate::clock::Timestamp;
use crate::comeback::{Comeback, News};
use crate::convert::{Converter, Still};
use crate::device::{Device, adapter_of, adapter_with, adapters};
use crate::encoder::{Encoder, EncoderSettings, OnUnit, Tag};
use crate::error::{Context, Result, VideoError, catch};
use crate::faults::Spot;
use crate::feed::{Fed, FeedSubscription, Uploader};
use crate::geometry::{Size, output_size, size_drifted};
use crate::h264::ParsedUnit;
use crate::ladder::{Ladder, Load};
use crate::media::{DeviceManager, Runtime, device_manager};
use crate::pacing::{Moment, Pacer, Pacing};
use crate::pipeline::{
    AccessUnit, Counters, EncoderChoice, PipelineSource, PipelineSpec, Shape, Sink, VideoEngine,
    VideoEvent, VideoParams,
};
use crate::recovery::{Plan, Recovery, Situation};
use crate::signal::{FineTimer, PreciseTimer, Signal, raise_priority};
use crate::warm::Kit;

/// Black picture shown while there is no video source.
const BLANK: Size = Size::new(1280, 720);
/// How long to wait for a new source's first picture before showing black.
const FIRST_PICTURE: Duration = Duration::from_millis(1500);
/// The same after somebody has agreed to show something else: from then on the picture before goes by the
/// wrong name. Desktops usually need a fraction of this.
#[cfg(target_os = "linux")]
const CHOSEN_PICTURE: Duration = Duration::from_millis(500);
/// How long a source must keep its new size before the stream follows it. Recorders and TVs
/// restart their decoder for that, so they wait longer.
const SETTLE_CONSTANT: Duration = Duration::from_millis(1500);
const SETTLE_LIVE: Duration = Duration::from_millis(300);
/// An encoder that takes or returns nothing for this long is given up.
const STALL: Duration = Duration::from_secs(3);
/// The same for one that never gives its textures back. There are eight, and the encoder has
/// three pictures at most, so that is a failure and not a delay.
const STARVED: Duration = Duration::from_secs(1);
/// How soon to look again when every texture is in use. The encoder's signal usually comes first.
const RETRY_TEXTURE: Duration = Duration::from_millis(10);
/// How often to check whether the source has moved to a screen with another refresh rate.
const CHECK_RATE: Duration = Duration::from_secs(3);
/// Turns of the loop per second. Normal are two or three for every picture.
const MAX_TURNS: u32 = 2000;

pub(crate) enum Command {
    Source(Option<PipelineSource>),
    Video(VideoParams),
    Paused(bool),
    Held(bool),
    KeyFrame,
    /// The sender is dropped when everything is released.
    Suspend(Sender<()>),
    Resume,
    Stop,
}

/// Everything tied to one graphics device and one encoder. After a failure all of it is replaced.
/// Fields are dropped in order: the encoder first, the device last.
struct Route {
    encoder: Option<Encoder>,
    /// An encoder of an earlier pipeline, to be reworked for this one.
    spare: Option<Encoder>,
    still: Option<Still>,
    converter: Option<Converter>,
    blank: Option<Arc<Picture>>,
    frozen: Option<Arc<Picture>>,
    uploader: Uploader,
    capture: Option<Subscription>,
    feed: Option<FeedSubscription>,
    manager: DeviceManager,
    device: Arc<Device>,
    _timer: Option<FineTimer>,
}

struct Drift {
    to: Size,
    since: Timestamp,
}

/// A paused picture in ordinary memory, while there is no graphics device to hold it.
struct Keepsake {
    size: Size,
    pixels: Vec<u8>,
    /// Of the picture, which stays the same while it is repeated.
    time: Timestamp,
}

/// The picture of a running capture, and the device it is on.
pub(crate) type Taken = (Arc<Picture>, Arc<Device>);

pub(crate) struct Worker {
    engine: VideoEngine,
    spec: PipelineSpec,
    inbox: Receiver<Command>,
    signal: Arc<Signal>,
    timer: PreciseTimer,
    sink: Sink,
    counters: Arc<Counters>,

    /// Encoders of this computer, best first. Empty when they have to be looked up (again).
    lineup: Vec<EncoderInfo>,
    current: Option<EncoderInfo>,
    /// The only encoder to consider, while it gets its chance to recover. These are names, as a
    /// graphics card has a new id after a driver update.
    stick_to: Option<String>,
    worked: Vec<String>,
    given_up: Vec<String>,
    recovery: Recovery,
    retry_at: Option<Timestamp>,
    comeback: Option<Comeback>,
    /// Waits for the next route.
    kit: Option<Kit>,

    pacer: Pacer,
    ladder: Ladder,
    spin: SpinGuard,
    paused: bool,
    held: bool,
    suspended: bool,
    /// Kept until a picture has been sent from it, which covers a failure while reopening.
    keepsake: Option<Keepsake>,
    /// What a pipeline that starts paused shows, if not black.
    begin_with: Option<Taken>,
    /// A paused picture of a feed. Not tied to any graphics device, so it is not in the route.
    frozen_fed: Option<Arc<Fed>>,
    /// The last picture of a feed that was sent, and one that could not be read.
    fed_sent: Option<u64>,
    unusable: Option<u64>,
    /// The picture that `Route::still` shows.
    shown: Option<u64>,
    shown_time: Timestamp,
    /// The layout changed, so the still must be drawn again even if the picture is the same.
    redraw: bool,
    /// The encoder did not take a new bitrate.
    stale: bool,
    /// Full output size, kept while the source changes shape until the new one has settled.
    locked: Option<Size>,
    drift: Option<Drift>,
    want_key: bool,
    last_key: Timestamp,
    /// Time of the last picture that was sent, and when that was.
    last: Option<(Timestamp, Timestamp)>,
    source_since: Timestamp,
    source_closed: bool,
    /// The desktop shares the source of now, and that has been reported.
    #[cfg(target_os = "linux")]
    source_shared: bool,
    /// A picture that is paused comes from the source before, and goes once the desktop shares this one.
    #[cfg(target_os = "linux")]
    outdated: bool,
    /// The user has ended the source or did not allow it, and is not asked again.
    dismissed: bool,
    blocked_since: Option<Timestamp>,
    starved_since: Option<Timestamp>,
    rate_checked: Timestamp,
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
            ladder: Ladder::new(spec.pacing == Pacing::Constant),
            engine,
            spec,
            inbox,
            signal,
            timer,
            sink,
            counters,
            lineup: Vec::new(),
            current: None,
            stick_to: None,
            worked: Vec::new(),
            given_up: Vec::new(),
            recovery: Recovery::default(),
            retry_at: None,
            comeback: None,
            kit: None,
            spin: SpinGuard::new(now),
            paused: false,
            held: false,
            suspended: false,
            keepsake: None,
            begin_with: None,
            frozen_fed: None,
            fed_sent: None,
            unusable: None,
            shown: None,
            shown_time: now,
            redraw: false,
            stale: false,
            locked: None,
            drift: None,
            want_key: true,
            last_key: now,
            last: None,
            source_since: now,
            source_closed: false,
            #[cfg(target_os = "linux")]
            source_shared: false,
            #[cfg(target_os = "linux")]
            outdated: false,
            dismissed: false,
            blocked_since: None,
            starved_since: None,
            rate_checked: now,
        }
    }

    /// For a start that is paused.
    pub fn showing(mut self, begin_with: Option<Taken>, shape: Option<Shape>) -> Self {
        self.begin_with = begin_with;
        if let Some(Shape { full, ladder }) = shape {
            self.locked = Some(full);
            self.ladder = ladder;
            self.ladder.restart();
        }
        self
    }

    pub fn run(mut self) {
        raise_priority();
        let result = catch("the video thread", || self.serve()).and_then(|result| result);
        if let Err(err) = result {
            tracing::error!(%err, "video pipeline ended");
            self.sink.call_last(VideoEvent::Failed(err));
        }
    }

    /// Runs until the pipeline is stopped or no encoder is left.
    fn serve(&mut self) -> Result<()> {
        // Declared before the route, so that it outlives everything made with it.
        let _runtime = Runtime::enter()?;
        let mut route = None;
        loop {
            // In standby there is nothing to wake for but a command, however long it lasts.
            let command = match self.suspended {
                true => self.inbox.recv().map_err(|_| TryRecvError::Disconnected),
                false => self.inbox.try_recv(),
            };
            match command {
                Ok(Command::Stop) | Err(TryRecvError::Disconnected) => break,
                Ok(command) => {
                    self.handle(command, &mut route);
                    continue;
                }
                Err(TryRecvError::Empty) => {}
            }
            if let Some(err) = self.sink.take_panic() {
                return Err(err);
            }
            self.spin.check();
            if let Some(at) = self.retry_at {
                if Timestamp::now() < at {
                    self.timer.wait(&self.signal, at);
                    continue;
                }
                self.retry_at = None;
            }
            self.check_comeback(&mut route);
            if let Err(err) = self.step(&mut route) {
                self.recover(err, &mut route)?;
            }
        }
        if let Some(route) = route {
            self.hand_back(route);
        }
        Ok(())
    }

    fn emit(&self, event: VideoEvent) {
        // The loop above notices a panic.
        let _ = self.sink.call(event);
    }

    fn target(&self) -> Option<CaptureTarget> {
        self.spec.source.as_ref().and_then(PipelineSource::target)
    }

    /// The best encoder that has not been given up.
    fn choose_encoder(&mut self) -> Result<EncoderInfo> {
        if self.lineup.is_empty() {
            let adapters = adapters()?;
            let home = adapter_of(self.target(), &adapters).map(|adapter| adapter.id);
            self.lineup = catalog::encoders(&adapters, home);
            match &self.spec.encoder {
                EncoderChoice::Auto => {}
                EncoderChoice::Software => self.lineup.retain(|info| !info.is_hardware()),
                EncoderChoice::Named(name) => self.lineup.retain(|info| info.name.contains(name)),
            }
        }
        let found = self.lineup.iter().find(|info| match &self.stick_to {
            Some(name) => info.name == *name,
            None => !self.given_up.contains(&info.name),
        });
        let found = found.cloned().ok_or_else(|| {
            let name = self.stick_to.as_deref().unwrap_or("every encoder");
            catalog::gone(name)
        })?;
        self.current = Some(found.clone());
        Ok(found)
    }

    fn handle(&mut self, command: Command, route: &mut Option<Route>) {
        match command {
            Command::Source(source) => {
                #[cfg(target_os = "linux")]
                let before = self.target();
                self.spec.source = source;
                self.drift = None;
                self.dismissed = false;
                if let Some(route) = route {
                    self.attach_source(route);
                }
                #[cfg(target_os = "linux")]
                {
                    // Not when it comes back to what it showed.
                    let asks = |route: &Route| {
                        (route.capture.as_ref()).is_some_and(|s| s.capture.is_asking())
                    };
                    self.outdated = matches!(self.target(), Some(CaptureTarget::Portal(_)))
                        && (self.target() != before || route.as_ref().is_some_and(asks));
                }
            }
            Command::Video(video) => self.configure(video, route.as_mut()),
            Command::Paused(paused) if paused != self.paused => {
                self.paused = paused;
                self.keepsake = None;
                self.freeze(route.as_mut());
            }
            Command::Held(held) => {
                self.held = held;
                self.ladder.restart();
            }
            Command::KeyFrame => self.want_key = true,
            Command::Suspend(working) => {
                self.suspended = true;
                self.leave(route);
                self.kit = None;
                // Its thread may go on for a moment; the caller waits for that.
                self.comeback = None;
                if let Some(PipelineSource::Frames(feed)) = &self.spec.source {
                    feed.settle();
                }
                if let Some(frozen) = self.frozen_fed.take() {
                    self.frozen_fed = frozen.settled().ok();
                }
                drop(working);
            }
            Command::Resume if self.suspended => {
                self.suspended = false;
                // A new beginning, also for a graphics card that was given up.
                catalog::forget();
                self.lineup.clear();
                self.given_up.clear();
                self.stick_to = None;
                self.retry_at = None;
                self.recovery = Recovery::default();
                self.begin_again();
            }
            Command::Paused(_) | Command::Resume | Command::Stop => {}
        }
    }

    /// After a gap in the stream.
    fn begin_again(&mut self) {
        self.want_key = true;
        self.blocked_since = None;
        self.starved_since = None;
        self.stale = false;
        self.pacer.restart(Timestamp::now());
        self.ladder.restart();
    }

    fn configure(&mut self, video: VideoParams, route: Option<&mut Route>) {
        let old = std::mem::replace(&mut self.spec.video, video);
        if (old.max_width, old.max_height) != (video.max_width, video.max_height) {
            self.locked = None;
            self.drift = None;
            self.redraw = true;
        }
        if old.underscan_percent != video.underscan_percent {
            self.redraw = true;
        }
        if old.fps != video.fps {
            self.pacer.set_fps(video.fps);
        }
        let Some(route) = route else { return };
        if old.fps != video.fps {
            // The encoder starts anew for this, and then takes the bitrate as well.
            self.redraw = true;
            if let Some(subscription) = &route.capture {
                subscription.set_fps(video.fps);
            }
        } else if old.bitrate_kbps != video.bitrate_kbps
            && let Some(encoder) = &mut route.encoder
            && !encoder.set_bitrate(video.bitrate_kbps)
        {
            self.stale = true;
        }
    }

    /// Keeps a copy of the current picture while paused; holding the original would leave the
    /// capture, which others may share, with one buffer less. A fed picture is kept as it is.
    fn freeze(&mut self, route: Option<&mut Route>) {
        #[cfg(target_os = "linux")]
        {
            self.outdated = false;
        }
        self.frozen_fed = None;
        let mut captured = false;
        if let Some(route) = route {
            route.frozen = None;
            let latest = route.capture.as_ref().and_then(|s| s.capture.latest());
            if let Some(picture) = latest.filter(|_| self.paused) {
                match picture.detach(&route.device) {
                    Ok(copy) => route.frozen = Some(Arc::new(copy)),
                    Err(err) => tracing::warn!(%err, "cannot keep the paused picture"),
                }
            }
            captured = route.frozen.is_some();
        }
        if let Some(PipelineSource::Frames(feed)) = &self.spec.source
            && self.paused
            && !captured
        {
            self.frozen_fed = feed.latest();
        }
    }

    /// Remembers that an encoder has worked, before it is closed or reworked.
    fn note_worked(&mut self, route: &Route) {
        if let Some(encoder) = &route.encoder
            && encoder.has_delivered()
            && !self.worked.contains(&encoder.info().name)
        {
            self.worked.push(encoder.info().name.clone());
        }
    }

    /// Lets go of the graphics card, but not of a paused picture. If that cannot be read, an older
    /// copy is still better than black.
    fn leave(&mut self, route: &mut Option<Route>) {
        let Some(route) = route.take() else {
            return;
        };
        self.note_worked(&route);
        self.counters.asking.store(false, Ordering::Relaxed);
        if let Some(frozen) = &route.frozen {
            let (size, time) = (frozen.size, frozen.time);
            match frozen.read(&route.device) {
                Ok(pixels) => self.keepsake = Some(Keepsake { size, pixels, time }),
                // The stream will show black instead.
                Err(err) => tracing::warn!(%err, "the paused picture is lost"),
            }
        }
        self.shown = None;
    }

    /// Leaves a working encoder to the next pipeline, also one that this pipeline got from an
    /// earlier one and never used.
    fn hand_back(&self, mut route: Route) {
        let Some(mut encoder) = route.encoder.take().or_else(|| route.spare.take()) else {
            return;
        };
        encoder.mute();
        let usable = encoder.can_rework()
            && encoder.has_delivered()
            && !route.device.is_lost()
            && encoder.quiet().is_ok();
        let runtime = usable.then(Runtime::enter).and_then(Result::ok);
        let kit = runtime.map(|runtime| Kit {
            encoder,
            manager: route.manager.clone(),
            device: Arc::clone(&route.device),
            _runtime: runtime,
        });
        drop(route);
        if let Some(kit) = kit {
            self.engine.warm().put(kit);
        }
    }

    /// Sends a picture if one is due, otherwise waits for that moment or for news.
    fn step(&mut self, slot: &mut Option<Route>) -> Result<()> {
        let route = match slot {
            Some(route) => route,
            None => {
                let info = self.choose_encoder()?;
                slot.insert(self.open_route(&info)?)
            }
        };
        let now = Timestamp::now();
        if let Some(Subscription { capture, .. }) = &route.capture {
            let asking = capture.is_asking();
            self.counters.asking.store(asking, Ordering::Relaxed);
            if asking {
                // The wait for the first picture begins with the answer.
                self.source_since = now;
            }
            if capture.is_closed() {
                self.report_source_closed(capture.failure());
            } else {
                #[cfg(target_os = "linux")]
                if !asking && !self.source_shared {
                    let share = capture.share();
                    self.source_shared = true;
                    self.report_source_shared(share);
                }
                if now.since(self.rate_checked) > CHECK_RATE {
                    self.rate_checked = now;
                    capture.limit_rate();
                }
            }
        }
        if let Some(err) = route.encoder.as_ref().and_then(Encoder::take_failure) {
            return Err(err);
        }
        if self.held {
            // An encoder without pictures is not stuck.
            self.blocked_since = None;
            let check = now + Duration::from_millis(100);
            self.timer.wait(&self.signal, check);
            return Ok(());
        }
        self.adapt_size(now);
        let urgent = self.want_key || self.redraw || self.stale || route.still.is_none();
        let due = self.pacer.next(self.fresh(route), urgent);
        if let Some(encoder) = &route.encoder {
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
        self.send(route, now)
    }

    /// When the newest picture was drawn, if it has not been sent yet.
    fn fresh(&self, route: &Route) -> Option<Timestamp> {
        let (id, drawn) = match (&route.frozen, &self.frozen_fed) {
            (Some(frozen), _) => (frozen.id, frozen.time),
            (None, Some(fed)) => (fed.id, fed.time()),
            _ if self.paused => return None,
            _ => match (&route.capture, &route.feed) {
                (Some(subscription), _) => subscription.capture.newest()?,
                (None, Some(subscription)) => {
                    let fed = subscription.feed.latest()?;
                    (fed.id, fed.time())
                }
                (None, None) => return None,
            },
        };
        (Some(id) != self.shown && Some(id) != self.unusable).then_some(drawn)
    }

    fn send(&mut self, route: &mut Route, now: Timestamp) -> Result<()> {
        let picture = self.picture(route, now)?;
        if let Some(picture) = &picture {
            let full = self.layout(picture, now);
            let ladder = self.ladder.clone();
            *self.counters.shape.lock() = self.locked.map(|full| Shape { full, ladder });
            self.open_encoder(route, self.ladder.size(full))?;
        }
        let step = match &route.capture {
            Some(subscription) => subscription.capture.step(),
            None => Duration::ZERO,
        };
        let new = picture
            .as_ref()
            .filter(|picture| self.shown != Some(picture.id));
        let moment = |new: &Arc<Picture>| Moment {
            drawn: new.time,
            arrived: new.arrived,
        };
        let fresh = new.filter(|picture| !picture.blank).map(moment);
        let changed = new.is_some() || self.redraw && picture.is_some();
        // A feed brings its own times, and what is no new picture of it continues them.
        let feeds = self.feeds();
        let new_fed = (picture.as_ref())
            .filter(|picture| feeds && !picture.blank && Some(picture.id) != self.fed_sent);
        let wanted = match feeds {
            true => new_fed.map(|picture| picture.time),
            false => Some(now),
        };
        let (Some(converter), Some(encoder)) = (&mut route.converter, &mut route.encoder) else {
            self.pacer.sent(now, None, step);
            return Ok(());
        };
        if !encoder.is_ready() {
            return Ok(()); // just opened; it signals when it wants the first picture
        }
        if let Some(picture) = &picture
            && (changed || route.still.is_none())
        {
            // First let go of the old texture, so that it can be used again.
            route.still = None;
            if !self.engine.faults().no_textures() {
                route.still = converter.convert(picture, self.spec.video.underscan_percent)?;
            }
            self.shown_time = picture.time;
            self.redraw = route.still.is_none();
            if self.redraw {
                let since = *self.starved_since.get_or_insert(now);
                if now.since(since) > STARVED {
                    return Err(VideoError::EncoderStalled(encoder.info().name.clone()));
                }
                self.timer.wait(&self.signal, now + RETRY_TEXTURE);
                return Ok(());
            }
            self.starved_since = None;
            self.shown = Some(picture.id);
        }
        let Some(still) = &route.still else {
            self.pacer.sent(now, None, step);
            return Ok(()); // a new source, and nothing older to repeat
        };
        let interval = self.spec.key_frame_interval;
        let key = self.want_key || interval.is_some_and(|every| now.since(self.last_key) >= every);
        let time = next_time(self.last, wanted, now);
        let tag = Tag {
            time,
            picture_time: self.shown_time,
            repeated: !changed,
        };
        let duration = Duration::from_secs(1) / self.spec.video.fps.max(1);
        let hardware = encoder.info().is_hardware();
        self.engine.faults().check(Spot::Encode { hardware })?;
        encoder.encode(still, duration, tag, key)?;
        self.last = Some((time, now));
        // The paused picture is on the card again and can be read back from there.
        if route.frozen.is_some() {
            self.keepsake = None;
        }
        if let Some(picture) = new_fed {
            self.fed_sent = Some(picture.id);
        }
        if key {
            self.want_key = false;
            self.last_key = now;
        }
        self.pacer.sent(now, fresh, step);
        Ok(())
    }

    /// Pictures come from a feed, or a paused one is shown.
    fn feeds(&self) -> bool {
        self.frozen_fed.is_some()
            || matches!(self.spec.source, Some(PipelineSource::Frames(_))) && !self.paused
    }

    /// The picture to show now; None while a new source has not delivered its first one, and
    /// when the newest fed picture cannot be read.
    fn picture(&mut self, route: &mut Route, now: Timestamp) -> Result<Option<Arc<Picture>>> {
        let patience = FIRST_PICTURE;
        // At a start there is no other picture that could stay.
        #[cfg(target_os = "linux")]
        let patience = match self.target().and_then(CaptureTarget::choice) {
            Some(_) if route.still.is_some() => CHOSEN_PICTURE,
            _ => patience,
        };
        #[cfg(target_os = "linux")]
        if self.outdated && self.source_shared && now.since(self.source_since) >= patience {
            self.outdated = false;
            route.frozen = None;
            self.frozen_fed = None;
            self.keepsake = None;
        }
        if let Some(frozen) = &route.frozen {
            return Ok(Some(Arc::clone(frozen)));
        }
        let fed = match (&self.frozen_fed, &route.feed) {
            (Some(frozen), _) => Some(Arc::clone(frozen)),
            (None, Some(subscription)) if !self.paused => subscription.feed.latest(),
            _ => None,
        };
        if let Some(fed) = fed.filter(|fed| Some(fed.id) != self.unusable) {
            match route.uploader.show(&route.device, &fed) {
                Ok(picture) => return Ok(Some(picture)),
                Err(err) if route.device.is_lost() => return Err(err),
                Err(err) => {
                    // The producer's own device may be gone.
                    if self.unusable.is_none() {
                        tracing::warn!(%err, "cannot show a picture of the producer");
                    }
                    self.unusable = Some(fed.id);
                }
            }
        }
        // The last good picture stays.
        if self.unusable.is_some() && route.still.is_some() {
            return Ok(None);
        }
        let latest = (route.capture.as_ref()).and_then(|s| s.capture.latest());
        if !self.paused && latest.is_some() {
            return Ok(latest);
        }
        // A black flash, or a stream that starts in the wrong size, would look broken.
        let waiting = match self.paused {
            true => route.capture.is_some() && latest.is_none() && route.still.is_none(),
            false => route.capture.is_some() || route.feed.is_some(),
        };
        if waiting && now.since(self.source_since) < patience {
            return Ok(None);
        }
        // Paused without a picture to show: black, never what is on the screen now. Only its size, so that
        // the stream need not change when it goes on.
        if route.blank.is_none() {
            let size = latest.map_or(BLANK, |picture| picture.size);
            route.blank = Some(Arc::new(Picture::black(&route.device, size)?));
        }
        Ok(route.blank.clone())
    }

    /// Full output size for this picture, before any reduction for a low bitrate.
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

    /// Makes the picture smaller or larger to suit the bitrate.
    fn adapt_size(&mut self, now: Timestamp) {
        let Some(full) = self.locked else { return };
        let load = Load {
            full,
            fps: self.spec.video.fps,
            kbps: self.spec.video.bitrate_kbps,
            bytes: self.counters.bytes.load(Ordering::Relaxed),
        };
        if self.ladder.update(now, load) {
            let size = self.ladder.size(full);
            tracing::info!(?size, kbps = load.kbps, "new picture size for this bitrate");
            self.redraw = true;
        }
    }

    fn open_route(&mut self, info: &EncoderInfo) -> Result<Route> {
        let started = Timestamp::now();
        let adapters = adapters()?;
        let adapter = match info.adapter {
            Some(id) => adapter_with(id, &adapters),
            None => adapter_of(self.target(), &adapters),
        };
        let adapter = adapter.context("find the graphics card")?;
        let kit = self.kit.take().filter(|kit| kit.encoder.info() == info);
        let kit = kit.or_else(|| self.engine.warm().take(info));
        let device = self.engine.device(adapter)?;
        // Captures are shared through the device, so there must be only one.
        let kit = kit.filter(|kit| Arc::ptr_eq(&kit.device, &device));
        let (manager, spare) = match kit {
            Some(kit) => (kit.manager, Some(kit.encoder)),
            None => (device_manager(&device)?, None),
        };
        let warm = spare.is_some();
        let mut route = Route {
            encoder: None,
            spare,
            still: None,
            converter: None,
            blank: None,
            frozen: None,
            uploader: Uploader::default(),
            capture: None,
            feed: None,
            manager,
            device,
            _timer: info.is_hardware().then(FineTimer::start),
        };
        self.shown = None;
        if let Some((picture, on)) = self.begin_with.take()
            && self.paused
        {
            // Through ordinary memory, as this pipeline may use another graphics card.
            let (size, time) = (picture.size, picture.time);
            match picture.read(&on) {
                Ok(pixels) => self.keepsake = Some(Keepsake { size, pixels, time }),
                Err(err) => tracing::warn!(%err, "cannot take over the paused picture"),
            }
        }
        if self.paused
            && let Some(Keepsake { size, pixels, time }) = &self.keepsake
        {
            let mut frozen = Picture::from_pixels(&route.device, *size, pixels)?;
            frozen.time = *time;
            route.frozen = Some(Arc::new(frozen));
        }
        self.attach_source(&mut route);
        let took = Timestamp::now().since(started);
        tracing::debug!(?took, warm, "graphics device and capture ready");
        Ok(route)
    }

    fn attach_source(&mut self, route: &mut Route) {
        let now = Timestamp::now();
        self.source_since = now;
        self.counters.asking.store(false, Ordering::Relaxed);
        // What was dismissed has been reported.
        self.source_closed = self.dismissed;
        #[cfg(target_os = "linux")]
        {
            self.source_shared = false;
        }
        self.unusable = None;
        let fed = matches!(self.spec.source, Some(PipelineSource::Frames(_)));
        self.pacer.follow_producer(fed, now);
        let target = match &self.spec.source {
            None => {
                route.capture = None;
                route.feed = None;
                return;
            }
            Some(PipelineSource::Frames(feed)) => {
                // The new one first, so that a feed shown again gets no gap.
                route.feed = Some(feed.subscribe(Arc::clone(&self.signal)));
                route.capture = None;
                return;
            }
            Some(PipelineSource::Capture(target)) => *target,
        };
        route.feed = None;
        if self.dismissed {
            route.capture = None;
            return;
        }
        match self.engine.capture(&route.device, target) {
            Ok(capture) => {
                *self.counters.capture_failure.lock() = None;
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
                // A source that is gone is known only by failing to open it.
                let refused = !matches!(err, VideoError::SourceGone);
                self.report_source_closed(refused.then_some(err));
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn report_source_shared(&self, share: Option<crate::portal::Share>) {
        let choice = self.target().and_then(CaptureTarget::choice);
        // Without a share it has just ended, which is reported next.
        if let Some((choice, share)) = choice.zip(share) {
            self.emit(VideoEvent::SourceShared(choice, share));
        }
    }

    /// `failure` is the error of a capture that the system refused, `None` when the source is gone.
    fn report_source_closed(&mut self, failure: Option<VideoError>) {
        // Opening it again after a failure of the encoder could ask the user once more.
        #[cfg(target_os = "linux")]
        if self.target().and_then(CaptureTarget::choice).is_some() {
            self.dismissed = true;
        }
        *self.counters.capture_failure.lock() = failure;
        self.counters.asking.store(false, Ordering::Relaxed);
        if !std::mem::replace(&mut self.source_closed, true) {
            tracing::info!("the capture source is closed");
            self.emit(VideoEvent::SourceClosed);
        }
    }

    fn settings(&self, size: Size) -> EncoderSettings {
        EncoderSettings {
            size,
            fps: self.spec.video.fps,
            bitrate_kbps: self.spec.video.bitrate_kbps,
            profile: self.spec.profile,
            rate_control: self.spec.rate_control,
        }
    }

    /// Makes sure that the encoder has this size and the settings of now.
    fn open_encoder(&mut self, route: &mut Route, size: Size) -> Result<()> {
        let settings = self.settings(size);
        if let Some(encoder) = &route.encoder
            && encoder.settings().same_format(&settings)
            && !self.stale
        {
            return Ok(());
        }
        let info = self.current.clone().context("choose an encoder")?;
        let started = Timestamp::now();
        let same_format = route
            .encoder
            .as_ref()
            .is_some_and(|encoder| encoder.settings().same_format(&settings));
        self.note_worked(route);
        // One session at a time: graphics cards allow only a few.
        let old = route.encoder.take().or_else(|| route.spare.take());
        let hardware = info.is_hardware();
        self.engine.faults().check(Spot::Open { hardware })?;
        let reworked = old.and_then(|mut encoder| {
            let (signal, deliver) = (Arc::clone(&self.signal), self.deliver(size));
            match encoder.rework(settings, signal, deliver) {
                Ok(()) => Some(encoder),
                Err(err) => {
                    tracing::debug!(%err, "opening a new encoder instead");
                    None
                }
            }
        });
        if route.converter.as_ref().is_none_or(|c| c.output() != size) {
            route.still = None;
            route.converter = None;
            route.converter = Some(Converter::new(
                Arc::clone(&route.device),
                &route.manager,
                size,
                settings.fps,
                Encoder::memory(&info),
            )?);
        }
        let reused = reworked.is_some();
        let encoder = match reworked {
            Some(encoder) => encoder,
            None => Encoder::open(
                &info,
                settings,
                &route.manager,
                Arc::clone(&self.signal),
                self.deliver(size),
            )?,
        };
        route.encoder = Some(encoder);
        let took = Timestamp::now().since(started);
        tracing::info!(
            encoder = info.name,
            ?size,
            ?took,
            reused,
            "video encoder ready"
        );
        self.counters.width.store(size.width, Ordering::Relaxed);
        self.counters.height.store(size.height, Ordering::Relaxed);
        if !(reused && same_format) {
            self.emit(VideoEvent::Started {
                encoder: info,
                width: size.width,
                height: size.height,
            });
        }
        self.want_key = true;
        self.stale = false;
        self.blocked_since = None;
        Ok(())
    }

    /// What happens to finished pictures, on the encoder's thread.
    fn deliver(&self, size: Size) -> OnUnit {
        let (sink, counters) = (Arc::clone(&self.sink), Arc::clone(&self.counters));
        let signal = Arc::clone(&self.signal);
        Box::new(move |unit: ParsedUnit, tag: Tag| {
            let encoded = Timestamp::now();
            let add = |counter: &AtomicU64, value| counter.fetch_add(value, Ordering::Relaxed);
            add(&counters.frames, 1);
            add(&counters.repeated, u64::from(tag.repeated));
            add(&counters.key_frames, u64::from(unit.key));
            add(&counters.bytes, unit.annex_b.len() as u64);
            let sent = sink.call(VideoEvent::Frame(AccessUnit {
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
            if sent.is_err() {
                signal.set(); // so that the worker ends the pipeline at once
            }
        })
    }

    /// After a failure everything is opened again, with the same encoder or with the next one.
    fn recover(&mut self, err: VideoError, route: &mut Option<Route>) -> Result<()> {
        let info = self.current.clone();
        let name = info.as_ref().map(|info| info.name.clone());
        let name = name.unwrap_or_default();
        #[cfg(target_os = "linux")]
        let err = match err {
            // Nothing but the computer holds up one in software. Where others are late, it holds up all.
            VideoError::EncoderStalled(name)
                if info.as_ref().is_some_and(|i| !i.is_hardware()) || catalog::busy().is_some() =>
            {
                VideoError::Busy(name)
            }
            err => err,
        };
        tracing::warn!(%err, encoder = name, "video encoding failed");
        self.counters.restarts.fetch_add(1, Ordering::Relaxed);
        self.leave(route);
        self.begin_again();

        let given_up = |info: &EncoderInfo| self.given_up.contains(&info.name);
        let situation = Situation {
            worked: self.worked.contains(&name),
            any_worked: !self.worked.is_empty(),
            others: (self.lineup.iter()).any(|info| info.name != name && !given_up(info)),
            busy: err.is_busy(),
        };
        let now = Timestamp::now();
        match self.recovery.failed(now, situation) {
            Plan::Again(pause) => {
                self.look_again();
                self.stick_to = Some(name);
                self.retry_at = Some(now + pause);
            }
            Plan::Next => {
                self.stick_to = None;
                let hardware = info.is_some_and(|info| info.is_hardware());
                // One that never worked, like a card that was not awake for the first start, gets
                // another chance too, unless it said that it never will.
                let hopeless = err.is_hopeless();
                // A card that worked takes the place of one that only might.
                let chance = situation.worked || !hopeless && self.comeback.is_none();
                if hardware && chance {
                    self.wait_for_comeback(name.clone());
                }
                self.given_up.push(name);
            }
            Plan::StartOver(pause) => {
                self.look_again();
                self.stick_to = None;
                self.given_up.clear();
                self.comeback = None;
                self.retry_at = Some(now + pause);
            }
            Plan::GiveUp => {
                return Err(match err {
                    VideoError::NoEncoder(_) => err,
                    err if err.is_busy() => err,
                    err => VideoError::NoEncoder(err.to_string()),
                });
            }
        }
        Ok(())
    }

    /// The graphics cards may have changed.
    fn look_again(&mut self) {
        catalog::forget();
        self.lineup.clear();
    }

    fn wait_for_comeback(&mut self, name: String) {
        let at = Timestamp::now() + self.recovery.next_comeback();
        self.comeback = Some(Comeback::new(name, at));
    }

    /// Returns to a graphics card that was given up, once it has proved that it works.
    fn check_comeback(&mut self, route: &mut Option<Route>) {
        let Some(mut comeback) = self.comeback.take() else {
            return;
        };
        match comeback.poll() {
            News::Nothing => self.comeback = Some(comeback),
            News::Due => {
                // As large as it can get, because not every encoder can grow later.
                let settings = self.settings(self.locked.unwrap_or(BLANK));
                let signal = Arc::clone(&self.signal);
                match comeback.begin(self.engine.clone(), settings, signal) {
                    Ok(()) => self.comeback = Some(comeback),
                    Err(err) => {
                        tracing::warn!(%err, "cannot try the graphics card");
                        self.wait_for_comeback(comeback.name.clone());
                    }
                }
            }
            News::Failed => self.wait_for_comeback(comeback.name.clone()),
            News::Works(kit) => {
                tracing::info!(encoder = comeback.name, "the graphics card works again");
                self.given_up.retain(|name| *name != comeback.name);
                self.stick_to = None;
                self.lineup.clear();
                self.leave(route);
                self.kit = Some(*kit);
                self.begin_again();
            }
        }
    }
}

/// The time of the next picture. `wanted` is the time it should have, None to go on from the last
/// one. Times always increase: what is too early goes on from the last one at half speed, so that
/// times that ran ahead are caught up with soon.
fn next_time(
    last: Option<(Timestamp, Timestamp)>,
    wanted: Option<Timestamp>,
    now: Timestamp,
) -> Timestamp {
    let Some((time, at)) = last else {
        return wanted.unwrap_or(now);
    };
    let elapsed = now.0 - at.0;
    match wanted {
        Some(wanted) if wanted > time => wanted,
        Some(_) => Timestamp(time.0 + (elapsed / 2).max(1)),
        None => Timestamp(time.0 + elapsed.max(1)),
    }
}

/// The last line of defence: whatever makes the loop turn without waiting, it must not eat a
/// processor. That has happened when a laptop went to standby during a capture.
struct SpinGuard {
    since: Timestamp,
    turns: u32,
    warned: bool,
}

impl SpinGuard {
    fn new(now: Timestamp) -> Self {
        Self {
            since: now,
            turns: 0,
            warned: false,
        }
    }

    fn check(&mut self) {
        self.turns += 1;
        if self.turns < MAX_TURNS {
            return;
        }
        let now = Timestamp::now();
        if now.since(self.since) > Duration::from_secs(1) {
            (self.since, self.turns) = (now, 0);
            return;
        }
        if !std::mem::replace(&mut self.warned, true) {
            tracing::error!("the video thread turns without waiting, slowing it down");
        }
        // Until the second is over.
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_increase_and_follow_what_is_wanted() {
        let t = |ms: i64| Timestamp(ms * 10_000);
        assert_eq!(next_time(None, None, t(5)), t(5));
        assert_eq!(next_time(None, Some(t(-7)), t(5)), t(-7));
        let last = Some((t(100), t(1000)));
        assert_eq!(next_time(last, Some(t(140)), t(1010)), t(140));
        // Repeats go on from there.
        assert_eq!(next_time(last, None, t(1040)), t(140));
        // Too early, also by a tiny bit, goes on at half speed.
        assert_eq!(next_time(last, Some(t(100)), t(1040)), t(120));
        assert_eq!(next_time(last, Some(t(10)), t(1040)), t(120));
        assert_eq!(
            next_time(last, Some(t(10)), t(1000)),
            Timestamp(t(100).0 + 1)
        );
        assert_eq!(next_time(last, None, t(1000)), Timestamp(t(100).0 + 1));
    }
}
