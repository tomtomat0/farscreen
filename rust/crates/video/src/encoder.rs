//! H.264 encoding with Media Foundation: the encoder in the graphics card, or Microsoft's
//! software encoder.

use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use bytes::Bytes;
use parking_lot::{Condvar, Mutex};
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonBufferSize, CODECAPI_AVEncCommonMaxBitRate,
    CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonRateControlMode,
    CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize,
    CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode, ICodecAPI, IMFActivate,
    IMFAttributes, IMFDXGIDeviceManager, IMFMediaEventGenerator, IMFSample, IMFShutdown,
    IMFTransform, MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS, MEError, METransformDrainComplete,
    METransformHaveOutput, METransformNeedInput, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY, MF_MT_AVG_BITRATE, MF_MT_MPEG_SEQUENCE_HEADER,
    MF_MT_MPEG2_PROFILE, MF_SA_D3D11_AWARE, MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK,
    MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_END_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MFT_MESSAGE_TYPE,
    MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFVideoFormat_H264,
    eAVEncCommonRateControlMode_PeakConstrainedVBR, eAVEncH264VProfile_Base,
    eAVEncH264VProfile_ConstrainedBase, eAVEncH264VProfile_High, eAVEncH264VProfile_Main,
};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{GUID, Interface};

use crate::catalog::{self, EncoderInfo};
use crate::clock::Timestamp;
use crate::convert::{Memory, Still};
use crate::error::{Context, Result, VideoError, catch};
use crate::faults::event_gate;
use crate::geometry::Size;
use crate::h264::{ParsedUnit, StreamParser};
use crate::mf::{Runtime, attribute_u32, nv12_type, video_type};
use crate::mfapi::{MFCreateMemoryBuffer, MFCreateSample};
use crate::outlet::Outlet;
use crate::signal::Signal;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    /// What every WebRTC browser must decode.
    ConstrainedBaseline,
    Main,
    /// Best picture for the bitrate; every TV and streaming stick decodes it.
    High,
}

impl Profile {
    /// Values to try, best first. An encoder that refuses a profile may take a simpler one, but a
    /// receiver that asked for baseline must never get more.
    fn candidates(self) -> &'static [i32] {
        const HIGH: i32 = eAVEncH264VProfile_High.0;
        const MAIN: i32 = eAVEncH264VProfile_Main.0;
        const BASE: i32 = eAVEncH264VProfile_Base.0;
        const CONSTRAINED: i32 = eAVEncH264VProfile_ConstrainedBase.0;
        match self {
            Self::High => &[HIGH, MAIN, CONSTRAINED, BASE],
            Self::Main => &[MAIN, CONSTRAINED, BASE],
            Self::ConstrainedBaseline => &[CONSTRAINED, BASE],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateControl {
    /// Evened out within half a second, for links that must not see bursts (WebRTC). The bitrate
    /// may rise to twice its first value before that costs a key frame.
    Steady,
    /// Peaks of half above the bitrate, evened out within a second.
    PeakLimited,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct EncoderSettings {
    pub size: Size,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub profile: Profile,
    pub rate_control: RateControl,
}

impl EncoderSettings {
    /// Only the bitrate differs, if anything, and that can change while the encoder runs.
    pub fn same_format(&self, other: &Self) -> bool {
        let bitrate_kbps = self.bitrate_kbps;
        *self
            == Self {
                bitrate_kbps,
                ..*other
            }
    }
}

/// Travels with a picture through the encoder.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Tag {
    pub time: Timestamp,
    pub picture_time: Timestamp,
    pub repeated: bool,
}

/// Called on the encoder's thread (hardware) or inside `encode` (software).
pub(crate) type OnUnit = Box<dyn FnMut(ParsedUnit, Tag) + Send>;

/// Pictures inside the encoder before new ones wait. More would only add delay.
const MAX_IN_FLIGHT: usize = 3;
/// Key frames are placed by the caller, by time. Encoders want some number; this is 18 minutes at
/// 30 fps.
const ENDLESS_GOP: u32 = 0x7fff;
/// How long the encoder may take to finish the pictures it has before its format changes.
const DRAIN: Duration = Duration::from_millis(500);
/// How long to wait for the event thread of a closed encoder.
const JOIN: Duration = Duration::from_secs(2);

fn bits_per_second(kbps: u32) -> u32 {
    kbps.max(64).saturating_mul(1000)
}

pub(crate) struct Encoder {
    info: EncoderInfo,
    settings: EncoderSettings,
    /// Upper limit of the bitrate, in bits per second.
    peak: u32,
    /// The bitrate was changed while it ran. Intel's encoder then accepts a new format, but fails
    /// at the first picture after it.
    retuned: bool,
    activate: IMFActivate,
    transform: IMFTransform,
    codec: ICodecAPI,
    shared: Arc<Shared>,
    driver: Driver,
    /// Dropped last.
    _runtime: Runtime,
}

// Encoder objects are free-threaded: hardware encoders once the async model is unlocked, and the
// software encoder is only called from the thread that owns it.
unsafe impl Send for Encoder {}

/// Hardware encoders announce by event when they want a picture or have one ready. The software
/// encoder does its work inside the calls.
enum Driver {
    Events(Option<JoinHandle<()>>),
    Calls(Output),
}

struct Shared {
    /// Pictures the encoder has asked for.
    wanted: AtomicU32,
    pending: Mutex<VecDeque<(i64, Tag)>>,
    delivered: AtomicBool,
    failure: Mutex<Option<VideoError>>,
    /// Who to wake. Changes when the encoder moves on to another pipeline.
    signal: Mutex<Arc<Signal>>,
    outlet: Outlet<(ParsedUnit, Tag)>,
    /// The encoder has given back everything it had and waits for a new start.
    drained: Mutex<bool>,
    drained_changed: Condvar,
    /// From here on the end of the event stream is no failure.
    closing: AtomicBool,
}

impl Shared {
    fn wake(&self) {
        self.signal.lock().set();
    }

    fn fail(&self, err: VideoError) {
        *self.failure.lock() = Some(err);
        self.drained_changed.notify_all();
        self.wake();
    }
}

impl Encoder {
    /// Takes 0.15 to 0.3 seconds on Intel graphics, and leaks three handles inside that driver.
    /// Use [`Encoder::rework`] where [`Encoder::can_rework`] allows it.
    pub fn open(
        info: &EncoderInfo,
        settings: EncoderSettings,
        manager: &IMFDXGIDeviceManager,
        signal: Arc<Signal>,
        on_unit: OnUnit,
    ) -> Result<Self> {
        let runtime = Runtime::enter()?;
        let activate = catalog::activation(info)?;
        let transform: IMFTransform =
            unsafe { activate.ActivateObject() }.context("open the encoder")?;
        let shared = Arc::new(Shared {
            wanted: AtomicU32::new(0),
            pending: Mutex::new(VecDeque::new()),
            delivered: AtomicBool::new(false),
            failure: Mutex::new(None),
            signal: Mutex::new(signal),
            outlet: outlet(on_unit),
            drained: Mutex::new(false),
            drained_changed: Condvar::new(),
            closing: AtomicBool::new(false),
        });
        let output = Output {
            transform: transform.clone(),
            shared: Arc::clone(&shared),
            parser: StreamParser::default(),
            own_buffer: None,
        };
        let codec = match transform.cast() {
            Ok(codec) => codec,
            Err(err) => {
                let _ = unsafe { activate.ShutdownObject() };
                return Err(err).context("control the encoder");
            }
        };
        // From here on, dropping `encoder` shuts the hardware session down again.
        let mut encoder = Self {
            info: info.clone(),
            settings,
            peak: 0,
            retuned: false,
            activate,
            transform,
            codec,
            shared,
            driver: Driver::Calls(output),
            _runtime: runtime,
        };
        encoder.start(manager)?;
        Ok(encoder)
    }

    fn start(&mut self, manager: &IMFDXGIDeviceManager) -> Result<()> {
        let hardware = self.info.is_hardware();
        if hardware {
            let attributes =
                unsafe { self.transform.GetAttributes() }.context("read the encoder's features")?;
            if attribute_u32(&attributes, &MF_TRANSFORM_ASYNC) == 0
                || attribute_u32(&attributes, &MF_SA_D3D11_AWARE) == 0
            {
                return Err(VideoError::NoEncoder(format!(
                    "{} cannot take pictures from the graphics card",
                    self.info.name
                )));
            }
            unsafe { attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1) }
                .context("unlock the encoder")?;
            let _ = unsafe { attributes.SetUINT32(&MF_LOW_LATENCY, 1) };
            let pointer = manager.as_raw() as usize;
            self.message(
                MFT_MESSAGE_SET_D3D_MANAGER,
                pointer,
                "give the encoder the graphics device",
            )?;
        }
        self.start_stream()?;
        if hardware {
            let events: IMFMediaEventGenerator =
                self.transform.cast().context("listen to the encoder")?;
            let runtime = Runtime::enter()?;
            let Driver::Calls(output) = std::mem::replace(&mut self.driver, Driver::Events(None))
            else {
                unreachable!("start runs once")
            };
            let task = Task {
                events,
                output,
                _runtime: runtime,
            };
            let thread = std::thread::Builder::new()
                .name("farscreen-encoder".into())
                .spawn(move || task.run())
                .map_err(|err| VideoError::Thread(err.to_string()))?;
            self.driver = Driver::Events(Some(thread));
        }
        Ok(())
    }

    /// Chooses the formats and lets the pictures in.
    fn start_stream(&mut self) -> Result<()> {
        const WHAT: &str = "start the encoder";
        self.configure();
        self.set_types()?;
        if let Driver::Calls(output) = &mut self.driver {
            output.read_header();
            output.prepare()?;
        }
        self.message(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0, WHAT)?;
        self.message(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0, WHAT)
    }

    fn message(&self, message: MFT_MESSAGE_TYPE, value: usize, what: &'static str) -> Result<()> {
        unsafe { self.transform.ProcessMessage(message, value) }.context(what)
    }

    /// Continues with another picture size, frame rate or receiver. Takes milliseconds where
    /// opening a new encoder takes a third of a second. The next picture must be a key frame.
    /// After an error the encoder is of no use any more, and for some it is refused from the
    /// start, see [`Encoder::can_rework`]. Intel's cannot grow beyond the size it was
    /// opened with, nor back to it once its bitrate was raised far at a smaller size.
    pub fn rework(
        &mut self,
        settings: EncoderSettings,
        signal: Arc<Signal>,
        on_unit: OnUnit,
    ) -> Result<()> {
        const WHAT: &str = "change the encoder's format";
        if !self.can_rework() {
            return Err(VideoError::NoEncoder(format!(
                "{} cannot change its format any more",
                self.info.name
            )));
        }
        self.quiet()?;
        self.message(MFT_MESSAGE_NOTIFY_END_STREAMING, 0, WHAT)?;
        // Intel's encoder refuses a new format as long as it has an old one.
        unsafe {
            self.transform.SetInputType(0, None, 0).context(WHAT)?;
            self.transform.SetOutputType(0, None, 0).context(WHAT)?;
        }
        let shared = &self.shared;
        shared.pending.lock().clear();
        shared.wanted.store(0, Ordering::Release);
        shared.delivered.store(false, Ordering::Release);
        *shared.signal.lock() = signal;
        shared.outlet.replace(callback(on_unit));
        *shared.drained.lock() = false;
        self.settings = settings;
        self.peak = 0;
        self.start_stream()
    }

    /// The software encoder is made for one format, and a hardware encoder is spoiled by the first
    /// change of its bitrate. With WebRTC, where the bitrate follows the network, that is nearly
    /// every one.
    pub fn can_rework(&self) -> bool {
        matches!(self.driver, Driver::Events(_)) && !self.retuned
    }

    /// Lets the encoder finish what it has. Afterwards it does nothing until [`Encoder::rework`].
    pub fn quiet(&mut self) -> Result<()> {
        let mut drained = self.shared.drained.lock();
        if *drained {
            return Ok(());
        }
        self.message(MFT_MESSAGE_COMMAND_DRAIN, 0, "finish the pictures")?;
        let shared = &self.shared;
        let until = std::time::Instant::now() + DRAIN;
        while !*drained {
            if let Some(err) = shared.failure.lock().take() {
                return Err(err);
            }
            if shared
                .drained_changed
                .wait_until(&mut drained, until)
                .timed_out()
            {
                return Err(VideoError::EncoderStalled(self.info.name.clone()));
            }
        }
        Ok(())
    }

    /// Nothing is delivered from here on, see [`Outlet::close`].
    pub fn mute(&self) {
        self.shared.outlet.close();
    }

    /// Settings that only take effect before the formats are chosen. None is essential, and
    /// encoders differ in what they know.
    fn configure(&mut self) {
        // Not CBR for either kind: in that mode Intel's encoder cannot change its bitrate, and
        // padding a still picture up to the full rate helps nobody.
        let mode = eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32;
        self.set("rate control", &CODECAPI_AVEncCommonRateControlMode, mode);
        self.set("low latency", &CODECAPI_AVLowLatencyMode, true);
        self.set("no B-frames", &CODECAPI_AVEncMPVDefaultBPictureCount, 0u32);
        self.set("key frame distance", &CODECAPI_AVEncMPVGOPSize, ENDLESS_GOP);
        self.apply_bitrate(self.settings.bitrate_kbps);
    }

    /// Sets the average rate together with its limits. Intel answers a change of the limits with a
    /// key frame, and a change of the rate alone without one. So the peak leaves room for raises.
    /// That does not make Intel's output any less even: what it sends in 100 ms follows the
    /// average, whatever the peak.
    fn apply_bitrate(&mut self, kbps: u32) -> bool {
        let bits = bits_per_second(kbps);
        let (peak, buffer) = match self.settings.rate_control {
            RateControl::Steady => (u64::from(bits) * 2, bits / 2),
            RateControl::PeakLimited => (u64::from(bits) * 3 / 2, bits),
        };
        let peak = peak.min(u64::from(u32::MAX)) as u32;
        // Raise the ceiling before the rate and lower it after, so that the two never conflict.
        let rising = bits >= self.peak;
        let ceiling = || self.set("peak bitrate", &CODECAPI_AVEncCommonMaxBitRate, peak);
        if rising {
            ceiling();
        }
        let done = self.apply_mean(bits);
        if !rising {
            ceiling();
        }
        self.set("rate buffer", &CODECAPI_AVEncCommonBufferSize, buffer);
        self.peak = peak;
        done
    }

    /// False when the encoder keeps its old rate. Intel's reports success even then.
    fn apply_mean(&self, bits: u32) -> bool {
        const KEY: GUID = CODECAPI_AVEncCommonMeanBitRate;
        self.set("bitrate", &KEY, bits)
            && unsafe { self.codec.GetValue(&KEY) }
                .ok()
                .and_then(|value| u32::try_from(&value).ok())
                .is_none_or(|actual| actual == bits)
    }

    fn set(&self, what: &str, key: &GUID, value: impl Into<VARIANT>) -> bool {
        match unsafe { self.codec.SetValue(key, &value.into()) } {
            Ok(()) => true,
            Err(err) => {
                tracing::debug!(%err, encoder = self.info.name, "encoder ignores: {what}");
                false
            }
        }
    }

    fn set_types(&self) -> Result<()> {
        let EncoderSettings { size, fps, .. } = self.settings;
        let mut refused = None;
        for profile in self.settings.profile.candidates() {
            let set = || -> windows::core::Result<()> {
                unsafe {
                    let output = video_type(&MFVideoFormat_H264, size, fps)?;
                    let bits = bits_per_second(self.settings.bitrate_kbps);
                    output.SetUINT32(&MF_MT_AVG_BITRATE, bits)?;
                    output.SetUINT32(&MF_MT_MPEG2_PROFILE, *profile as u32)?;
                    self.transform.SetOutputType(0, &output, 0)?;
                    self.transform.SetInputType(0, &nv12_type(size, fps)?, 0)
                }
            };
            match set() {
                Ok(()) => return Ok(()),
                Err(err) => {
                    tracing::debug!(%err, profile, encoder = self.info.name, "profile refused");
                    refused = Some(err);
                }
            }
        }
        match refused {
            Some(err) => Err(err).context("set the encoder's picture format"),
            None => Ok(()),
        }
    }

    pub fn info(&self) -> &EncoderInfo {
        &self.info
    }

    pub fn settings(&self) -> &EncoderSettings {
        &self.settings
    }

    /// Where `encode` wants its pictures.
    pub fn memory(info: &EncoderInfo) -> Memory {
        if info.is_hardware() {
            Memory::Gpu
        } else {
            Memory::Cpu
        }
    }

    /// False while the encoder is busy; its signal is set when that changes.
    pub fn is_ready(&self) -> bool {
        match self.driver {
            Driver::Events(_) => {
                self.shared.wanted.load(Ordering::Acquire) > 0
                    && self.shared.pending.lock().len() < MAX_IN_FLIGHT
            }
            Driver::Calls(_) => true,
        }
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
        if key && !self.set("key frame", &CODECAPI_AVEncVideoForceKeyFrame, 1u32) {
            tracing::warn!(
                encoder = self.info.name,
                "the encoder refuses key frames on demand"
            );
        }
        let sample = still.stamp(tag.time.0, duration)?;
        self.shared.pending.lock().push_back((tag.time.0, tag));
        if matches!(self.driver, Driver::Events(_)) {
            self.shared.wanted.fetch_sub(1, Ordering::AcqRel);
        }
        unsafe { self.transform.ProcessInput(0, &sample, 0) }.context("encode a picture")?;
        if let Driver::Calls(output) = &mut self.driver {
            while output.pull()? {}
        }
        Ok(())
    }

    /// Takes effect within a second and costs no key frame. False when the encoder has to be
    /// reworked instead: above twice (`PeakLimited`: one and a half times) the rate it was started
    /// with.
    pub fn set_bitrate(&mut self, kbps: u32) -> bool {
        let bits = bits_per_second(kbps);
        let tried = bits <= self.peak;
        let done = if tried {
            self.apply_mean(bits)
        } else if matches!(self.driver, Driver::Calls(_)) {
            self.apply_bitrate(kbps)
        } else {
            // Intel's encoder would send a key frame for new limits anyway. Worse, once they have
            // changed while it runs, it fails or falls silent when it is reworked.
            false
        };
        // Also after a refusal: nobody knows what the driver made of it.
        self.retuned |= tried;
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
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            // Also ends the wait of the event thread.
            if let Ok(shutdown) = self.transform.cast::<IMFShutdown>() {
                let _ = shutdown.Shutdown();
            }
            let _ = self.activate.ShutdownObject();
        }
        if let Driver::Events(thread) = &mut self.driver
            && let Some(thread) = thread.take()
        {
            join_or_abandon(thread, &self.info.name);
        }
    }
}

/// A driver that never returns from a wait must not hang the whole app. The thread that is left
/// behind can do no harm: its callback is gone, and it keeps Media Foundation up for itself.
fn join_or_abandon(thread: JoinHandle<()>, name: &str) {
    let until = std::time::Instant::now() + JOIN;
    while std::time::Instant::now() < until {
        if thread.is_finished() {
            let _ = thread.join();
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    tracing::error!(encoder = name, "the encoder did not shut down");
}

/// The event loop of a hardware encoder.
struct Task {
    events: IMFMediaEventGenerator,
    output: Output,
    /// Dropped last, also when nobody waits for this thread any more.
    _runtime: Runtime,
}

// See `Encoder`.
unsafe impl Send for Task {}

impl Task {
    fn run(mut self) {
        let shared = Arc::clone(&self.output.shared);
        let result = catch("the encoder thread", || self.process()).and_then(|result| result);
        if let Err(err) = result
            && !shared.closing.load(Ordering::Acquire)
        {
            shared.fail(err);
        }
    }

    fn process(&mut self) -> Result<()> {
        const WHAT: &str = "wait for the encoder";
        loop {
            let wait = MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0);
            let event = unsafe { self.events.GetEvent(wait) }.context(WHAT)?;
            let kind = unsafe { event.GetType() }.context(WHAT)?;
            event_gate();
            let shared = &self.output.shared;
            if kind == METransformNeedInput.0 as u32 {
                shared.wanted.fetch_add(1, Ordering::AcqRel);
                shared.wake();
            } else if kind == METransformHaveOutput.0 as u32 {
                self.output.pull()?;
                self.output.shared.wake();
            } else if kind == METransformDrainComplete.0 as u32 {
                *shared.drained.lock() = true;
                shared.drained_changed.notify_all();
            } else if kind == MEError.0 as u32 {
                unsafe { event.GetStatus() }
                    .and_then(|status| status.ok())
                    .context("encode")?;
            }
        }
    }
}

fn callback(mut on_unit: OnUnit) -> Box<dyn FnMut((ParsedUnit, Tag)) + Send> {
    Box::new(move |(unit, tag)| on_unit(unit, tag))
}

fn outlet(on_unit: OnUnit) -> Outlet<(ParsedUnit, Tag)> {
    Outlet::new(callback(on_unit))
}

/// Takes finished pictures out of the encoder.
struct Output {
    transform: IMFTransform,
    shared: Arc<Shared>,
    parser: StreamParser,
    /// For encoders that write into memory of ours.
    own_buffer: Option<u32>,
}

impl Output {
    /// Parameter sets that the encoder knows before the first picture. Most do not.
    fn read_header(&mut self) {
        let Ok(output) = (unsafe { self.transform.GetOutputCurrentType(0) }) else {
            return;
        };
        let attributes: &IMFAttributes = &output;
        let Ok(length) = (unsafe { attributes.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) }) else {
            return;
        };
        let mut header = vec![0; length as usize];
        if unsafe { attributes.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut header, None) }.is_ok() {
            self.parser.prime(&header);
        }
    }

    fn prepare(&mut self) -> Result<()> {
        let info = unsafe { self.transform.GetOutputStreamInfo(0) }
            .context("read the encoder's output format")?;
        let provides =
            MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0;
        self.own_buffer = (info.dwFlags & provides as u32 == 0).then_some(info.cbSize.max(1 << 16));
        Ok(())
    }

    /// Delivers one picture; false when there is none.
    fn pull(&mut self) -> Result<bool> {
        const WHAT: &str = "take a picture from the encoder";
        let sample = match self.own_buffer {
            Some(size) => {
                let create = || -> windows::core::Result<IMFSample> {
                    unsafe {
                        let sample = MFCreateSample()?;
                        sample.AddBuffer(&MFCreateMemoryBuffer(size)?)?;
                        Ok(sample)
                    }
                };
                Some(create().context(WHAT)?)
            }
            None => None,
        };
        let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
            pSample: ManuallyDrop::new(sample),
            ..Default::default()
        }];
        let mut status = 0;
        let result = unsafe { self.transform.ProcessOutput(0, &mut buffers, &mut status) };
        let [buffer] = buffers;
        // Both fields are ours to release, whatever the result.
        let sample = ManuallyDrop::into_inner(buffer.pSample);
        drop(ManuallyDrop::into_inner(buffer.pEvents));
        match result {
            Ok(()) => {}
            Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(false),
            Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                // The encoder refined its output format; agreeing is all it needs.
                unsafe {
                    self.transform
                        .GetOutputAvailableType(0, 0)
                        .and_then(|output| self.transform.SetOutputType(0, &output, 0))
                }
                .context(WHAT)?;
                self.prepare()?;
                return Ok(true);
            }
            Err(err) => return Err(err).context(WHAT),
        }
        let Some(sample) = sample else {
            return Ok(true);
        };
        let time = unsafe { sample.GetSampleTime() }.unwrap_or(i64::MIN);
        let data = sample_bytes(&sample).context(WHAT)?;
        drop(sample);
        if let Some(unit) = self.parser.parse(data)
            && let Some(tag) = self.take_tag(time)
        {
            self.shared.delivered.store(true, Ordering::Release);
            self.shared.outlet.call((unit, tag))?;
        }
        Ok(true)
    }

    /// Without B-frames output leaves in input order, so anything older was skipped by the
    /// encoder.
    fn take_tag(&self, time: i64) -> Option<Tag> {
        let mut pending = self.shared.pending.lock();
        match pending.iter().position(|(sent, _)| *sent == time) {
            Some(index) => pending.drain(..=index).next_back().map(|(_, tag)| tag),
            // Some drivers round times.
            None => pending.pop_front().map(|(_, tag)| tag),
        }
    }
}

fn sample_bytes(sample: &IMFSample) -> windows::core::Result<Bytes> {
    unsafe {
        let buffer = sample.ConvertToContiguousBuffer()?;
        let (mut start, mut length) = (std::ptr::null_mut(), 0);
        buffer.Lock(&mut start, None, Some(&mut length))?;
        let bytes = if start.is_null() {
            Bytes::new()
        } else {
            Bytes::copy_from_slice(std::slice::from_raw_parts(start, length as usize))
        };
        buffer.Unlock()?;
        Ok(bytes)
    }
}
