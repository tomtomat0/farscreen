//! One capture thread that serves any number of consumers.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, TryRecvError, bounded, unbounded};
use parking_lot::{Condvar, Mutex};
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Media::Audio::{
    DEVICE_STATE, EDataFlow, ERole, IMMDevice, IMMDeviceEnumerator, IMMNotificationClient,
    IMMNotificationClient_Impl, MMDeviceEnumerator, eConsole, eRender,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::Threading::AvSetMmThreadCharacteristicsW;
use windows::core::{PCWSTR, Result as WinResult, implement, w};

use super::endpoint::{Endpoint, MixFormat, SoundSource, default_device};
use super::timeline::{Counters, Timeline};
use crate::AudioError;
use crate::wait::{Event, Timer, wait};

/// Half the usual device period, so a burst waits 5 ms at most.
const POLL: Duration = Duration::from_millis(5);
/// A change of the default device comes as several notifications in a row.
const SETTLE: Duration = Duration::from_millis(300);
const RETRY_FIRST: Duration = Duration::from_secs(1);
const RETRY_LAST: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PcmSpec {
    /// Usually 48000 or 44100.
    pub sample_rate: u32,
    /// Frames in every block (AirPlay audio uses 352, Opus 960).
    pub block_frames: usize,
    /// Silence the loudspeakers meanwhile. Needs a [`LocalMute`].
    pub mute_local: bool,
}

/// One block of sound. Blocks follow each other without gaps in real time.
#[derive(Debug, Clone, Copy)]
pub struct PcmBlock<'a> {
    /// Index of the first frame since the subscription started.
    pub frame_index: u64,
    pub frames: usize,
    /// Every sample is zero once converted to 16 bits.
    pub silent: bool,
    /// When the first frame was played, roughly.
    pub captured: Instant,
    /// Interleaved stereo, -1 to 1.
    pub samples: &'a [f32],
}

fn to_i16(sample: f32) -> i16 {
    (sample * 32767.0).round() as i16 // the cast saturates
}

impl PcmBlock<'_> {
    /// Appends the block as signed 16-bit little-endian samples.
    pub fn write_s16le(&self, out: &mut Vec<u8>) {
        out.extend(self.samples.iter().flat_map(|s| to_i16(*s).to_le_bytes()));
    }
}

/// How well the capture runs, as totals since the subscription started.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct CaptureHealth {
    /// Frames that really came from the device.
    pub captured_frames: u64,
    /// Frames filled in, because nothing was playing or the device was late.
    pub silence_frames: u64,
    /// How often sound stopped coming. Normal whenever a program stops playing.
    pub gaps: u64,
    /// How often sound was skipped to get back to real time.
    pub skips: u64,
    /// Current speed difference between the sound device and the system clock.
    pub correction_ppm: f64,
}

impl From<Counters> for CaptureHealth {
    fn from(c: Counters) -> Self {
        Self {
            captured_frames: c.captured_frames,
            silence_frames: c.silence_frames,
            gaps: c.gaps,
            skips: c.skips,
            correction_ppm: c.correction_ppm,
        }
    }
}

/// Silences the loudspeakers while their sound is being sent.
///
/// Muting the device (`IAudioEndpointVolume::SetMute`) does it, and leaves the captured sound
/// alone with [`SoundSource::Programs`]. An implementation has to remember what the person had
/// set, undo only its own change, and cope with a device that has disappeared. All calls come from the capture thread, which is in the multithreaded apartment.
pub trait LocalMute: Send {
    /// This device is being captured and should be silent. Called again for every new device,
    /// always after `release` for the one before.
    fn engage(&mut self, device: &IMMDevice);
    /// Puts the device back as it was. Also called when the capture ends.
    fn release(&mut self);
}

type Sink = Box<dyn FnMut(PcmBlock<'_>) + Send>;

struct Consumer {
    id: u64,
    mute_local: bool,
    timeline: Timeline,
    sink: Sink,
    control: Arc<Control>,
}

#[derive(Default)]
struct Control {
    paused: AtomicBool,
    health: Mutex<CaptureHealth>,
}

enum Command {
    Add(Box<Consumer>),
    Remove(u64),
    Reopen,
    End,
}

#[derive(Clone)]
enum Status {
    Idle,
    Running(MixFormat),
    Failed(AudioError),
}

struct Shared {
    commands: Sender<Command>,
    wake: Event,
    /// The default device may be another one now.
    device_changed: AtomicBool,
    status: Mutex<Status>,
    status_changed: Condvar,
}

impl Shared {
    fn send(&self, command: Command) {
        let _ = self.commands.send(command);
        self.wake.set();
    }

    fn set_status(&self, status: Status) {
        *self.status.lock() = status;
        self.status_changed.notify_all();
    }
}

/// The sound of the whole computer. The device is open only while somebody is subscribed.
pub struct SystemAudio {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
    next_id: AtomicU64,
}

impl SystemAudio {
    /// `mute` carries out [`PcmSpec::mute_local`]. Without it, that wish is ignored.
    pub fn new(source: SoundSource, mute: Option<Box<dyn LocalMute>>) -> Result<Self, AudioError> {
        let (commands, inbox) = unbounded();
        let shared = Arc::new(Shared {
            commands,
            wake: Event::new()?,
            device_changed: AtomicBool::new(false),
            status: Mutex::new(Status::Idle),
            status_changed: Condvar::new(),
        });
        let timer = Timer::new()?;
        let for_worker = shared.clone();
        let thread = thread::Builder::new()
            .name("farscreen-sound".into())
            .spawn(move || Worker::new(for_worker, inbox, timer, source, mute).run())
            .map_err(|err| AudioError::Thread(err.to_string()))?;
        Ok(Self {
            shared,
            thread: Some(thread),
            next_id: AtomicU64::new(0),
        })
    }

    /// Delivers blocks to `sink` until the subscription is dropped, as silence when there is
    /// nothing else. `sink` runs on the capture thread and has to return within a few milliseconds.
    pub fn subscribe(
        &self,
        spec: PcmSpec,
        sink: impl FnMut(PcmBlock<'_>) + Send + 'static,
    ) -> Result<Subscription, AudioError> {
        if !(8_000..=192_000).contains(&spec.sample_rate) {
            return Err(AudioError::Parameters("the sample rate is out of range"));
        }
        if spec.block_frames == 0 || spec.block_frames > spec.sample_rate as usize {
            return Err(AudioError::Parameters(
                "a block needs between one frame and one second",
            ));
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let control = Arc::new(Control::default());
        self.shared.send(Command::Add(Box::new(Consumer {
            id,
            mute_local: spec.mute_local,
            timeline: Timeline::new(spec.sample_rate, spec.block_frames, Instant::now()),
            sink: Box::new(sink),
            control: control.clone(),
        })));
        Ok(Subscription {
            shared: self.shared.clone(),
            id,
            control,
        })
    }

    /// Waits until the device is open, or tells why it is not. The capture goes on trying either
    /// way, so a missing device is only an error for those who want it to be one.
    pub fn wait_ready(&self, timeout: Duration) -> Result<MixFormat, AudioError> {
        let end = Instant::now() + timeout;
        let mut status = self.shared.status.lock();
        loop {
            match &*status {
                Status::Running(format) => return Ok(format.clone()),
                Status::Failed(err) => return Err(err.clone()),
                Status::Idle => {}
            }
            if self
                .shared
                .status_changed
                .wait_until(&mut status, end)
                .timed_out()
            {
                return Err(AudioError::Timeout);
            }
        }
    }

    /// Opens the default device again, as if another one had become the default.
    #[doc(hidden)]
    pub fn reopen(&self) {
        self.shared.send(Command::Reopen);
    }
}

impl Drop for SystemAudio {
    fn drop(&mut self) {
        self.shared.send(Command::End);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Keeps the blocks coming. The sink may run one last time while this is being dropped.
pub struct Subscription {
    shared: Arc<Shared>,
    id: u64,
    control: Arc<Control>,
}

impl Subscription {
    /// While paused, blocks go on as silence.
    pub fn set_paused(&self, paused: bool) {
        self.control.paused.store(paused, Ordering::Relaxed);
    }

    pub fn health(&self) -> CaptureHealth {
        *self.control.health.lock()
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.shared.send(Command::Remove(self.id));
    }
}

/// Windows calls this from its own threads when a device comes, goes or becomes the default.
#[implement(IMMNotificationClient)]
struct DeviceWatcher(Arc<Shared>);

impl IMMNotificationClient_Impl for DeviceWatcher_Impl {
    fn OnDefaultDeviceChanged(&self, flow: EDataFlow, role: ERole, _: &PCWSTR) -> WinResult<()> {
        if flow == eRender && role == eConsole {
            self.0.device_changed.store(true, Ordering::Release);
            self.0.wake.set();
        }
        Ok(())
    }

    // A device that disappears also fails the next read, and the default changes with it.
    fn OnDeviceStateChanged(&self, _: &PCWSTR, _: DEVICE_STATE) -> WinResult<()> {
        Ok(())
    }

    fn OnDeviceAdded(&self, _: &PCWSTR) -> WinResult<()> {
        Ok(())
    }

    fn OnDeviceRemoved(&self, _: &PCWSTR) -> WinResult<()> {
        Ok(())
    }

    fn OnPropertyValueChanged(&self, _: &PCWSTR, _: &PROPERTYKEY) -> WinResult<()> {
        Ok(())
    }
}

/// Membership of this thread in the multithreaded apartment.
struct Apartment(bool);

impl Apartment {
    fn enter() -> Self {
        // SAFETY: plain call, paired with the one in `drop`.
        Self(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok())
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: see above. The owner makes sure that its COM objects are gone.
            unsafe { CoUninitialize() };
        }
    }
}

type Opened = Result<Endpoint, AudioError>;

struct Worker {
    shared: Arc<Shared>,
    inbox: Receiver<Command>,
    timer: Timer,
    source: SoundSource,
    mute: Option<Box<dyn LocalMute>>,
    muting: bool,
    consumers: Vec<Consumer>,
    endpoint: Option<Endpoint>,
    opening: Option<Receiver<Opened>>,
    /// Earliest time to open the device when it is not open.
    open_at: Instant,
    retry: Duration,
}

impl Worker {
    fn new(
        shared: Arc<Shared>,
        inbox: Receiver<Command>,
        timer: Timer,
        source: SoundSource,
        mute: Option<Box<dyn LocalMute>>,
    ) -> Self {
        Self {
            shared,
            inbox,
            timer,
            source,
            mute,
            muting: false,
            consumers: Vec::new(),
            endpoint: None,
            opening: None,
            open_at: Instant::now(),
            retry: RETRY_FIRST,
        }
    }

    fn run(mut self) {
        let _apartment = Apartment::enter();
        let mut task = 0;
        // Better scheduling under load. The thread works without it, too.
        // SAFETY: plain call. Windows takes the setting back when the thread ends.
        let _ = unsafe { AvSetMmThreadCharacteristicsW(w!("Audio"), &mut task) };
        if let Err(err) = self.serve() {
            tracing::error!(%err, "computer sound is not available");
            self.shared.set_status(Status::Failed(err.into()));
            // The consumers get their silence nevertheless.
            while self.wait_and_obey() {
                self.deliver(&[], 0);
            }
        }
        self.close();
    }

    fn serve(&mut self) -> WinResult<()> {
        // SAFETY: plain COM calls. The watcher is unregistered before the enumerator is released.
        let devices: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };
        let watcher: IMMNotificationClient = DeviceWatcher(self.shared.clone()).into();
        unsafe { devices.RegisterEndpointNotificationCallback(&watcher)? };
        let mut check_at = None;
        let mut samples = Vec::new();
        while self.wait_and_obey() {
            if self.consumers.is_empty() {
                if self.endpoint.is_some() || self.opening.is_some() {
                    self.close();
                    self.shared.set_status(Status::Idle);
                }
                continue;
            }
            let now = Instant::now();
            if self.shared.device_changed.swap(false, Ordering::AcqRel) {
                check_at = Some(now + SETTLE);
            }
            self.finish_opening();
            if self.opening.is_none() {
                if check_at.is_some_and(|at| now >= at) {
                    check_at = None;
                    self.follow_default(&devices);
                }
                if self.endpoint.is_none() && now >= self.open_at {
                    self.start_opening();
                }
            }
            samples.clear();
            let mut rate = 0;
            if let Some(endpoint) = &self.endpoint {
                rate = endpoint.format.sample_rate;
                if let Err(err) = endpoint.read(&mut samples) {
                    tracing::info!(%err, "the sound device went away");
                    self.close();
                    self.open_at = now + SETTLE;
                }
            }
            self.deliver(&samples, rate);
            self.update_mute();
        }
        // SAFETY: see above.
        let _ = unsafe { devices.UnregisterEndpointNotificationCallback(&watcher) };
        Ok(())
    }

    /// False when the thread should end.
    fn wait_and_obey(&mut self) -> bool {
        let deadline = (!self.consumers.is_empty()).then(|| Instant::now() + POLL);
        wait(&self.shared.wake, &self.timer, deadline);
        while let Ok(command) = self.inbox.try_recv() {
            match command {
                Command::Add(consumer) => {
                    if self.consumers.is_empty() {
                        self.open_soon();
                    }
                    self.consumers.push(*consumer);
                }
                Command::Remove(id) => self.consumers.retain(|c| c.id != id),
                Command::Reopen => {
                    self.close();
                    self.open_soon();
                }
                Command::End => return false,
            }
        }
        true
    }

    fn open_soon(&mut self) {
        self.open_at = Instant::now();
        self.retry = RETRY_FIRST;
    }

    /// Opening takes 0.3 s the first time and seconds for some Bluetooth devices. The consumers
    /// must get their blocks meanwhile, so another thread does it.
    fn start_opening(&mut self) {
        let (done, opening) = bounded(1);
        let (shared, source) = (self.shared.clone(), self.source);
        let spawned = thread::Builder::new()
            .name("farscreen-sound-open".into())
            .spawn(move || {
                let _apartment = Apartment::enter();
                // SAFETY: plain COM call.
                let devices = unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) };
                // Nobody waits for it any more when this fails, and the device is closed again.
                let _ = done.send(
                    devices
                        .map_err(AudioError::from)
                        .and_then(|d| Endpoint::open(&d, source)),
                );
                shared.wake.set();
            });
        match spawned {
            Ok(_) => self.opening = Some(opening),
            Err(err) => self.open_failed(AudioError::Thread(err.to_string())),
        }
    }

    fn finish_opening(&mut self) {
        let Some(opening) = &self.opening else { return };
        let result = match opening.try_recv() {
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                Err(AudioError::Thread("the sound device was not opened".into()))
            }
            Ok(result) => result,
        };
        self.opening = None;
        match result {
            Ok(endpoint) => {
                tracing::info!(format = ?endpoint.format, "capturing computer sound");
                self.shared
                    .set_status(Status::Running(endpoint.format.clone()));
                self.endpoint = Some(endpoint);
                self.retry = RETRY_FIRST;
            }
            Err(err) => self.open_failed(err),
        }
    }

    fn open_failed(&mut self, err: AudioError) {
        tracing::warn!(%err, "computer sound cannot be captured now");
        self.shared.set_status(Status::Failed(err));
        self.open_at = Instant::now() + self.retry;
        self.retry = (self.retry * 2).min(RETRY_LAST);
    }

    fn close(&mut self) {
        if self.endpoint.take().is_some() {
            self.consumers
                .iter_mut()
                .for_each(|c| c.timeline.interrupt());
        }
        self.opening = None;
        self.update_mute();
    }

    /// A loopback stays on the device it was opened on, so it has to move with the default.
    fn follow_default(&mut self, devices: &IMMDeviceEnumerator) {
        let current = default_device(devices).map(|(_, id)| id).ok();
        if self.endpoint.as_ref().map(|e| &e.id) != current.as_ref() || current.is_none() {
            tracing::info!("following the default sound device");
            self.close();
            self.open_soon();
        }
    }

    fn deliver(&mut self, samples: &[f32], rate: u32) {
        let now = Instant::now();
        for consumer in &mut self.consumers {
            let Consumer {
                timeline,
                sink,
                control,
                ..
            } = consumer;
            timeline.paused = control.paused.load(Ordering::Relaxed);
            timeline.push(samples, rate, now);
            timeline.deliver(now, |block| {
                sink(PcmBlock {
                    frame_index: block.frame_index,
                    frames: block.samples.len() / 2,
                    silent: block.samples.iter().all(|s| to_i16(*s) == 0),
                    captured: block.captured,
                    samples: block.samples,
                });
            });
            *control.health.lock() = timeline.counters.into();
        }
    }

    fn update_mute(&mut self) {
        let Some(mute) = &mut self.mute else { return };
        let wanted = self.consumers.iter().any(|c| c.mute_local);
        match &self.endpoint {
            Some(endpoint) if wanted => {
                if !std::mem::replace(&mut self.muting, true) {
                    mute.engage(&endpoint.device);
                }
            }
            _ => {
                if std::mem::take(&mut self.muting) {
                    mute.release();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_to_sixteen_bits() {
        let samples = [0.0, 1.0, -1.0, 2.0, 0.00001, -0.5];
        let block = PcmBlock {
            frame_index: 0,
            frames: 3,
            silent: false,
            captured: Instant::now(),
            samples: &samples,
        };
        let mut out = Vec::new();
        block.write_s16le(&mut out);
        let values: Vec<i16> = out
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| i16::from_le_bytes([b[0], b[1]]))
            .collect();
        assert_eq!(values, [0, 32767, -32767, 32767, 0, -16384]);
    }

    #[test]
    fn refuses_senseless_parameters() {
        let audio = SystemAudio::new(SoundSource::Device, None).unwrap();
        for (sample_rate, block_frames) in [(0, 960), (48000, 0), (48000, 48001)] {
            assert!(
                audio
                    .subscribe(
                        PcmSpec {
                            sample_rate,
                            block_frames,
                            mute_local: false
                        },
                        |_| {}
                    )
                    .is_err()
            );
        }
    }
}
