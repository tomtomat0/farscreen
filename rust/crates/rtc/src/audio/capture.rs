//! The sound of the computer: one capture thread for any number of consumers.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, TryRecvError, bounded, unbounded};
use parking_lot::{Condvar, Mutex};

#[cfg(windows)]
use super::apartment::Apartment;
use super::endpoint::{Devices, Endpoint, PROGRAMS_RATE, SoundSource};
use super::format::MixFormat;
use super::mute::LocalMute;
use super::priority::prioritize;
use super::source::{Consumer, Consumers, POLL, PcmSink, PcmSource, PcmSpec, Subscription};
use crate::AudioError;
use crate::error::SystemResult;
use crate::wait::{Event, Timer, wait};

/// A change of the default device comes as several notifications in a row.
const SETTLE: Duration = Duration::from_millis(300);
const RETRY_FIRST: Duration = Duration::from_secs(1);
const RETRY_LAST: Duration = Duration::from_secs(15);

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
    thread: Option<JoinHandle<()>>,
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
        let thread = thread::Builder::new()
            .name("farscreen-sound".into())
            .spawn(move || Worker::new(for_worker, inbox, timer, source, mute).run())
            .map_err(|err| AudioError::Thread(err.to_string()))?;
        Ok(Self {
            shared,
            thread: Some(thread),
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

    fn run(mut self) {
        #[cfg(windows)]
        let _apartment = Apartment::enter();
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
        self.mute = None; // which unmutes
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
        let deadline = tick.into_iter().chain(self.check_at).min();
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

    fn update_mute(&mut self, devices: &Devices) {
        let Some(mute) = &mut self.mute else { return };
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
