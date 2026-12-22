//! AAC-LC from the encoder that is part of Windows.

use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::time::Duration;

use bytes::Bytes;
use farscreen_core::{AacFrame, MediaTime, PcmBlock};
use windows::Win32::Media::MediaFoundation::{
    IMFTransform, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_MT_AAC_PAYLOAD_TYPE,
    MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT,
    MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MFAudioFormat_AAC, MFAudioFormat_PCM,
    MFMediaType_Audio, MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_COMMAND_FLUSH,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::core::GUID;

use crate::error::{CodecError, Context, Result};
use crate::mf::{Runtime, media_type, with_bytes};
use crate::mfapi::{MFCreateMemoryBuffer, MFCreateSample};

/// Sample pairs in one AAC frame.
pub const AAC_FRAME: u32 = 1024;

/// Where the sound of the first frame begins, in sample pairs. Windows' encoder takes its delay
/// off by itself: decoded by ffmpeg and by Windows, frame `k` begins with input sample `1024 k`.
/// Measured by the test `sound_keeps_its_time`.
const DELAY: i64 = 0;

/// Everything the encoder can do for stereo.
const BITRATES: [u32; 4] = [96, 128, 160, 192];

/// `CLSID_AACMFTEncoder`. Asked for by name, so that no codec pack takes its place.
const MICROSOFT_AAC: GUID = GUID::from_u128(0x93af0c51_2275_45d2_a35b_f2ba21caed00);

const WHAT: &str = "encode AAC";

/// Turns stereo sound into raw AAC-LC frames without ADTS headers. Each frame is stamped with the
/// time when its first sample was captured, so the delay of the encoder does not show.
pub struct AacEncoder {
    transform: IMFTransform,
    sample_rate: u32,
    output_size: u32,
    /// The next sample pair that the source should deliver.
    expected: Option<u64>,
    /// Sample pairs given to the encoder since it was last reset.
    fed: i64,
    /// Frames that came out since then.
    made: i64,
    /// When the sound at a position of `fed` was captured, oldest first.
    times: VecDeque<(i64, MediaTime)>,
    /// Last, so that Media Foundation outlives the encoder.
    _runtime: Runtime,
}

// The encoder is a free-threaded object without ties to the thread that made it. COM stays up.
unsafe impl Send for AacEncoder {}

impl AacEncoder {
    /// `sample_rate` is 44100 or 48000. The nearest possible bitrate is used: 96, 128, 160 or 192
    /// kbit/s.
    pub fn new(sample_rate: u32, kbps: u32) -> Result<Self> {
        if !matches!(sample_rate, 44_100 | 48_000) {
            return Err(CodecError::Parameters("AAC needs 44.1 or 48 kHz"));
        }
        let runtime = Runtime::enter()?;
        let transform: IMFTransform =
            unsafe { CoCreateInstance(&MICROSOFT_AAC, None, CLSCTX_INPROC_SERVER) }
                .context("open the AAC encoder")?;
        let bytes_per_second = nearest_bitrate(kbps) * 1000 / 8;
        let common = [
            (MF_MT_AUDIO_BITS_PER_SAMPLE, 16),
            (MF_MT_AUDIO_SAMPLES_PER_SECOND, sample_rate),
            (MF_MT_AUDIO_NUM_CHANNELS, 2),
        ];
        let with = |more: &[(GUID, u32)]| [&common[..], more].concat();
        let output = with(&[
            (MF_MT_AUDIO_AVG_BYTES_PER_SECOND, bytes_per_second),
            (MF_MT_AAC_PAYLOAD_TYPE, 0),
        ]);
        let input = with(&[
            (MF_MT_AUDIO_BLOCK_ALIGNMENT, 4),
            (MF_MT_AUDIO_AVG_BYTES_PER_SECOND, sample_rate * 4),
        ]);
        let info = unsafe {
            media_type(&MFMediaType_Audio, &MFAudioFormat_AAC, &output)
                .and_then(|output| transform.SetOutputType(0, &output, 0))
                .and_then(|()| media_type(&MFMediaType_Audio, &MFAudioFormat_PCM, &input))
                .and_then(|input| transform.SetInputType(0, &input, 0))
                .and_then(|()| transform.GetOutputStreamInfo(0))
        }
        .context("set up the AAC encoder")?;
        let encoder = Self {
            transform,
            sample_rate,
            output_size: info.cbSize.max(8192),
            expected: None,
            fed: 0,
            made: 0,
            times: VecDeque::new(),
            _runtime: runtime,
        };
        encoder.begin().context("start the AAC encoder")?;
        Ok(encoder)
    }

    fn begin(&self) -> windows::core::Result<()> {
        unsafe {
            self.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            self.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
        }
    }

    /// The `AudioSpecificConfig` that MP4 needs.
    pub fn config(&self) -> [u8; 2] {
        let rate = if self.sample_rate == 48_000 { 3 } else { 4 };
        // Object type 2 (low complexity), the rate's index, two channels.
        (2u16 << 11 | rate << 7 | 2 << 3).to_be_bytes()
    }

    /// Lost sound of up to a second becomes silence, so that frames follow each other without a
    /// hole. After a longer gap the times jump.
    pub fn encode(&mut self, block: &PcmBlock) -> Result<Vec<AacFrame>> {
        let mut frames = Vec::new();
        let pairs = (block.samples.len() / 2) as u64;
        let lost = self
            .expected
            .map_or(0, |expected| block.first_frame.saturating_sub(expected));
        if lost > u64::from(self.sample_rate) {
            frames = self.finish()?;
        } else if lost > 0 {
            let silence = vec![0; lost as usize * 2];
            let began = block.captured - self.duration(lost as i64);
            self.feed(&silence, began, &mut frames)?;
        }
        self.expected = Some(block.first_frame + pairs);
        self.feed(&block.samples, block.captured, &mut frames)?;
        Ok(frames)
    }

    /// Returns what is still inside. After that, a new stream can begin.
    pub fn finish(&mut self) -> Result<Vec<AacFrame>> {
        let mut frames = Vec::new();
        unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0) }.context(WHAT)?;
        self.collect(&mut frames)?;
        self.reset()?;
        Ok(frames)
    }

    /// Forgets what is still inside, for a pause or a seek.
    pub fn reset(&mut self) -> Result<()> {
        unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0) }
            .and_then(|()| self.begin())
            .context(WHAT)?;
        (self.expected, self.fed, self.made) = (None, 0, 0);
        self.times.clear();
        Ok(())
    }

    fn feed(&mut self, sound: &[i16], at: MediaTime, out: &mut Vec<AacFrame>) -> Result<()> {
        let sound = &sound[..sound.len() / 2 * 2];
        if sound.is_empty() {
            return Ok(());
        }
        self.times.push_back((self.fed, at));
        let pairs = (sound.len() / 2) as i64;
        let begins = self.ticks(self.fed);
        self.fed += pairs;
        let input = (|| unsafe {
            let length = (sound.len() * 2) as u32;
            let buffer = MFCreateMemoryBuffer(length)?;
            let mut to = std::ptr::null_mut();
            buffer.Lock(&mut to, None, None)?;
            // The buffer has room for `length` bytes, and i16 has no invalid bytes.
            std::ptr::copy_nonoverlapping(sound.as_ptr().cast::<u8>(), to, length as usize);
            buffer.Unlock()?;
            buffer.SetCurrentLength(length)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(begins)?;
            sample.SetSampleDuration(self.ticks(self.fed) - begins)?;
            self.transform.ProcessInput(0, &sample, 0)
        })();
        input.context(WHAT)?;
        self.collect(out)
    }

    /// Everything that is ready. Taking it all means that the encoder accepts input again.
    fn collect(&mut self, out: &mut Vec<AacFrame>) -> Result<()> {
        loop {
            let sample = unsafe {
                let sample = MFCreateSample().context(WHAT)?;
                let buffer = MFCreateMemoryBuffer(self.output_size).context(WHAT)?;
                sample.AddBuffer(&buffer).context(WHAT)?;
                sample
            };
            let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                pSample: ManuallyDrop::new(Some(sample)),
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
                Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                Err(err) => return Err(err).context(WHAT),
            }
            let sample = sample.context(WHAT)?;
            let data = with_bytes(&sample, Bytes::copy_from_slice).context(WHAT)?;
            let position = self.made * i64::from(AAC_FRAME) - DELAY;
            self.made += 1;
            if let Some(captured) = self.captured(position) {
                out.push(AacFrame { data, captured });
            }
        }
    }

    /// When the sound at this position was captured.
    fn captured(&mut self, position: i64) -> Option<MediaTime> {
        while self.times.get(1).is_some_and(|next| next.0 <= position) {
            self.times.pop_front();
        }
        let (from, at) = *self.times.front()?;
        Some(match position - from {
            after @ 0.. => at + self.duration(after),
            before => at - self.duration(-before),
        })
    }

    fn ticks(&self, pairs: i64) -> i64 {
        pairs * 10_000_000 / i64::from(self.sample_rate)
    }

    fn duration(&self, pairs: i64) -> Duration {
        Duration::from_nanos(self.ticks(pairs).unsigned_abs() * 100)
    }
}

fn nearest_bitrate(kbps: u32) -> u32 {
    let nearest = BITRATES.into_iter().min_by_key(|rate| rate.abs_diff(kbps));
    nearest.unwrap_or(128)
}

#[cfg(test)]
mod tests;
