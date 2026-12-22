//! What every source of sound has in common: consumers, each with its own clock, queue and thread.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW,
};
use windows::core::w;

use super::timeline::{Counters, Timeline};
use crate::AudioError;

/// How often a source looks for new sound. Half the usual device period, so a burst waits 5 ms at
/// most.
pub(super) const POLL: Duration = Duration::from_millis(5);
/// Sound that may wait for a slow consumer. Enough for a hiccup of the computer, and little enough
/// that the sound is not late for good afterwards.
const QUEUE: Duration = Duration::from_millis(500);
/// Sinks return quickly. One that hangs must not take the thread along that ends its subscription.
const LAST_BLOCK: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PcmSpec {
    /// Usually 48000 or 44100.
    pub sample_rate: u32,
    /// Frames in every block (AirPlay audio uses 352, Opus 960).
    pub block_frames: usize,
    /// Silence the loudspeakers meanwhile. Needs a [`LocalMute`](super::LocalMute); sources that
    /// are not heard here anyway ignore it.
    pub mute_local: bool,
}

impl PcmSpec {
    fn check(&self) -> Result<(), AudioError> {
        if !(8_000..=192_000).contains(&self.sample_rate) {
            return Err(AudioError::Parameters("the sample rate is out of range"));
        }
        if self.block_frames == 0 || self.block_frames > self.sample_rate as usize {
            return Err(AudioError::Parameters(
                "a block needs between one frame and one second",
            ));
        }
        Ok(())
    }
}

/// One block of sound. Blocks follow each other in real time, as silence when there is nothing
/// else. Only a consumer that falls behind misses some.
#[derive(Debug, Clone, Copy)]
pub struct PcmBlock<'a> {
    /// Index of the first frame since the subscription started. A jump means that blocks were
    /// dropped, because the sink was too slow.
    pub frame_index: u64,
    pub frames: usize,
    /// Every sample is zero once converted to 16 bits.
    pub silent: bool,
    /// The source jumped, for example to another place in the file. What came before this block
    /// and was not played yet should not be played any more.
    pub flush: bool,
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

/// How well a source runs, as totals since the subscription started.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct CaptureHealth {
    /// Frames that really came from the device or file.
    pub captured_frames: u64,
    /// Frames filled in, because nothing was playing or the device was late.
    pub silence_frames: u64,
    /// How often sound stopped coming. Normal whenever a program stops playing.
    pub gaps: u64,
    /// How often sound was skipped to get back to real time.
    pub skips: u64,
    /// Blocks this consumer never got, because it was too slow.
    pub dropped_blocks: u64,
    /// Current speed difference between the sound device and the system clock.
    pub correction_ppm: f64,
}

impl CaptureHealth {
    fn new(c: Counters, dropped_blocks: u64) -> Self {
        Self {
            captured_frames: c.captured_frames,
            silence_frames: c.silence_frames,
            gaps: c.gaps,
            skips: c.skips,
            dropped_blocks,
            correction_ppm: c.correction_ppm,
        }
    }
}

/// Takes the blocks of one subscription.
pub type PcmSink = Box<dyn FnMut(PcmBlock<'_>) + Send>;

/// Something that sounds in real time: the computer ([`SystemAudio`](super::SystemAudio)) or a
/// file ([`PcmFeed`](super::PcmFeed)).
pub trait PcmSource {
    /// Delivers blocks to `sink` until the subscription is dropped.
    ///
    /// `sink` runs on a thread of its own, so it delays neither the source nor other consumers.
    /// When it falls behind by more than half a second, the oldest waiting blocks are dropped. A
    /// sink that panics ends only its own subscription.
    fn subscribe(&self, spec: PcmSpec, sink: PcmSink) -> Result<Subscription, AudioError>;
}

struct Waiting {
    frame_index: u64,
    flush: bool,
    captured: Instant,
    samples: Vec<f32>,
}

#[derive(Default)]
struct QueueState {
    blocks: VecDeque<Waiting>,
    dropped: u64,
    /// Nothing more is delivered.
    closed: bool,
    /// The thread of the consumer is over.
    finished: bool,
}

/// Between the thread of the source and that of one consumer. Pushing never waits.
struct Queue {
    limit: usize,
    state: Mutex<QueueState>,
    changed: Condvar,
}

impl Queue {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            state: Mutex::default(),
            changed: Condvar::new(),
        }
    }

    fn push(&self, block: Waiting) {
        let mut state = self.state.lock();
        if state.closed {
            return;
        }
        state.blocks.push_back(block);
        while state.blocks.len() > self.limit {
            let Some(old) = state.blocks.pop_front() else {
                break;
            };
            state.dropped += 1;
            // The news of a jump must arrive, even if its block does not.
            if let Some(next) = state.blocks.front_mut() {
                next.flush |= old.flush;
            }
        }
        drop(state);
        self.changed.notify_all();
    }

    /// Waits for the next block. None when the subscription is over.
    fn pop(&self) -> Option<Waiting> {
        let mut state = self.state.lock();
        loop {
            if state.closed {
                return None;
            }
            if let Some(block) = state.blocks.pop_front() {
                return Some(block);
            }
            self.changed.wait(&mut state);
        }
    }

    fn close(&self) {
        let mut state = self.state.lock();
        state.closed = true;
        state.blocks.clear();
        drop(state);
        self.changed.notify_all();
    }

    fn finish(&self) {
        self.close();
        self.state.lock().finished = true;
        self.changed.notify_all();
    }

    /// False when the consumer's thread is still busy with its last block.
    fn wait_finished(&self, limit: Duration) -> bool {
        let mut state = self.state.lock();
        self.changed
            .wait_while_for(&mut state, |s| !s.finished, limit);
        state.finished
    }
}

struct Control {
    queue: Queue,
    paused: AtomicBool,
    health: Mutex<CaptureHealth>,
}

/// Also reports the end of the thread when the sink panicked.
struct Finish(Arc<Control>);

impl Drop for Finish {
    fn drop(&mut self) {
        self.0.queue.finish();
    }
}

fn serve(control: &Control, mut sink: PcmSink) {
    let _priority = prioritize();
    while let Some(block) = control.queue.pop() {
        sink(PcmBlock {
            frame_index: block.frame_index,
            frames: block.samples.len() / 2,
            silent: block.samples.iter().all(|s| to_i16(*s) == 0),
            flush: block.flush,
            captured: block.captured,
            samples: &block.samples,
        });
    }
}

/// Better scheduling under load, until it is dropped on the same thread. Windows does not close the
/// handle when the thread ends.
pub(super) struct Priority(Option<HANDLE>);

/// Threads work without it, too.
pub(super) fn prioritize() -> Priority {
    let mut task = 0;
    // SAFETY: plain call with a constant name.
    Priority(unsafe { AvSetMmThreadCharacteristicsW(w!("Audio"), &mut task) }.ok())
}

impl Drop for Priority {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            // SAFETY: from AvSetMmThreadCharacteristicsW, given back once.
            let _ = unsafe { AvRevertMmThreadCharacteristics(handle) };
        }
    }
}

/// The source's side of a subscription.
pub(super) struct Consumer {
    mute_local: bool,
    timeline: Timeline,
    flush: bool,
    control: Arc<Control>,
}

impl Consumer {
    /// Starts the consumer's thread. The source has to take the consumer over. `rate` is that of
    /// the sound which will probably come.
    pub fn new(
        spec: PcmSpec,
        rate: u32,
        sink: PcmSink,
    ) -> Result<(Self, Subscription), AudioError> {
        spec.check()?;
        let blocks = QUEUE.as_millis() as usize * spec.sample_rate as usize / 1000;
        let control = Arc::new(Control {
            queue: Queue::new((blocks / spec.block_frames).max(2)),
            paused: AtomicBool::new(false),
            health: Mutex::default(),
        });
        let finish = Finish(control.clone());
        let thread = thread::Builder::new()
            .name("farscreen-sound-out".into())
            .spawn(move || serve(&finish.0, sink))
            .map_err(|err| AudioError::Thread(err.to_string()))?
            .thread()
            .id();
        let consumer = Self {
            mute_local: spec.mute_local,
            timeline: Timeline::start(rate, spec.sample_rate, spec.block_frames),
            flush: false,
            control: control.clone(),
        };
        Ok((consumer, Subscription { control, thread }))
    }
}

impl Drop for Consumer {
    fn drop(&mut self) {
        self.control.queue.close();
    }
}

/// Keeps the blocks coming. Dropping it waits for the sink to return, at most a second, so
/// afterwards nothing is delivered any more.
pub struct Subscription {
    control: Arc<Control>,
    thread: ThreadId,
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
        self.control.queue.close();
        // Dropped inside its own sink, the thread cannot wait for itself.
        if self.thread != thread::current().id() && !self.control.queue.wait_finished(LAST_BLOCK) {
            tracing::error!("a sound consumer hangs, its thread is left behind");
        }
    }
}

/// All consumers of one source.
#[derive(Default)]
pub(super) struct Consumers(Vec<Consumer>);

impl Consumers {
    pub fn add(&mut self, consumer: Consumer) {
        self.0.push(consumer);
    }

    /// Lets go of those whose subscription is over.
    pub fn tidy(&mut self) {
        self.0.retain(|c| !c.control.queue.state.lock().closed);
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn want_mute(&self) -> bool {
        self.0.iter().any(|c| c.mute_local)
    }

    /// What comes next does not continue what came before.
    pub fn interrupt(&mut self) {
        self.0.iter_mut().for_each(|c| c.timeline.interrupt());
    }

    /// Like `interrupt`, and what came before is not wanted any more.
    pub fn flush(&mut self) {
        for consumer in &mut self.0 {
            consumer.timeline.flush();
            consumer.flush = true;
        }
    }

    /// Takes sound that is heard now and passes on every block that is due.
    pub fn deliver(&mut self, samples: &[f32], rate: u32, now: Instant) {
        for consumer in &mut self.0 {
            let Consumer {
                timeline,
                flush,
                control,
                ..
            } = consumer;
            timeline.paused = control.paused.load(Ordering::Relaxed);
            timeline.push(samples, rate, now);
            timeline.deliver(now, |block| {
                control.queue.push(Waiting {
                    frame_index: block.frame_index,
                    flush: std::mem::take(flush),
                    captured: block.captured,
                    samples: block.samples.to_vec(),
                });
            });
            let dropped = control.queue.state.lock().dropped;
            *control.health.lock() = CaptureHealth::new(timeline.counters, dropped);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossbeam_channel::{bounded, unbounded};

    const MS: Duration = Duration::from_millis(1);
    const SPEC: PcmSpec = PcmSpec {
        sample_rate: 48000,
        block_frames: 480,
        mute_local: false,
    };

    /// Lets `consumers` run for `ms` in a moment, counted from `from`.
    fn run(consumers: &mut Consumers, from: Instant, ms: std::ops::Range<u32>) {
        for ms in ms.step_by(10) {
            consumers.deliver(&[0.5; 960], 48000, from + MS * ms);
        }
    }

    #[test]
    fn converts_to_sixteen_bits() {
        let samples = [0.0, 1.0, -1.0, 2.0, 0.00001, -0.5];
        let block = PcmBlock {
            frame_index: 0,
            frames: 3,
            silent: false,
            flush: false,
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
        for (sample_rate, block_frames) in [(0, 960), (48000, 0), (48000, 48001)] {
            let spec = PcmSpec {
                sample_rate,
                block_frames,
                mute_local: false,
            };
            assert!(Consumer::new(spec, 48000, Box::new(|_| {})).is_err());
        }
    }

    #[test]
    fn a_slow_consumer_loses_its_oldest_blocks_and_delays_nobody() {
        let (go_on, blocked) = bounded::<()>(0);
        let (entered, inside) = unbounded();
        let (tell_slow, slow) = unbounded();
        let (tell_fast, fast) = unbounded();
        let mut consumers = Consumers::default();
        let (consumer, slow_subscription) = Consumer::new(
            SPEC,
            48000,
            Box::new(move |b| {
                let _ = entered.send(());
                let _ = blocked.recv();
                let _ = tell_slow.send((b.frame_index / 480, b.flush));
            }),
        )
        .unwrap();
        consumers.add(consumer);
        let (consumer, fast_subscription) = Consumer::new(
            SPEC,
            48000,
            Box::new(move |b| tell_fast.send(b.frame_index / 480).unwrap()),
        )
        .unwrap();
        consumers.add(consumer);

        // Not before the clocks of the consumers started.
        let start = Instant::now();
        run(&mut consumers, start, 0..100);
        inside.recv_timeout(Duration::from_secs(5)).unwrap();
        consumers.flush();
        let before = Instant::now();
        // In small steps, or the fast one would lose some as well.
        let mut got = Vec::new();
        for part in 10..200 {
            run(&mut consumers, start, part * 10..part * 10 + 10);
            while got.len() < part as usize {
                got.push(fast.recv_timeout(Duration::from_secs(5)).unwrap());
            }
        }
        assert!(before.elapsed() < Duration::from_secs(2), "somebody waited");
        assert!(got.iter().copied().eq(0..got.len() as u64), "{got:?}");
        assert_eq!(fast_subscription.health().dropped_blocks, 0);

        let lost = slow_subscription.health().dropped_blocks;
        // Its clock started before the second consumer was made, so there may be a few more.
        assert!((140..200).contains(&lost), "{lost}");
        drop(go_on);
        let first = slow.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(first, (0, false));
        let rest: Vec<_> = (0..50)
            .map(|_| slow.recv_timeout(Duration::from_secs(5)).unwrap())
            .collect();
        assert_eq!(rest[0], (1 + lost, true), "the jump was lost");
        assert!(rest.windows(2).all(|w| w[1] == (w[0].0 + 1, false)));
    }

    #[test]
    fn nothing_is_delivered_after_the_end() {
        let (go_on, blocked) = bounded::<()>(0);
        let (entered, inside) = unbounded();
        let mut consumers = Consumers::default();
        let (consumer, subscription) = Consumer::new(
            SPEC,
            48000,
            Box::new(move |_| {
                let _ = entered.send(());
                let _ = blocked.recv();
            }),
        )
        .unwrap();
        consumers.add(consumer);
        run(&mut consumers, Instant::now(), 0..200);
        inside.recv_timeout(Duration::from_secs(5)).unwrap();
        let control = subscription.control.clone();
        let release = thread::spawn(move || {
            while !control.queue.state.lock().closed {
                thread::sleep(MS);
            }
            drop(go_on);
        });
        drop(subscription);
        release.join().unwrap();
        assert!(inside.recv_timeout(Duration::from_secs(5)).is_err());
        consumers.tidy();
        assert!(consumers.is_empty());
    }

    #[test]
    fn a_panicking_sink_ends_only_itself() {
        let mut consumers = Consumers::default();
        let (consumer, subscription) =
            Consumer::new(SPEC, 48000, Box::new(|_| panic!("on purpose"))).unwrap();
        consumers.add(consumer);
        run(&mut consumers, Instant::now(), 0..50);
        assert!(subscription.control.queue.wait_finished(MS * 5000));
        consumers.tidy();
        assert!(consumers.is_empty());
    }

    #[test]
    fn a_hanging_sink_is_left_behind() {
        let (_never, blocked) = bounded::<()>(0);
        let (entered, inside) = unbounded();
        let mut consumers = Consumers::default();
        let (consumer, subscription) = Consumer::new(
            SPEC,
            48000,
            Box::new(move |_| {
                let _ = entered.send(());
                let _ = blocked.recv();
            }),
        )
        .unwrap();
        consumers.add(consumer);
        run(&mut consumers, Instant::now(), 0..50);
        inside.recv_timeout(Duration::from_secs(5)).unwrap();
        let start = Instant::now();
        drop(subscription);
        assert!(start.elapsed() < LAST_BLOCK * 3);
    }
}
