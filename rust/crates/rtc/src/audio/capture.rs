//! The sound of the computer: one capture thread for any number of consumers.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
#[cfg(windows)]
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
use crossbeam_channel::RecvTimeoutError;
use crossbeam_channel::{Receiver, Sender, TryRecvError, bounded, unbounded};
use parking_lot::{Condvar, Mutex};

#[cfg(windows)]
use super::apartment::Apartment;
use super::endpoint::{Devices, Endpoint, PROGRAMS_RATE, SoundSource};
use super::format::MixFormat;
use super::mute::LocalMute;
#[cfg(target_os = "linux")]
use super::mute::Turn;
use super::priority::prioritize;
use super::source::{Consumer, Consumers, POLL, PcmSink, PcmSource, PcmSpec, Subscription};
use crate::AudioError;
use crate::error::SystemResult;
use crate::wait::{Event, Timer, wait};

/// A change of the default device comes as several notifications in a row.
const SETTLE: Duration = Duration::from_millis(300);
const RETRY_FIRST: Duration = Duration::from_secs(1);
const RETRY_LAST: Duration = Duration::from_secs(15);
/// How long a drop waits for the loudspeakers to be on again. Usually a few milliseconds, but a sound
/// server that hangs would take seconds, and the thread that drops this has other work.
#[cfg(target_os = "linux")]
const END: Duration = Duration::from_millis(400);
/// Between two questions for the marker file.
#[cfg(target_os = "linux")]
const TURN: Duration = Duration::from_millis(100);

enum Command {
    Add(Box<Consumer>),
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
    /// A device came or went, or another one is the default now.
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
    #[cfg(windows)]
    thread: Option<JoinHandle<()>>,
    /// Closed once the thread has unmuted what it could.
    #[cfg(target_os = "linux")]
    over: Receiver<()>,
}

impl SystemAudio {
    /// `mute` carries out [`PcmSpec::mute_local`]. Without it, that wish is ignored.
    pub fn new(source: SoundSource, mute: Option<LocalMute>) -> Result<Self, AudioError> {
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
        #[cfg(target_os = "linux")]
        let (at_work, over) = bounded(0);
        let work = move || {
            let worker = Worker::new(for_worker, inbox, timer, source, mute);
            #[cfg(windows)]
            worker.run();
            #[cfg(target_os = "linux")]
            worker.run(at_work);
        };
        let thread = thread::Builder::new()
            .name("farscreen-sound".into())
            .spawn(work)
            .map_err(|err| AudioError::Thread(err.to_string()))?;
        // It ends by itself, perhaps long after this.
        #[cfg(target_os = "linux")]
        drop(thread);
        Ok(Self {
            shared,
            #[cfg(windows)]
            thread: Some(thread),
            #[cfg(target_os = "linux")]
            over,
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
        #[cfg(windows)]
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        #[cfg(target_os = "linux")]
        if self.over.recv_timeout(END) == Err(RecvTimeoutError::Timeout) {
            tracing::warn!("the sound server does not answer");
        }
    }
}

impl PcmSource for SystemAudio {
    fn subscribe(&self, spec: PcmSpec, sink: PcmSink) -> Result<Subscription, AudioError> {
        let (consumer, subscription) = Consumer::new(spec, PROGRAMS_RATE, sink)?;
        self.shared.send(Command::Add(Box::new(consumer)));
        Ok(subscription)
    }
}

type Opened = Result<Endpoint, AudioError>;

struct Worker {
    shared: Arc<Shared>,
    inbox: Receiver<Command>,
    timer: Timer,
    source: SoundSource,
    mute: Option<LocalMute>,
    /// Without it, `mute` is not used: the capture before this one is still unmuting.
    #[cfg(target_os = "linux")]
    turn: Option<Turn>,
    /// When to try again what could not be unmuted, and the pause before that.
    #[cfg(target_os = "linux")]
    unmute: Option<(Instant, Duration)>,
    consumers: Consumers,
    endpoint: Option<Endpoint>,
    opening: Option<Receiver<Opened>>,
    /// The last try to open the device failed.
    failed: bool,
    /// When to look at the devices again after a change.
    check_at: Option<Instant>,
    /// Another device may be the default now. Waits while one is being opened.
    follow: bool,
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
        mute: Option<LocalMute>,
    ) -> Self {
        Self {
            shared,
            inbox,
            timer,
            source,
            mute,
            #[cfg(target_os = "linux")]
            turn: None,
            #[cfg(target_os = "linux")]
            unmute: None,
            consumers: Consumers::default(),
            endpoint: None,
            opening: None,
            failed: false,
            check_at: None,
            follow: false,
            open_at: Instant::now(),
            retry: RETRY_FIRST,
        }
    }

    #[cfg(windows)]
    fn run(mut self) {
        let _apartment = Apartment::enter();
        self.work();
        self.mute = None; // which unmutes
    }

    #[cfg(target_os = "linux")]
    fn run(mut self, at_work: Sender<()>) {
        self.work();
        if let Some(mute) = self.mute.take() {
            mute.restore_for_good(self.turn.take(), || drop(at_work));
        }
    }

    fn work(&mut self) {
        let _priority = prioritize();
        if let Err(err) = self.serve() {
            tracing::error!(%err, "computer sound is not available");
            self.shared.set_status(Status::Failed(err.into()));
            // The consumers get their silence nevertheless.
            while self.wait_and_obey() {
                self.consumers.deliver(&[], 0, Instant::now());
            }
        }
        self.close();
    }

    fn serve(&mut self) -> SystemResult<()> {
        let shared = self.shared.clone();
        let devices = Devices::watch(move || {
            shared.device_changed.store(true, Ordering::Release);
            shared.wake.set();
        })?;
        let mut samples = Vec::new();
        self.update_mute(&devices); // a crash may have left something muted
        while self.wait_and_obey() {
            let now = Instant::now();
            if self.shared.device_changed.swap(false, Ordering::AcqRel) {
                self.check_at = Some(now + SETTLE);
            }
            if self.check_at.is_some_and(|at| now >= at) {
                self.check_at = None;
                self.follow = true;
                if let Some(mute) = &mut self.mute {
                    mute.look_again();
                }
            }
            if self.consumers.is_empty() {
                self.follow = false; // the next one opens the default anyway
                if self.endpoint.is_some() || self.opening.is_some() {
                    self.close();
                    self.shared.set_status(Status::Idle);
                }
                self.update_mute(&devices);
                #[cfg(target_os = "linux")]
                self.unmute_again(&devices, now);
                continue;
            }
            self.finish_opening();
            if self.opening.is_none() {
                if std::mem::take(&mut self.follow) {
                    self.follow_default(&devices);
                }
                if self.endpoint.is_none() && now >= self.open_at {
                    self.start_opening();
                }
            }
            samples.clear();
            let mut rate = 0;
            if let Some(endpoint) = &mut self.endpoint {
                rate = endpoint.format.sample_rate;
                match endpoint.read(&mut samples) {
                    Ok(()) => self.consumers.set_age(endpoint.age()),
                    Err(err) => {
                        tracing::info!(%err, "the sound device went away");
                        self.close();
                        self.open_at = now + SETTLE;
                    }
                }
            }
            self.consumers.deliver(&samples, rate, now);
            self.update_mute(&devices);
        }
        Ok(())
    }

    /// False when the thread should end.
    fn wait_and_obey(&mut self) -> bool {
        let tick = (!self.consumers.is_empty()).then(|| Instant::now() + POLL);
        let deadline = tick.into_iter().chain(self.check_at);
        #[cfg(target_os = "linux")]
        let deadline = deadline.chain(self.next_unmute());
        let deadline = deadline.min();
        wait(&self.shared.wake, &self.timer, deadline);
        while let Ok(command) = self.inbox.try_recv() {
            match command {
                Command::Add(consumer) => {
                    if self.consumers.is_empty() {
                        self.open_soon();
                    }
                    self.consumers.add(*consumer);
                }
                Command::Reopen => {
                    self.close();
                    self.open_soon();
                }
                Command::End => return false,
            }
        }
        self.consumers.tidy();
        true
    }

    fn open_soon(&mut self) {
        self.open_at = Instant::now();
        self.retry = RETRY_FIRST;
        self.failed = false;
    }

    /// Opening takes 0.3 s the first time and seconds for some Bluetooth devices. The consumers
    /// must get their blocks meanwhile, so another thread does it.
    fn start_opening(&mut self) {
        let (done, opening) = bounded(1);
        let (shared, source) = (self.shared.clone(), self.source);
        let spawned = thread::Builder::new()
            .name("farscreen-sound-open".into())
            .spawn(move || {
                #[cfg(windows)]
                let _apartment = Apartment::enter();
                // Nobody waits for it any more when this fails, and the device is closed again.
                let _ = done.send(Endpoint::open(source));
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
                self.failed = false;
            }
            Err(err) => self.open_failed(err),
        }
    }

    fn open_failed(&mut self, err: AudioError) {
        tracing::warn!(%err, "computer sound cannot be captured now");
        self.shared.set_status(Status::Failed(err));
        self.failed = true;
        self.open_at = Instant::now() + self.retry;
        self.retry = (self.retry * 2).min(RETRY_LAST);
    }

    fn close(&mut self) {
        if self.endpoint.take().is_some() {
            self.consumers.interrupt();
        }
        self.opening = None;
    }

    /// A loopback stays on the device it was opened on, so it has to move with the default.
    fn follow_default(&mut self, devices: &Devices) {
        let current = devices.default_id();
        if self.endpoint.as_ref().map(|e| &e.id) != current.as_ref() || current.is_none() {
            tracing::info!("following the default sound device");
            self.close();
            self.open_soon();
        }
    }

    #[cfg(target_os = "linux")]
    fn next_unmute(&self) -> Option<Instant> {
        if self.mute.is_some() && self.turn.is_none() {
            return Some(Instant::now() + TURN);
        }
        // While somebody listens nothing is tried, and a time in the past would never let it wait.
        let unmute = self.unmute.filter(|_| self.consumers.is_empty());
        unmute.map(|(at, _)| at)
    }

    /// Tries again what could not be unmuted. Only while nobody listens: a server that hangs holds
    /// this thread up for seconds.
    #[cfg(target_os = "linux")]
    fn unmute_again(&mut self, devices: &Devices, now: Instant) {
        let Some(mute) = self.mute.as_mut().filter(|mute| mute.is_behind()) else {
            self.unmute = None;
            return;
        };
        let (at, pause) = *self.unmute.get_or_insert((now + RETRY_FIRST, RETRY_FIRST));
        if now >= at {
            mute.look_again();
            self.update_mute(devices);
            let pause = (pause * 2).min(RETRY_LAST);
            self.unmute = Some((Instant::now() + pause, pause));
        }
    }

    fn update_mute(&mut self, devices: &Devices) {
        let Some(mute) = &mut self.mute else { return };
        #[cfg(target_os = "linux")]
        if self.turn.is_none() {
            self.turn = Turn::take(mute.marker());
            if self.turn.is_none() {
                return;
            }
            mute.read_again();
        }
        let captured = match &self.endpoint {
            None => None,
            Some(endpoint) => match devices.mute_switch(endpoint) {
                None => return,
                switch => switch,
            },
        };
        let captured = captured.as_ref().map(|(id, before)| (id.as_str(), *before));
        if let Some(device) = to_silence(self.consumers.want_mute(), captured, self.failed) {
            mute.silence(device);
        }
    }
}

/// The device that should be silent, given the one that is being captured and whether its sound
/// is taken before its mute switch. The outer None leaves everything as it is.
fn to_silence(wanted: bool, captured: Option<(&str, bool)>, failed: bool) -> Option<Option<&str>> {
    match captured {
        _ if !wanted => Some(None),
        // Muted, it would send silence as well.
        Some((device, before_mute)) => Some(before_mute.then_some(device)),
        None if failed => Some(None),
        // Being opened, perhaps again: no moment of noise in between.
        None => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silences_only_what_is_still_heard() {
        let programs = Some(("a", true));
        assert_eq!(to_silence(true, programs, false), Some(Some("a")));
        assert_eq!(to_silence(false, programs, false), Some(None));
        assert_eq!(to_silence(true, Some(("a", false)), false), Some(None));
        assert_eq!(to_silence(true, None, false), None);
        assert_eq!(to_silence(true, None, true), Some(None));
    }
}
