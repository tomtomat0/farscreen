//! The monitor of the default output of PulseAudio or PipeWire.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use libpulse_binding::def::BufferAttr;
use libpulse_binding::stream::{FlagSet, PeekResult, State, Stream};
use libpulse_binding::time::UnixTs;
use parking_lot::Mutex;

use super::super::format::{MixFormat, Sample};
use super::super::pulse::{Connection, LIMIT, Outputs};
use super::{PROGRAMS_RATE, SoundSource};
use crate::AudioError;
use crate::error::{SystemError, SystemResult};
use crate::wait::{Event, Timer, wait};

/// Sound comes in pieces of this length. Also makes PulseAudio play in small steps, because a
/// monitor only gets what is on its way to the device, and that can be two seconds at once.
const PIECE: Duration = Duration::from_millis(10);
/// The time of the sound is averaged over about this many pieces.
const SMOOTH: f64 = 16.0;
/// Larger differences between hearing and capturing are mistakes of a driver.
const MAX_AGE: f64 = 0.5;
/// The server answers more often than this. An older answer means that the clock was set.
const MAX_SINCE: Duration = Duration::from_secs(2);

/// Shortest time between two looks at the devices.
const PAUSE: Duration = Duration::from_millis(100);

const RETRY_FIRST: Duration = Duration::from_secs(1);
const RETRY_LAST: Duration = Duration::from_secs(5);

struct Watched {
    outputs: Mutex<Outputs>,
    changed: Box<dyn Fn() + Send + Sync>,
    end: AtomicBool,
    wake: Event,
}

/// The outputs of the sound server, and news of them until this is dropped. Goes on when the server
/// is started again.
pub(crate) struct Devices {
    watched: Arc<Watched>,
    thread: Option<JoinHandle<()>>,
}

impl Devices {
    /// `changed` is called when a device came or went, another one is the default now, or the
    /// server did one of these.
    pub fn watch(changed: impl Fn() + Send + Sync + 'static) -> SystemResult<Self> {
        let watched = Arc::new(Watched {
            outputs: Mutex::default(),
            changed: Box::new(changed),
            end: AtomicBool::new(false),
            wake: Event::new()?,
        });
        let timer = Timer::new()?;
        let for_thread = watched.clone();
        let thread = thread::Builder::new()
            .name("farscreen-sound-list".into())
            .spawn(move || for_thread.run(&timer))
            .map_err(|err| SystemError::new("start a thread", err))?;
        Ok(Self {
            watched,
            thread: Some(thread),
        })
    }

    /// The device that is played on now.
    pub fn default_id(&self) -> Option<String> {
        let outputs = self.watched.outputs.lock();
        outputs.default_sink().map(|sink| sink.name.clone())
    }

    /// What silences `endpoint` for [`LocalMute`](super::super::LocalMute), and whether its sound
    /// is still captured then. The outer None: not known yet.
    pub fn mute_switch(&self, endpoint: &Endpoint) -> Option<(String, bool)> {
        let switch = self.watched.outputs.lock().switch(&endpoint.id)?;
        Some(switch.map_or((endpoint.id.clone(), false), |switch| {
            (switch.to_string(), true)
        }))
    }
}

impl Drop for Devices {
    fn drop(&mut self) {
        self.watched.end.store(true, Ordering::Release);
        self.watched.wake.set();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Watched {
    fn run(&self, timer: &Timer) {
        let mut retry = RETRY_FIRST;
        while let Err(err) = self.listen() {
            if *self.outputs.lock() == Outputs::default() {
                tracing::debug!(%err, "there is no sound server");
            } else {
                tracing::info!(%err, "the sound server went away");
                self.publish(Outputs::default());
                retry = RETRY_FIRST;
            }
            let until = Instant::now() + retry;
            while !self.end.load(Ordering::Acquire) && Instant::now() < until {
                wait(&self.wake, timer, Some(until));
            }
            if self.end.load(Ordering::Acquire) {
                return;
            }
            retry = (retry * 2).min(RETRY_LAST);
        }
    }

    /// Returns when it should end. An error is the end of the connection.
    fn listen(&self) -> SystemResult<()> {
        const WHAT: &str = "watch the sound devices";
        let mut server = Connection::open()?;
        let (news, end) = (Rc::new(Cell::new(true)), Rc::new(Cell::new(false)));
        let _woken = server.watch(self.wake.as_raw_fd(), end.clone())?;
        server.subscribe(news.clone())?;
        while !end.get() {
            if !news.take() {
                server.turn(WHAT, None)?;
                continue;
            }
            // PipeWire 1.0.5 sometimes does not tell a connection that another output is the
            // default one now, and then also answers wrong when it is asked. A new connection
            // knows. The occasion to ask it comes at the latest with the first sound that plays
            // there, because that changes the state of the output.
            let outputs = Connection::open()?.outputs()?;
            self.publish(outputs);
            // The volume control of a desktop sends news all the time while somebody moves it.
            let pause = Instant::now() + PAUSE;
            while !end.get() && Instant::now() < pause {
                server.turn(WHAT, Some(pause))?;
            }
        }
        Ok(())
    }

    fn publish(&self, outputs: Outputs) {
        let before = std::mem::replace(&mut *self.outputs.lock(), outputs.clone());
        if !before.is_same_choice(&outputs) {
            (self.changed)();
        }
    }
}

/// When the server last said where it is, on a clock that nobody sets.
#[derive(Default)]
struct Answer(Option<(UnixTs, Option<Instant>)>);

impl Answer {
    /// How long ago that was. `age` is what the system clock says, which counts only when the
    /// answer is new.
    fn since(&mut self, at: UnixTs, age: Duration, now: Instant) -> Option<Duration> {
        let known = self.0.filter(|(known, _)| *known == at);
        let (_, taken) = *self.0.insert(known.unwrap_or_else(|| {
            let taken = (age < MAX_SINCE).then(|| now.checked_sub(age));
            (at, taken.flatten())
        }));
        taken.map(|taken| now.saturating_duration_since(taken))
    }
}

pub(crate) struct Endpoint {
    /// Name of the output that was the default one when this was opened.
    pub id: String,
    pub format: MixFormat,
    // Before the connection, which it uses until it is dropped.
    stream: Stream,
    server: Connection,
    moved: Rc<Cell<bool>>,
    answer: Answer,
    age: Option<f64>,
}

// SAFETY: the objects of libpulse belong to no thread, they must only not be used by two at once.
// Everything that shares the reference counts inside is in here, so it changes threads together.
unsafe impl Send for Endpoint {}

impl Endpoint {
    /// Both sources are the monitor of the default output: Linux knows no other.
    pub fn open(_source: SoundSource) -> Result<Self, AudioError> {
        const WHAT: &str = "capture the sound output";
        let mut server = Connection::open()?;
        let outputs = server.outputs()?;
        let sink = outputs
            .default_sink()
            .ok_or_else(|| SystemError::new(WHAT, "there is no sound output"))?;
        let monitor = (sink.monitor.as_deref())
            .ok_or_else(|| SystemError::new(WHAT, "the output cannot be listened to"))?;
        let mut stream = server.stream("Computer sound", PROGRAMS_RATE)?;
        let moved = Rc::new(Cell::new(false));
        let tell = moved.clone();
        stream.set_moved_callback(Some(Box::new(move || tell.set(true))));

        let format = MixFormat::new(PROGRAMS_RATE, 2, Sample::F32, 0);
        let piece = PIECE.as_millis() as u32 * PROGRAMS_RATE / 1000 * format.frame_bytes() as u32;
        let buffers = BufferAttr {
            maxlength: u32::MAX,
            fragsize: piece,
            ..Default::default()
        };
        // Without DONT_MOVE, the server would go on with the microphone when the output is gone.
        let flags = FlagSet::DONT_MOVE | FlagSet::ADJUST_LATENCY | FlagSet::AUTO_TIMING_UPDATE;
        stream
            .connect_record(Some(monitor), Some(&buffers), flags)
            .map_err(|err| SystemError::new(WHAT, err))?;
        let limit = Instant::now() + LIMIT;
        loop {
            match stream.get_state() {
                State::Ready => break,
                State::Failed | State::Terminated => return Err(server.error(WHAT).into()),
                State::Unconnected | State::Creating => server.wait(WHAT, limit)?,
            }
        }
        // Nothing but the output may ever be captured, whatever the rules of the server say.
        let source = (stream.get_device_name(), stream.get_device_index());
        if source.0.as_deref() != Some(monitor) {
            tracing::warn!(?source, monitor, "the sound server offered another source");
            return Err(SystemError::new(WHAT, "the server offers another source").into());
        }
        Ok(Self {
            id: sink.name.clone(),
            format,
            stream,
            server,
            moved,
            answer: Answer::default(),
            age: None,
        })
    }

    /// Appends everything captured since the last call as interleaved stereo.
    pub fn read(&mut self, out: &mut Vec<f32>) -> SystemResult<()> {
        const WHAT: &str = "read from the sound output";
        self.server.catch_up(WHAT)?;
        if self.stream.get_state() != State::Ready {
            return Err(self.server.error(WHAT));
        }
        if self.moved.get() {
            return Err(SystemError::new(WHAT, "the server moved the capture"));
        }
        let failed = |err| SystemError::new(WHAT, err);
        let before = out.len();
        loop {
            match self.stream.peek().map_err(failed)? {
                PeekResult::Empty => break,
                PeekResult::Hole(bytes) => {
                    let frames = bytes / self.format.frame_bytes();
                    out.resize(out.len() + frames * 2, 0.0);
                }
                PeekResult::Data(data) => self.format.to_stereo(data, out),
            }
            self.stream.discard().map_err(failed)?;
        }
        if out.len() > before {
            self.measure_age();
        }
        Ok(())
    }

    fn measure_age(&mut self) {
        // From the last answer of the server. The latency that libpulse interpolates is wrong by up to
        // 30 ms for seconds after an answer came late, as it guesses the speed of the clock from it.
        let Some(info) = self.stream.get_timing_info() else {
            return;
        };
        if info.write_index_corrupt != 0 || info.read_index_corrupt != 0 {
            return;
        }
        let bytes = f64::from(self.format.sample_rate) * self.format.frame_bytes() as f64;
        let since = Duration::from_micros(info.timestamp.age().0);
        let Some(since) = (self.answer).since(info.timestamp, since, Instant::now()) else {
            return;
        };
        let age = (info.write_index - info.read_index) as f64 / bytes
            + since.as_secs_f64()
            + (info.source_usec.0 as f64 - info.sink_usec.0 as f64) / 1e6;
        let age = age.clamp(-MAX_AGE, MAX_AGE);
        self.age = Some(self.age.map_or(age, |old| old + (age - old) / SMOOTH));
    }

    /// How many seconds ago the last sound was heard that [`read`](Self::read) returned. Below
    /// zero when it is still on its way to the loudspeaker.
    pub fn age(&self) -> f64 {
        self.age.unwrap_or(0.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use libpulse_binding::time::MicroSeconds;

    #[test]
    fn setting_the_system_clock_does_not_make_an_answer_older() {
        let ms = Duration::from_millis;
        let (first, now) = (UnixTs::now(), Instant::now());
        let second = first + MicroSeconds(1_500_000);
        let mut answer = Answer::default();
        assert_eq!(answer.since(first, ms(20), now), Some(ms(20)));
        // The clock jumps by a second, or by an hour.
        assert_eq!(answer.since(first, ms(1030), now + ms(10)), Some(ms(30)));
        let hour = ms(3_600_000);
        assert_eq!(answer.since(first, hour, now + ms(20)), Some(ms(40)));
        // It jumped between an answer and the first look at it.
        let now = now + ms(1500);
        assert_eq!(answer.since(second, hour, now), None);
        assert_eq!(answer.since(second, ms(10), now + ms(10)), None);
        assert_eq!(answer.since(first, ms(5), now + ms(20)), Some(ms(5)));
    }
}
