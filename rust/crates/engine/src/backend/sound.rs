//! Sound for the outputs: blocks for AirPlay writers, AAC for streams, Opus through rtc.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use farscreen_codec::{AAC_FRAME, AacEncoder};
use farscreen_core::{MediaPacket, PcmBlock, PcmWriter, pcm_from_f32};
use farscreen_rtc::audio::{self, PcmSink, PcmSource, PcmSpec, Subscription};
use farscreen_rtc::sound::SoundTrack;
use parking_lot::Mutex;
use tokio::sync::mpsc;

use crate::clock;

/// The rate of AAC in streams (5.1): streams writes 48 kHz into its headers.
pub(crate) const AAC_RATE: u32 = 48_000;

/// A running sound part of a pipeline. Dropping it ends it, waiting up to a second for its thread.
pub(crate) enum SoundPart {
    Track(SoundTrack),
    Blocks(Subscription),
}

impl SoundPart {
    pub(crate) fn set_paused(&self, paused: bool) {
        match self {
            Self::Track(track) => track.set_paused(paused),
            Self::Blocks(subscription) => subscription.set_paused(paused),
        }
    }
}

/// A writer that outlives the subscriptions feeding it, when the input changes.
pub(crate) struct PcmOut {
    state: Mutex<PcmState>,
    flush: AtomicBool,
    pub(crate) sample_rate: u32,
    pub(crate) block_frames: u32,
}

struct PcmState {
    writer: Box<dyn PcmWriter>,
    /// The first frame of the next block, counted over all subscriptions.
    next_frame: u64,
}

impl PcmOut {
    pub(crate) fn new(writer: Box<dyn PcmWriter>, sample_rate: u32, block_frames: u32) -> Self {
        Self {
            state: Mutex::new(PcmState {
                writer,
                next_frame: 0,
            }),
            flush: AtomicBool::new(false),
            sample_rate,
            block_frames,
        }
    }

    /// The receiver drops what it still has, before the next block.
    pub(crate) fn flush_next(&self) {
        self.flush.store(true, Ordering::Release);
    }

    /// Feeds the writer from `source` until the subscription is dropped.
    pub(crate) fn subscribe(
        self: &Arc<Self>,
        source: &dyn PcmSource,
        mute_local: bool,
    ) -> Result<Subscription, farscreen_rtc::AudioError> {
        let spec = PcmSpec {
            sample_rate: self.sample_rate,
            block_frames: self.block_frames as usize,
            mute_local,
        };
        source.subscribe(spec, self.sink())
    }

    fn sink(self: &Arc<Self>) -> PcmSink {
        let out = self.clone();
        // Where frame 0 of this subscription lands in the count of the writer.
        let mut base: Option<u64> = None;
        Box::new(move |block: audio::PcmBlock<'_>| {
            let mut state = out.state.lock();
            if out.flush.swap(false, Ordering::AcqRel) || block.flush {
                state.writer.flush();
            }
            let start = *base.get_or_insert(state.next_frame);
            let first_frame = start + block.frame_index;
            state.next_frame = first_frame + block.frames as u64;
            let pcm = PcmBlock {
                samples: pcm_from_f32(block.samples),
                first_frame,
                silent: block.silent,
                captured: clock::media_time(block.captured),
            };
            state.writer.write(pcm);
        })
    }
}

/// AAC for one `Packets` output, sent into its queue.
pub(crate) fn aac(
    source: &dyn PcmSource,
    to: mpsc::Sender<MediaPacket>,
    kbps: u32,
    mute_local: bool,
    dropped: Arc<AtomicU64>,
) -> Result<Subscription, crate::backend::OpenError> {
    let mut encoder = AacEncoder::new(AAC_RATE, kbps)?;
    let spec = PcmSpec {
        sample_rate: AAC_RATE,
        block_frames: AAC_FRAME as usize,
        mute_local,
    };
    let sink = move |block: audio::PcmBlock<'_>| {
        if block.flush
            && let Err(err) = encoder.reset()
        {
            tracing::warn!(%err, "the AAC encoder was not reset");
        }
        let pcm = PcmBlock {
            samples: pcm_from_f32(block.samples),
            first_frame: block.frame_index,
            silent: block.silent,
            captured: clock::media_time(block.captured),
        };
        match encoder.encode(&pcm) {
            Ok(frames) => {
                for frame in frames {
                    if to.try_send(MediaPacket::Sound(frame)).is_err() {
                        dropped.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            Err(err) => tracing::warn!(%err, "sound was not encoded"),
        }
    };
    Ok(source.subscribe(spec, Box::new(sink))?)
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use farscreen_rtc::audio::PcmFeed;

    use super::*;

    #[derive(Default)]
    struct Seen {
        blocks: Vec<(u64, usize, bool)>,
        flushes: Vec<usize>,
    }

    struct Writer(Arc<Mutex<Seen>>);

    impl PcmWriter for Writer {
        fn write(&mut self, block: PcmBlock) {
            let silent = block.silent;
            (self.0.lock().blocks).push((block.first_frame, block.samples.len() / 2, silent));
        }

        fn flush(&mut self) {
            let mut seen = self.0.lock();
            let at = seen.blocks.len();
            seen.flushes.push(at);
        }
    }

    /// The count of frames goes on over a change of the input, and the receiver drops what it
    /// had in between. Tone of amplitude 0.001 into a feed, which is never heard here.
    #[test]
    fn blocks_go_on_over_a_new_input() {
        let seen = Arc::new(Mutex::new(Seen::default()));
        let out = Arc::new(PcmOut::new(Box::new(Writer(seen.clone())), 44_100, 352));
        let tone: Vec<f32> = (0..44_100 * 2)
            .map(|n| (n as f32 * 0.07).sin() * 0.001)
            .collect();
        let first = PcmFeed::new(44_100).unwrap();
        let subscription = out.subscribe(&first, false).unwrap();
        assert!(first.push(&tone[..8820], Instant::now() + Duration::from_millis(20)));
        std::thread::sleep(Duration::from_millis(300));
        drop(subscription);
        let before = seen.lock().blocks.len();
        assert!(before > 10, "{before}");

        out.flush_next();
        let second = PcmFeed::new(48_000).unwrap();
        let subscription = out.subscribe(&second, false).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        drop(subscription);

        let seen = seen.lock();
        assert_eq!(seen.flushes, [before]);
        let mut next = 0;
        for (first_frame, frames, _) in &seen.blocks {
            assert_eq!(*frames, 352);
            assert_eq!(*first_frame, next);
            next += 352;
        }
        assert!(seen.blocks.iter().any(|b| !b.2), "the tone is not silent");
    }

    #[test]
    fn a_gap_at_the_start_of_a_replacement_subscription_is_counted() {
        let seen = Arc::new(Mutex::new(Seen::default()));
        let out = Arc::new(PcmOut::new(Box::new(Writer(seen.clone())), 44_100, 352));
        let block = |frame_index| audio::PcmBlock {
            frame_index,
            frames: 352,
            silent: true,
            flush: false,
            captured: Instant::now(),
            samples: &[0.0; 704],
        };
        out.sink()(block(0));
        out.flush_next();
        let mut next = out.sink();
        next(block(704));
        next(block(1056));
        let seen = seen.lock();
        assert_eq!(seen.flushes, [1]);
        assert_eq!(
            seen.blocks,
            [(0, 352, true), (1056, 352, true), (1408, 352, true)]
        );
    }

    #[test]
    fn asking_for_a_flush_does_not_wait_for_a_busy_audio_writer() {
        struct SlowWriter {
            entered: crossbeam_channel::Sender<()>,
            release: crossbeam_channel::Receiver<()>,
        }

        impl PcmWriter for SlowWriter {
            fn write(&mut self, _: PcmBlock) {
                self.entered.send(()).unwrap();
                let _ = self.release.recv_timeout(Duration::from_secs(3));
            }

            fn flush(&mut self) {}
        }

        let (entered, busy) = crossbeam_channel::bounded(1);
        let (release, gate) = crossbeam_channel::bounded(1);
        let out = Arc::new(PcmOut::new(
            Box::new(SlowWriter {
                entered,
                release: gate,
            }),
            44_100,
            352,
        ));
        let mut sink = out.sink();
        let writer = std::thread::spawn(move || {
            sink(audio::PcmBlock {
                frame_index: 0,
                frames: 352,
                silent: true,
                flush: false,
                captured: Instant::now(),
                samples: &[0.0; 704],
            })
        });
        busy.recv_timeout(Duration::from_secs(2)).unwrap();
        let (done, finished) = crossbeam_channel::bounded(1);
        let control = std::thread::spawn(move || {
            out.flush_next();
            done.send(()).unwrap();
        });
        let immediate = finished.recv_timeout(Duration::from_millis(250));
        release.send(()).unwrap();
        writer.join().unwrap();
        control.join().unwrap();
        assert!(
            immediate.is_ok(),
            "a sound writer held the engine control thread"
        );
    }
}
