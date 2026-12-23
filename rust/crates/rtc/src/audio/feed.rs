//! Sound that is decoded ahead of time, such as that of a file, as a source in real time.

use std::collections::VecDeque;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use super::priority::prioritize;
use super::source::{Consumer, Consumers, POLL, PcmSink, PcmSource, PcmSpec, Subscription};
use crate::AudioError;
use crate::wait::{Event, Timer, wait};

/// Sound that may wait for its time.
const AHEAD: Duration = Duration::from_secs(2);
/// Sound that comes later than this is dropped: the pictures that belong to it are over.
const LATE: Duration = Duration::from_millis(50);

struct Chunk {
    /// When the first frame is to be heard.
    due: Instant,
    samples: Vec<f32>,
}

/// Interleaved stereo waiting for its time. Pure: the current time is passed in.
struct Schedule {
    rate: u32,
    chunks: VecDeque<Chunk>,
}

impl Schedule {
    fn time(&self, frames: usize) -> Duration {
        Duration::from_secs_f64(frames as f64 / f64::from(self.rate))
    }

    fn frames(&self, time: Duration) -> usize {
        (time.as_secs_f64() * f64::from(self.rate)) as usize
    }

    fn waiting(&self) -> Duration {
        self.time(self.chunks.iter().map(|c| c.samples.len() / 2).sum())
    }

    /// Takes the sound before `now` off the front and appends it to `out`.
    fn take(&mut self, now: Instant, out: &mut Vec<f32>) {
        while let Some(chunk) = self.chunks.front() {
            let late = now.saturating_duration_since(chunk.due);
            let total = chunk.samples.len() / 2;
            let due = self.frames(late).min(total);
            if due == 0 {
                return;
            }
            // Passed on late, it would make everything after it late as well.
            let missed = self.frames(late.saturating_sub(LATE)).min(due);
            let rest = chunk.due + self.time(due);
            out.extend_from_slice(&chunk.samples[missed * 2..due * 2]);
            if missed > 0 {
                tracing::debug!(frames = missed, "sound came too late");
            }
            if due == total {
                self.chunks.pop_front();
            } else if let Some(chunk) = self.chunks.front_mut() {
                chunk.samples.drain(..due * 2);
                chunk.due = rest;
                return;
            }
        }
    }
}

struct State {
    schedule: Schedule,
    joining: Vec<Consumer>,
    flush: bool,
    end: bool,
}

struct Shared {
    state: Mutex<State>,
    wake: Event,
}

/// Plays into its consumers what is pushed, each sample at its time, and silence in between. It is
/// never heard on this computer.
pub struct PcmFeed {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl PcmFeed {
    /// `sample_rate` is that of the pushed sound. Every consumer gets the rate it asks for.
    pub fn new(sample_rate: u32) -> Result<Self, AudioError> {
        if !(8_000..=768_000).contains(&sample_rate) {
            return Err(AudioError::Parameters("the sample rate is out of range"));
        }
        let timer = Timer::new()?;
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                schedule: Schedule {
                    rate: sample_rate,
                    chunks: VecDeque::new(),
                },
                joining: Vec::new(),
                flush: false,
                end: false,
            }),
            wake: Event::new()?,
        });
        let for_worker = shared.clone();
        let thread = thread::Builder::new()
            .name("farscreen-sound-feed".into())
            .spawn(move || run(&for_worker, &timer))
            .map_err(|err| AudioError::Thread(err.to_string()))?;
        Ok(Self {
            shared,
            thread: Some(thread),
        })
    }

    /// Adds interleaved stereo, -1 to 1, whose first frame is to be heard at `due`. Pictures that
    /// belong to it are captured at that time.
    ///
    /// False when two seconds are waiting already: try again later. Push ahead of time, because
    /// what is more than 50 ms late is dropped. A chunk normally begins where the one before ends;
    /// between the two there is silence otherwise.
    pub fn push(&self, samples: &[f32], due: Instant) -> bool {
        let mut state = self.shared.state.lock();
        let schedule = &mut state.schedule;
        if schedule.waiting() >= AHEAD {
            return false;
        }
        schedule.chunks.push_back(Chunk {
            due,
            samples: samples[..samples.len() / 2 * 2].to_vec(),
        });
        true
    }

    /// Forgets what is waiting, for a pause, a seek or another file. The consumers hear of it with
    /// the next block ([`PcmBlock::flush`](super::PcmBlock::flush)).
    pub fn flush(&self) {
        let mut state = self.shared.state.lock();
        state.schedule.chunks.clear();
        state.flush = true;
    }
}

impl PcmSource for PcmFeed {
    fn subscribe(&self, spec: PcmSpec, sink: PcmSink) -> Result<Subscription, AudioError> {
        let rate = self.shared.state.lock().schedule.rate;
        let (consumer, subscription) = Consumer::new(spec, rate, sink)?;
        self.shared.state.lock().joining.push(consumer);
        self.shared.wake.set();
        Ok(subscription)
    }
}

impl Drop for PcmFeed {
    fn drop(&mut self) {
        self.shared.state.lock().end = true;
        self.shared.wake.set();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run(shared: &Shared, timer: &Timer) {
    let _priority = prioritize();
    let mut consumers = Consumers::default();
    let mut samples = Vec::new();
    loop {
        // It also ticks without consumers, or a feeder would wait for ever to push more.
        wait(&shared.wake, timer, Some(Instant::now() + POLL));
        samples.clear();
        let now = Instant::now();
        let rate = {
            let mut state = shared.state.lock();
            if state.end {
                return;
            }
            state
                .joining
                .drain(..)
                .for_each(|joining| consumers.add(joining));
            if std::mem::take(&mut state.flush) {
                consumers.flush();
            }
            state.schedule.take(now, &mut samples);
            state.schedule.rate
        };
        consumers.tidy();
        consumers.deliver(&samples, rate, now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossbeam_channel::unbounded;

    const MS: Duration = Duration::from_millis(1);

    fn schedule(chunks: &[(u32, usize)], start: Instant) -> Schedule {
        let mut value = 0.0;
        Schedule {
            rate: 1000,
            chunks: chunks
                .iter()
                .map(|(at, frames)| Chunk {
                    due: start + MS * *at,
                    samples: (0..*frames)
                        .flat_map(|_| {
                            value += 1.0;
                            [value; 2]
                        })
                        .collect(),
                })
                .collect(),
        }
    }

    #[test]
    fn sound_leaves_at_its_time() {
        let start = Instant::now();
        let mut s = schedule(&[(10, 20), (30, 20), (100, 10)], start);
        let mut out = Vec::new();
        let mut at = |ms: u32| {
            out.clear();
            // Half a millisecond more, against rounding.
            s.take(start + MS * ms + MS / 2, &mut out);
            let left: Vec<u32> = out.as_chunks::<2>().0.iter().map(|f| f[0] as u32).collect();
            (left.first().copied(), left.len())
        };
        assert_eq!(at(9), (None, 0));
        assert_eq!(at(15), (Some(1), 5));
        assert_eq!(at(35), (Some(6), 20));
        assert_eq!(at(90), (Some(31), 10), "of 55 ms late, 5 ms are lost");
        assert_eq!(at(159), (Some(50), 1));
        assert_eq!(at(300), (None, 0));
        assert_eq!(s.waiting(), Duration::ZERO);
    }

    #[test]
    fn a_feeder_far_ahead_has_to_wait() {
        let feed = PcmFeed::new(48000).unwrap();
        let far = Instant::now() + Duration::from_secs(100);
        let chunk = vec![0.0; 96_000]; // one second
        assert!(feed.push(&chunk, far) && feed.push(&chunk, far));
        assert!(!feed.push(&chunk, far));
        feed.flush();
        assert!(feed.push(&chunk, far));
        assert!(PcmFeed::new(0).is_err());
    }

    /// Pictures get the same time stamps, so this is what keeps the lips in step.
    #[test]
    fn blocks_tell_when_their_sound_was_due() {
        let error = || {
            let feed = PcmFeed::new(44100).unwrap();
            let spec = PcmSpec {
                sample_rate: 48000,
                block_frames: 960,
                mute_local: false,
            };
            let (tell, starts) = unbounded();
            let sink = move |b: crate::audio::PcmBlock<'_>| {
                let loud = (b.samples.as_chunks::<2>().0.iter()).position(|f| f[0] > 0.25);
                if let Some(frame) = loud {
                    let _ = tell.send(b.captured + Duration::from_secs_f64(frame as f64 / 48000.0));
                }
            };
            let _subscription = feed.subscribe(spec, Box::new(sink)).unwrap();
            let due = Instant::now() + MS * 200;
            assert!(feed.push(&vec![0.5; 44100], due));
            let heard = starts.recv_timeout(Duration::from_secs(5)).unwrap();
            heard.max(due) - heard.min(due)
        };
        // On a busy computer the start can come too late and be lost.
        let errors: Vec<_> = (0..3).map(|_| error()).collect();
        assert!(errors.iter().any(|e| *e < MS * 2), "{errors:?}");
    }

    /// Without the silence in between, the receiver would play the old and the new part in a row.
    #[test]
    fn a_jump_reaches_every_consumer_once() {
        let feed = PcmFeed::new(44100).unwrap();
        let spec = PcmSpec {
            sample_rate: 44100,
            block_frames: 352,
            mute_local: true,
        };
        let (tell, blocks) = unbounded();
        let subscriptions: Vec<_> = (0..2)
            .map(|_| {
                let tell = tell.clone();
                let (mut jumps, mut after, mut expected) = (0, 0.0f32, 0);
                let sink = move |b: crate::audio::PcmBlock<'_>| {
                    assert_eq!(b.frame_index, expected);
                    expected += b.frames as u64;
                    jumps += u32::from(b.flush);
                    if jumps > 0 {
                        after = b.samples.iter().fold(after, |peak, s| peak.max(s.abs()));
                    }
                    let _ = tell.send((jumps, after, b.samples[0]));
                };
                feed.subscribe(spec, Box::new(sink)).unwrap()
            })
            .collect();
        let start = Instant::now();
        assert!(feed.push(&vec![0.5; 88200], start));
        let end = start + Duration::from_secs(5);
        while blocks.recv_deadline(end).unwrap().2 < 0.4 {}
        feed.flush();
        thread::sleep(MS * 100);
        drop(subscriptions);
        let last: Vec<_> = blocks.try_iter().collect();
        let after: Vec<_> = last.iter().filter(|(jumps, ..)| *jumps > 0).collect();
        assert!(after.len() > 8, "{last:?}");
        // Only a tail of the resampler, if anything, may be left of the old sound.
        assert!(
            after
                .iter()
                .all(|(jumps, peak, _)| *jumps == 1 && *peak == 0.0),
            "{after:?}"
        );
    }
}
