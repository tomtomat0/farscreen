//! H.264 encoding with GStreamer: a short pipeline around one encoder element, which is fed and
//! emptied by this program.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use parking_lot::{Condvar, Mutex};

use super::{
    DRAIN, ENDLESS_GOP, EncoderSettings, JOIN, MAX_IN_FLIGHT, OnUnit, Profile, RateControl, Tag,
};
use crate::capture::Picture;
use crate::catalog::{EncoderInfo, Kind, factory_of, kind_of};
use crate::clock::{Timestamp, ticks};
use crate::convert::{Converter, Memory, Still, nv12_info};
use crate::device::{Device, adapter_of};
use crate::error::{Context, Result, VideoError};
use crate::faults::event_gate;
use crate::geometry::Size;
use crate::h264::{ParsedUnit, StreamParser};
use crate::media::{DeviceManager, Runtime, device_manager, element, is_live, set, shut};
use crate::outlet::Outlet;
use crate::signal::{PreciseTimer, Signal};

/// Pictures inside a software encoder: one being encoded, and the next, so that the encoder need
/// not wait for it.
const MAX_IN_SOFTWARE: usize = 2;
/// Pixels per second that x264 encodes on one thread in about 0.4 of the time it has.
const PIXELS_PER_THREAD: u64 = 40_000_000;
/// More threads cut the picture into more slices, which cost bits.
const MAX_THREADS: u64 = 4;
/// Where every core would have to encode more than this many pixels per second, x264 has to work
/// with less care.
const PIXELS_PER_CORE: u64 = 50_000_000;

impl Profile {
    /// Names to try, best first. An encoder that refuses a profile may take a simpler one, but a
    /// receiver that asked for baseline must never get more.
    fn candidates(self) -> &'static [&'static str] {
        const ALL: [&str; 4] = ["high", "main", "constrained-baseline", "baseline"];
        match self {
            Self::High => &ALL,
            Self::Main => &ALL[1..],
            Self::ConstrainedBaseline => &ALL[2..],
        }
    }
}

pub(crate) struct Encoder {
    info: EncoderInfo,
    kind: Kind,
    settings: EncoderSettings,
    pipeline: gst::Pipeline,
    source: gst_app::AppSrc,
    element: gst::Element,
    /// The bitrate can be changed while it runs.
    live: bool,
    shared: Arc<Shared>,
    /// Dropped last.
    _runtime: Runtime,
}

struct Shared {
    name: String,
    /// Pictures inside the encoder.
    pending: Mutex<VecDeque<(i64, Tag)>>,
    pending_changed: Condvar,
    /// Inside the pipeline time begins at 0; this is the time before that.
    clock: Mutex<Clock>,
    delivered: AtomicBool,
    failure: Mutex<Option<VideoError>>,
    /// Who to wake. Changes when the encoder moves on to another pipeline.
    signal: Mutex<Arc<Signal>>,
    outlet: Outlet<(ParsedUnit, Tag)>,
    /// From here on errors are no failure.
    closing: AtomicBool,
}

/// Times inside the pipeline, in the steps of [`Timestamp`].
#[derive(Default)]
struct Clock {
    /// None until the first picture of a stream.
    start: Option<i64>,
    last: i64,
}

impl Clock {
    /// A new stream goes on after the last one, whatever its own times are.
    fn inside(&mut self, time: Timestamp, duration: Duration) -> i64 {
        let start = *self
            .start
            .get_or_insert(time.0 - self.last - ticks(duration));
        self.last = (time.0 - start).max(self.last + 1);
        self.last
    }
}

impl Shared {
    fn wake(&self) {
        self.signal.lock().set();
    }

    fn fail(&self, err: VideoError) {
        if self.closing.load(Ordering::Acquire) {
            return;
        }
        // The first one is the cause of the others.
        self.failure.lock().get_or_insert(err);
        // Who waits has either seen the failure or is waiting by now.
        drop(self.pending.lock());
        self.pending_changed.notify_all();
        self.wake();
    }

    /// Without B-frames output leaves in input order, so anything older was skipped by the
    /// encoder.
    fn take_tag(&self, time: Option<i64>) -> Option<Tag> {
        let mut pending = self.pending.lock();
        let position = pending.iter().position(|(sent, _)| Some(*sent) == time);
        let found = match position {
            Some(index) => pending.drain(..=index).next_back(),
            // Some encoders round times.
            None => pending.pop_front(),
        };
        drop(pending);
        self.pending_changed.notify_all();
        found.map(|(_, tag)| tag)
    }
}

impl Encoder {
    /// Takes a few milliseconds for a software encoder.
    pub fn open(
        info: &EncoderInfo,
        settings: EncoderSettings,
        _: &DeviceManager,
        signal: Arc<Signal>,
        on_unit: OnUnit,
    ) -> Result<Self> {
        const WHAT: &str = "start the encoder";
        let runtime = Runtime::enter()?;
        let factory = factory_of(info);
        let kind = kind_of(factory);
        let kind = kind.ok_or_else(|| VideoError::NoEncoder(format!("{} is gone", info.name)))?;
        let encoder = element(factory)?;
        let shared = Arc::new(Shared {
            name: info.name.clone(),
            pending: Mutex::new(VecDeque::new()),
            pending_changed: Condvar::new(),
            clock: Mutex::new(Clock::default()),
            delivered: AtomicBool::new(false),
            failure: Mutex::new(None),
            signal: Mutex::new(signal),
            outlet: Outlet::new(callback(on_unit)),
            closing: AtomicBool::new(false),
        });

        let input = nv12_info(settings.size, settings.fps)?;
        let input = input.to_caps().context(WHAT)?;
        let source = gst_app::AppSrc::builder()
            .caps(&input)
            .format(gst::Format::Time)
            .build();
        let mut chain = vec![source.clone().upcast::<gst::Element>()];
        // OpenH264 wants its colours in another order.
        if !takes(&encoder, gst::PadDirection::Sink, &input) {
            chain.push(element("videoconvert")?);
        }
        chain.push(encoder.clone());
        chain.push(profile_filter(&encoder, settings.profile, info)?);
        chain.push(sink(&shared).upcast());

        let pipeline = gst::Pipeline::new();
        pipeline.add_many(&chain).context(WHAT)?;
        gst::Element::link_many(&chain).context(WHAT)?;
        if let Some(bus) = pipeline.bus() {
            let shared = Arc::clone(&shared);
            // Errors arrive at once, and nothing piles up on the bus.
            bus.set_sync_handler(move |_, message| {
                if let gst::MessageView::Error(err) = message.view() {
                    let detail = match err.debug() {
                        Some(debug) => format!("{} ({debug})", err.error()),
                        None => err.error().to_string(),
                    };
                    let what = "encode a picture";
                    shared.fail(VideoError::System { what, detail });
                }
                gst::BusSyncReply::Drop
            });
        }
        // From here on, dropping it ends the pipeline.
        let mut opened = Self {
            info: info.clone(),
            kind,
            settings,
            live: is_live(&encoder, "bitrate"),
            pipeline,
            source,
            element: encoder,
            shared,
            _runtime: runtime,
        };
        opened.configure();
        if let Err(err) = opened.pipeline.set_state(gst::State::Playing) {
            // What the element said about it is more use than "failed".
            return Err(match opened.take_failure() {
                Some(cause) => cause,
                None => VideoError::System {
                    what: WHAT,
                    detail: err.to_string(),
                },
            });
        }
        Ok(opened)
    }

    /// Continues for another receiver with the same picture size, frame rate and profile. The
    /// next picture must be a key frame. After an error the encoder is of no use any more.
    pub fn rework(
        &mut self,
        settings: EncoderSettings,
        signal: Arc<Signal>,
        on_unit: OnUnit,
    ) -> Result<()> {
        if !self.can_rework() || !self.settings.same_format(&settings) {
            return Err(VideoError::NoEncoder(format!(
                "{} cannot change its format",
                self.info.name
            )));
        }
        self.quiet()?;
        if !self.set_bitrate(settings.bitrate_kbps) {
            return Err(VideoError::NoEncoder(format!(
                "{} cannot change its bitrate",
                self.info.name
            )));
        }
        let shared = &self.shared;
        shared.clock.lock().start = None;
        shared.delivered.store(false, Ordering::Release);
        *shared.signal.lock() = signal;
        shared.outlet.replace(callback(on_unit));
        Ok(())
    }

    /// A software encoder opens faster than it is worth keeping.
    pub fn can_rework(&self) -> bool {
        self.info.is_hardware()
    }

    /// Lets the encoder finish what it has. Afterwards it does nothing until the next picture.
    pub fn quiet(&mut self) -> Result<()> {
        let shared = &self.shared;
        let until = Instant::now() + DRAIN;
        let mut pending = shared.pending.lock();
        while !pending.is_empty() {
            if let Some(err) = shared.failure.lock().take() {
                return Err(err);
            }
            let wait = shared.pending_changed.wait_until(&mut pending, until);
            if wait.timed_out() {
                return Err(VideoError::EncoderStalled(self.info.name.clone()));
            }
        }
        Ok(())
    }

    /// Nothing is delivered from here on, see [`Outlet::close`].
    pub fn mute(&self) {
        self.shared.outlet.close();
    }

    /// None of these is essential, and encoders and versions differ in what they know.
    fn configure(&mut self) {
        let EncoderSettings {
            size,
            fps,
            rate_control,
            ..
        } = self.settings;
        let encoder = &self.element;
        let set = |name: &str, value: &str| set(encoder, name, value);
        let endless = ENDLESS_GOP.to_string();
        let buffer_ms = match rate_control {
            RateControl::Steady => 500,
            RateControl::PeakLimited => 1000,
        };
        let buffer_kbit = (self.settings.bitrate_kbps / (1000 / buffer_ms)).to_string();
        let buffer_ms = buffer_ms.to_string();
        match self.kind {
            Kind::X264 => {
                let cores = std::thread::available_parallelism().map_or(1, usize::from);
                let (preset, threads) = effort(size, fps, cores as u64);
                set("tune", "zerolatency");
                set("speed-preset", preset);
                set("threads", &threads.to_string());
                set("bframes", "0");
                set("key-int-max", &endless);
                set("pass", "cbr");
                set("vbv-buf-capacity", &buffer_ms);
                // A key frame for every cut would burst the rate just when it is needed most.
                set("option-string", "scenecut=0");
            }
            Kind::OpenH264 => {
                set("usage-type", "screen");
                set("complexity", "low");
                set("rate-control", "bitrate");
                set("gop-size", &endless);
                set("scene-change-detection", "false");
                set("enable-frame-skip", "false");
            }
            Kind::Va | Kind::VaLowPower => {
                set("rate-control", "cbr");
                set("cpb-size", &buffer_kbit);
                set("key-int-max", &endless);
                set("b-frames", "0");
            }
            Kind::Nvidia => {
                set("preset", "low-latency-hq");
                set("rc-mode", "cbr");
                set("zerolatency", "true");
                set("vbv-buffer-size", &buffer_kbit);
                set("gop-size", &endless);
                set("bframes", "0");
                set("b-frames", "0");
                set("rc-lookahead", "0");
                set("repeat-sequence-header", "true");
            }
            Kind::Vaapi => {
                set("rate-control", "cbr");
                set("cpb-length", &buffer_ms);
                set("keyframe-period", &endless);
                set("max-bframes", "0");
            }
        }
        self.apply_bitrate(self.settings.bitrate_kbps);
    }

    fn apply_bitrate(&self, kbps: u32) -> bool {
        let kbps = u64::from(kbps.max(64));
        let value = match self.kind {
            Kind::OpenH264 => kbps * 1000,
            _ => kbps,
        };
        set(&self.element, "bitrate", &value.to_string())
    }

    pub fn info(&self) -> &EncoderInfo {
        &self.info
    }

    pub fn settings(&self) -> &EncoderSettings {
        &self.settings
    }

    /// Where `encode` wants its pictures.
    pub fn memory(_: &EncoderInfo) -> Memory {
        Memory::Cpu
    }

    /// False while the encoder is busy; its signal is set when that changes.
    pub fn is_ready(&self) -> bool {
        let limit = match self.info.is_hardware() {
            true => MAX_IN_FLIGHT,
            false => MAX_IN_SOFTWARE,
        };
        self.shared.pending.lock().len() < limit
    }

    /// It has produced output at least once, so its configuration works.
    pub fn has_delivered(&self) -> bool {
        self.shared.delivered.load(Ordering::Acquire)
    }

    pub fn take_failure(&self) -> Option<VideoError> {
        self.shared.failure.lock().take()
    }

    /// Times must increase from call to call.
    pub fn encode(&mut self, still: &Still, duration: Duration, tag: Tag, key: bool) -> Result<()> {
        let (time, first) = {
            let mut clock = self.shared.clock.lock();
            let first = clock.last == 0;
            (clock.inside(tag.time, duration), first)
        };
        let buffer = still.stamp(time, duration)?;
        // The first picture is always one. Asking for it makes GStreamer ignore what is asked
        // later: it takes the time of the first one for x264's, a thousand hours ahead.
        if key && !first && !self.ask_for_key(buffer.pts()) {
            tracing::warn!(
                encoder = self.info.name,
                "the encoder refuses key frames on demand"
            );
        }
        self.shared.pending.lock().push_back((time, tag));
        self.source.push_buffer(buffer).map(|_| ()).map_err(|err| {
            self.take_failure().unwrap_or(VideoError::System {
                what: "encode a picture",
                detail: err.to_string(),
            })
        })
    }

    /// For the picture with this time.
    fn ask_for_key(&self, time: Option<gst::ClockTime>) -> bool {
        let event = gst_video::UpstreamForceKeyUnitEvent::builder()
            .running_time(time)
            .all_headers(true)
            .build();
        let pad = self.element.static_pad("src");
        pad.is_some_and(|pad| pad.send_event(event))
    }

    /// Takes effect within a second and costs no key frame. False when the encoder has to be
    /// opened again instead.
    pub fn set_bitrate(&mut self, kbps: u32) -> bool {
        let done = kbps == self.settings.bitrate_kbps || self.live && self.apply_bitrate(kbps);
        if done {
            self.settings.bitrate_kbps = kbps;
        }
        done
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        self.shared.outlet.close();
        self.shared.closing.store(true, Ordering::Release);
        // A thread that is left behind can do no harm: its callback is gone.
        shut(&self.pipeline, &self.info.name, JOIN);
    }
}

/// How carefully x264 works, and on how many threads.
///
/// Measured with moving, noisy pictures of 1920x1080 at 8 Mbit/s, processor time per picture and
/// likeness to the original (SSIM): `ultrafast` 11 ms and 0.66, `superfast` 22 ms and 0.73,
/// `veryfast` 38 ms and 0.72, `faster` 55 ms and 0.73. Without a look ahead, which would cost
/// delay, the slower ones are not worth their time.
fn effort(size: Size, fps: u32, cores: u64) -> (&'static str, u64) {
    let rate = u64::from(size.width) * u64::from(size.height) * u64::from(fps.max(1));
    let preset = match rate > PIXELS_PER_CORE * cores {
        true => "ultrafast",
        false => "superfast",
    };
    let threads = rate.div_ceil(PIXELS_PER_THREAD);
    (preset, threads.clamp(1, MAX_THREADS.min(cores.max(1))))
}

fn callback(mut on_unit: OnUnit) -> Box<dyn FnMut((ParsedUnit, Tag)) + Send> {
    Box::new(move |(unit, tag)| on_unit(unit, tag))
}

/// Whether one side of an element can have this format.
fn takes(element: &gst::Element, side: gst::PadDirection, caps: &gst::Caps) -> bool {
    let templates = element.pad_template_list();
    let mut templates = templates.iter().filter(|pad| pad.direction() == side);
    templates.any(|pad| pad.caps().can_intersect(caps))
}

/// Holds the encoder to the best profile that it offers.
fn profile_filter(
    encoder: &gst::Element,
    profile: Profile,
    info: &EncoderInfo,
) -> Result<gst::Element> {
    let caps = |profile: &str| {
        gst::Caps::builder("video/x-h264")
            .field("stream-format", "byte-stream")
            .field("alignment", "au")
            .field("profile", profile)
            .build()
    };
    let mut wanted = profile.candidates().iter().map(|name| caps(name));
    let found = wanted.find(|caps| takes(encoder, gst::PadDirection::Src, caps));
    let found = found.ok_or_else(|| {
        VideoError::NoEncoder(format!("{} has no fitting H.264 profile", info.name))
    })?;
    let filter = element("capsfilter")?;
    filter.set_property("caps", &found);
    Ok(filter)
}

/// Takes finished pictures out of the pipeline, on its thread.
fn sink(shared: &Arc<Shared>) -> gst_app::AppSink {
    let shared = Arc::clone(shared);
    let mut parser = StreamParser::default();
    let deliver = move |sink: &gst_app::AppSink| {
        event_gate();
        let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
        match unit_of(&sample, &mut parser) {
            Ok((unit, time)) => {
                let tag = shared.take_tag(time);
                if let (Some(unit), Some(tag)) = (unit, tag) {
                    shared.delivered.store(true, Ordering::Release);
                    if let Err(err) = shared.outlet.call((unit, tag)) {
                        shared.fail(err);
                        return Err(gst::FlowError::Error);
                    }
                }
                shared.wake();
                Ok(gst::FlowSuccess::Ok)
            }
            Err(err) => {
                tracing::debug!(%err, encoder = shared.name, "unusable output");
                shared.fail(err);
                Err(gst::FlowError::Error)
            }
        }
    };
    let callbacks = gst_app::AppSinkCallbacks::builder().new_sample(deliver);
    gst_app::AppSink::builder()
        .sync(false)
        .async_(false)
        .enable_last_sample(false)
        .callbacks(callbacks.build())
        .build()
}

/// The picture in a sample, and its time in the steps of [`Timestamp`]. Encoders move the times of
/// their output, x264 by a thousand hours, and say so in the segment.
fn unit_of(
    sample: &gst::Sample,
    parser: &mut StreamParser,
) -> Result<(Option<ParsedUnit>, Option<i64>)> {
    const WHAT: &str = "take a picture from the encoder";
    let buffer = sample.buffer().context(WHAT)?;
    let segment = sample
        .segment()
        .and_then(|segment| segment.downcast_ref::<gst::ClockTime>());
    let time = segment.and_then(|segment| segment.to_running_time(buffer.pts()));
    let time = time.map(|time| (time.nseconds() / 100) as i64);
    let data = buffer.map_readable().context(WHAT)?;
    let data = Bytes::copy_from_slice(&data);
    Ok((parser.parse(data), time))
}

/// Finds out whether an encoder works, with a small black picture. Blocks for as long as `patience`
/// at most, unless a driver hangs.
pub(crate) fn try_out(info: &EncoderInfo, patience: Duration) -> Result<()> {
    const PICTURES: i64 = 3;
    let size = Size::new(640, 360);
    let settings = EncoderSettings {
        size,
        fps: 30,
        bitrate_kbps: 1000,
        profile: Profile::High,
        rate_control: RateControl::Steady,
    };
    let device = Arc::new(Device::open(adapter_of(None, &[]).context("find memory")?)?);
    let manager = device_manager(&device)?;
    let signal = Arc::new(Signal::new()?);
    let good = Arc::new(AtomicBool::new(false));
    let seen = Arc::clone(&good);
    let look = move |unit: ParsedUnit, _: Tag| {
        let made = unit
            .config
            .map(|config| (config.info.width, config.info.height));
        if unit.key && made == Some((size.width, size.height)) {
            seen.store(true, Ordering::Release);
        }
    };
    let mut encoder = Encoder::open(
        info,
        settings,
        &manager,
        Arc::clone(&signal),
        Box::new(look),
    )?;
    let memory = Encoder::memory(info);
    let mut converter = Converter::new(Arc::clone(&device), &manager, size, 30, memory)?;
    let picture = Picture::black(&device, size)?;
    let still = converter.convert(&picture, 0.0)?;
    let still = still.context("draw a test picture")?;

    let timer = PreciseTimer::new()?;
    let start = Timestamp::now();
    let step = Duration::from_millis(33);
    // Some want a second picture before they return the first one.
    let mut sent = 0;
    while !good.load(Ordering::Acquire) {
        if let Some(err) = encoder.take_failure() {
            return Err(err);
        }
        if Timestamp::now().since(start) > patience {
            return Err(VideoError::EncoderStalled(info.name.clone()));
        }
        if sent < PICTURES && encoder.is_ready() {
            let time = start + step * sent as u32;
            let tag = Tag {
                time,
                picture_time: time,
                repeated: sent > 0,
            };
            encoder.encode(&still, step, tag, sent == 0)?;
            sent += 1;
        }
        timer.wait(&signal, Timestamp::now() + Duration::from_millis(20));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn x264_works_harder_where_it_can() {
        let hd = Size::new(1280, 720);
        let full = Size::new(1920, 1080);
        assert_eq!(effort(hd, 30, 4), ("superfast", 1));
        assert_eq!(effort(full, 30, 4), ("superfast", 2));
        assert_eq!(effort(full, 60, 4), ("superfast", 4));
        assert_eq!(effort(full, 60, 2), ("ultrafast", 2));
        assert_eq!(effort(Size::new(3840, 2160), 60, 8), ("ultrafast", 4));
        assert_eq!(effort(hd, 0, 0), ("ultrafast", 1));
    }

    #[test]
    fn time_goes_on_inside_the_pipeline() {
        let mut clock = Clock::default();
        let step = Duration::from_micros(1);
        assert_eq!(clock.inside(Timestamp(5000), step), 10);
        assert_eq!(clock.inside(Timestamp(5100), step), 110);
        // Never backwards, whatever comes.
        assert_eq!(clock.inside(Timestamp(5000), step), 111);
        clock.start = None;
        assert_eq!(clock.inside(Timestamp(-90), step), 121);
    }
}
