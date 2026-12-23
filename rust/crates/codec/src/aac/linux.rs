//! An AAC encoder of GStreamer, whichever is there.
//!
//! It gets its sound without the clock and the threads of a pipeline: a call pushes the sound
//! through, and what the encoder makes of it is there when the call returns.

use std::ops::Range;
use std::sync::{Arc, OnceLock};

use bytes::Bytes;
use gstreamer as gst;
use gstreamer::prelude::*;
use parking_lot::Mutex;

use super::{AAC_FRAME, WHAT, config};
use crate::error::{CodecError, Result};

const OPEN: &str = "open the AAC encoder";
const FRAME: usize = AAC_FRAME as usize;

struct Kind {
    element: &'static str,
    /// Sample pairs from the sound that goes in to where a decoder puts it, at every sample rate.
    /// Measured with a click by the test `every_encoder_keeps_its_time`.
    delay: usize,
}

/// Best first.
const KINDS: [Kind; 3] = [
    Kind {
        element: "fdkaacenc",
        delay: 2048,
    },
    Kind {
        element: "avenc_aac",
        delay: 1024,
    },
    Kind {
        element: "voaacenc",
        delay: 1600,
    },
];

impl Kind {
    /// Silence before the sound, so that the sound begins together with a frame.
    fn padding(&self) -> usize {
        self.delay.next_multiple_of(FRAME) - self.delay
    }

    /// Frames before the one with which the sound begins.
    fn early_frames(&self) -> usize {
        self.delay.div_ceil(FRAME)
    }
}

/// The best encoder that works.
fn best() -> Result<&'static Kind> {
    static BEST: OnceLock<&Kind> = OnceLock::new();
    if let Some(kind) = BEST.get() {
        return Ok(kind);
    }
    gst::init().map_err(|err| CodecError::system(OPEN, err))?;
    let mut problems = String::new();
    for kind in &KINDS {
        match check(kind) {
            Ok(()) => {
                tracing::debug!(element = kind.element, "found an AAC encoder");
                return Ok(BEST.get_or_init(|| kind));
            }
            Err(err) => problems += &format!("; {}: {err}", kind.element),
        }
    }
    let detail = format!("GStreamer has none that works{problems}");
    Err(CodecError::system(OPEN, detail))
}

/// Whether it can be used and makes the frames that [`config`] announces.
fn check(kind: &'static Kind) -> Result<()> {
    let rate = 48_000;
    let chain = Chain::new(kind, rate, 128)?;
    chain.push(&[0; FRAME * 2 * 8], 0..1_706_666)?;
    let made = std::mem::take(&mut *chain.made.lock());
    if made.frames.len() < 4 {
        return Err(CodecError::system(OPEN, "it makes no frames"));
    }
    if !made.config.starts_with(&config(rate)) {
        let detail = format!("it makes another kind of AAC: {:02x?}", made.config);
        return Err(CodecError::system(OPEN, detail));
    }
    Ok(())
}

#[derive(Default)]
struct Made {
    frames: Vec<Bytes>,
    /// The `AudioSpecificConfig` of the encoder.
    config: Vec<u8>,
}

/// `input ! audioconvert ! encoder ! output`, where both ends are pads of ours.
struct Chain {
    pipeline: gst::Pipeline,
    input: gst::Pad,
    output: gst::Pad,
    made: Arc<Mutex<Made>>,
}

impl Chain {
    fn new(kind: &Kind, sample_rate: u32, kbps: u32) -> Result<Self> {
        let failed = |err: gst::glib::BoolError| CodecError::system(OPEN, err);
        let make = |name: &str| gst::ElementFactory::make(name).build().map_err(failed);
        let convert = make("audioconvert")?;
        let encoder = make(kind.element)?;
        // An int in all of them. This also takes the text of other types.
        encoder.set_property_from_str("bitrate", &(kbps * 1000).to_string());

        let made = Arc::new(Mutex::new(Made::default()));
        let (for_frames, for_config) = (made.clone(), made.clone());
        let raw = gst::Caps::builder("audio/mpeg")
            .field("mpegversion", 4)
            .field("stream-format", "raw")
            .build();
        let template = gst::PadTemplate::new(
            "sink",
            gst::PadDirection::Sink,
            gst::PadPresence::Always,
            &raw,
        )
        .map_err(failed)?;
        let output = gst::Pad::builder_from_template(&template)
            .chain_function(move |_, _, buffer| {
                let data = buffer.map_readable().map_err(|_| gst::FlowError::Error)?;
                (for_frames.lock().frames).push(Bytes::copy_from_slice(&data));
                Ok(gst::FlowSuccess::Ok)
            })
            .event_function(move |_, _, event| {
                if let gst::EventView::Caps(caps) = event.view()
                    && let Some(caps) = caps.caps().structure(0)
                    && let Ok(data) = caps.get::<gst::Buffer>("codec_data")
                    && let Ok(data) = data.map_readable()
                {
                    for_config.lock().config = data.to_vec();
                }
                true
            })
            .build();
        let input = gst::Pad::builder(gst::PadDirection::Src).build();
        let pipeline = gst::Pipeline::new();
        let chain = Self {
            pipeline,
            input,
            output,
            made,
        };
        chain
            .pipeline
            .add_many([&convert, &encoder])
            .map_err(failed)?;
        convert.link(&encoder).map_err(failed)?;
        let pad = |element: &gst::Element, name| {
            (element.static_pad(name)).ok_or_else(|| CodecError::system(OPEN, "a pad is missing"))
        };
        let link = |from: &gst::Pad, to: &gst::Pad| {
            (from.link(to)).map_err(|err| CodecError::system(OPEN, format!("cannot link: {err}")))
        };
        link(&chain.input, &pad(&convert, "sink")?)?;
        link(&pad(&encoder, "src")?, &chain.output)?;

        chain.output.set_active(true).map_err(failed)?;
        if chain.pipeline.set_state(gst::State::Playing).is_err() {
            return Err(chain.error(OPEN));
        }
        chain.input.set_active(true).map_err(failed)?;
        let caps = gst::Caps::builder("audio/x-raw")
            .field(
                "format",
                if cfg!(target_endian = "big") {
                    "S16BE"
                } else {
                    "S16LE"
                },
            )
            .field("layout", "interleaved")
            .field("rate", sample_rate as i32)
            .field("channels", 2)
            .field("channel-mask", gst::Bitmask::new(3))
            .build();
        // What becomes of them shows with the first sound.
        chain
            .input
            .push_event(gst::event::StreamStart::new("sound"));
        chain.input.push_event(gst::event::Caps::new(&caps));
        let segment = gst::FormattedSegment::<gst::ClockTime>::new();
        chain.input.push_event(gst::event::Segment::new(&segment));
        Ok(chain)
    }

    /// `time` is in steps of 100 ns.
    fn push(&self, sound: &[i16], time: Range<u64>) -> Result<()> {
        let bytes: Vec<u8> = sound.iter().flat_map(|s| s.to_ne_bytes()).collect();
        let mut buffer = gst::Buffer::from_mut_slice(bytes);
        if let Some(buffer) = buffer.get_mut() {
            buffer.set_pts(gst::ClockTime::from_nseconds(time.start * 100));
            let length = (time.end - time.start) * 100;
            buffer.set_duration(gst::ClockTime::from_nseconds(length));
        }
        match self.input.push(buffer) {
            Ok(_) => Ok(()),
            Err(_) => Err(self.error(WHAT)),
        }
    }

    /// What the elements say about it.
    fn error(&self, what: &'static str) -> CodecError {
        let message =
            (self.pipeline.bus()).and_then(|bus| bus.pop_filtered(&[gst::MessageType::Error]));
        let detail = message.and_then(|message| match message.view() {
            gst::MessageView::Error(err) => Some(match err.debug() {
                Some(debug) => format!("{} ({debug})", err.error()),
                None => err.error().to_string(),
            }),
            _ => None,
        });
        CodecError::system(what, detail.unwrap_or_else(|| "it refused".to_owned()))
    }
}

impl Drop for Chain {
    fn drop(&mut self) {
        let _ = self.input.set_active(false);
        let _ = self.pipeline.set_state(gst::State::Null);
        let _ = self.output.set_active(false);
    }
}

pub(super) struct Transform {
    kind: &'static Kind,
    sample_rate: u32,
    kbps: u32,
    chain: Chain,
    /// Sample pairs given to the chain, with the silence before the sound.
    pushed: usize,
    /// Frames that still come before the sound.
    early: usize,
    /// Frames returned since the last reset.
    returned: usize,
}

impl Transform {
    pub fn new(sample_rate: u32, kbps: u32) -> Result<Self> {
        Self::with(best()?, sample_rate, kbps)
    }

    fn with(kind: &'static Kind, sample_rate: u32, kbps: u32) -> Result<Self> {
        Ok(Self {
            kind,
            sample_rate,
            kbps,
            chain: Chain::new(kind, sample_rate, kbps)?,
            pushed: 0,
            early: kind.early_frames(),
            returned: 0,
        })
    }

    /// A new chain: flushing some of the encoders leaves them unusable.
    pub fn reset(&mut self) -> Result<()> {
        if self.pushed > 0 {
            *self = Self::with(self.kind, self.sample_rate, self.kbps)?;
        }
        Ok(())
    }

    /// Whole pairs. The encoder counts the time itself.
    pub fn feed(&mut self, sound: &[i16], _time: Range<i64>) -> Result<Vec<Bytes>> {
        if self.pushed == 0 {
            self.push(&vec![0; self.kind.padding() * 2])?;
        }
        self.push(sound)?;
        Ok(self.collect())
    }

    /// Returns what is still inside. A [`reset`](Self::reset) has to follow.
    ///
    /// Silence moves it out: at the end of a stream, some of the encoders keep the last frame.
    pub fn drain(&mut self) -> Result<Vec<Bytes>> {
        let mut frames = Vec::new();
        let fed = self.pushed.saturating_sub(self.kind.padding());
        let before = self.returned;
        let missing = fed.div_ceil(FRAME) - before.min(fed.div_ceil(FRAME));
        // Every encoder needs less than this to look ahead.
        let most = missing + 8;
        for _ in 0..most {
            if frames.len() >= missing {
                break;
            }
            self.push(&[0; FRAME * 2])?;
            frames.extend(self.collect());
        }
        frames.truncate(missing);
        Ok(frames)
    }

    fn push(&mut self, sound: &[i16]) -> Result<()> {
        if sound.is_empty() {
            return Ok(());
        }
        let time = |pairs: usize| pairs as u64 * 10_000_000 / u64::from(self.sample_rate);
        let begin = self.pushed;
        let end = begin + sound.len() / 2;
        self.chain.push(sound, time(begin)..time(end))?;
        self.pushed = end;
        Ok(())
    }

    fn collect(&mut self) -> Vec<Bytes> {
        let mut frames = std::mem::take(&mut self.chain.made.lock().frames);
        let early = self.early.min(frames.len());
        self.early -= early;
        frames.drain(..early);
        self.returned += frames.len();
        frames
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::time::Instant;

    use super::super::AacEncoder;
    use super::super::tests::{blocks, click, encode, onset_error};
    use super::*;

    fn with(kind: &'static Kind, rate: u32) -> Option<AacEncoder> {
        gst::init().unwrap();
        gst::ElementFactory::find(kind.element)?;
        Some(AacEncoder {
            transform: Transform::with(kind, rate, 128).unwrap(),
            sample_rate: rate,
            expected: None,
            fed: 0,
            made: 0,
            times: VecDeque::new(),
        })
    }

    #[test]
    fn says_the_configuration_of_the_encoder() {
        for (rate, wanted) in [(44_100, [0x12, 0x10]), (48_000, [0x11, 0x90])] {
            let mut encoder = AacEncoder::new(rate, 128).unwrap();
            assert_eq!(encoder.config(), wanted);
            encoder
                .encode(&blocks(&click(0, 9600), 9600, rate)[0])
                .unwrap();
            let config = encoder.transform.chain.made.lock().config.clone();
            assert!(config.starts_with(&wanted), "{config:02x?}");
        }
    }

    #[test]
    fn every_encoder_that_is_there_works_alike() {
        let mut found = 0;
        for kind in &KINDS {
            let Some(mut encoder) = with(kind, 48_000) else {
                println!("{} is not here", kind.element);
                continue;
            };
            found += 1;
            check(kind).unwrap();
            for pairs in [1, 1023, 1024, 1025, 30_000] {
                let frames = encode(&mut encoder, &blocks(&click(0, pairs), 480, 48_000));
                assert_eq!(frames.len(), pairs.div_ceil(FRAME), "{}", kind.element);
            }
            assert!(encoder.finish().unwrap().is_empty());
        }
        assert!(found > 0, "no AAC encoder");
    }

    /// To the sample, for every encoder that is there.
    #[test]
    #[ignore = "needs ffmpeg"]
    fn every_encoder_keeps_its_time() {
        for kind in &KINDS {
            for rate in [44_100, 48_000] {
                let Some(mut encoder) = with(kind, rate) else {
                    println!("{} is not here", kind.element);
                    continue;
                };
                let error = onset_error(&mut encoder, rate);
                println!("{} at {rate} Hz: off by {error} samples", kind.element);
                assert!(error.abs() <= 1);
            }
        }
    }

    #[test]
    #[ignore = "prints how long encoding takes"]
    fn speed() {
        for kind in &KINDS {
            let Some(mut encoder) = with(kind, 48_000) else {
                continue;
            };
            let sound: Vec<i16> = click(0, 400).repeat(1200);
            let began = Instant::now();
            let mut longest = std::time::Duration::ZERO;
            for block in blocks(&sound, 480, 48_000) {
                let began = Instant::now();
                encoder.encode(&block).unwrap();
                longest = longest.max(began.elapsed());
            }
            println!(
                "{}: 10 s of sound in {:?}, longest call {longest:?}",
                kind.element,
                began.elapsed()
            );
            let began = Instant::now();
            encoder.reset().unwrap();
            println!("reset in {:?}", began.elapsed());
        }
    }
}
