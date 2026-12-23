//! The AAC encoder that is part of Windows. It takes its delay off by itself: decoded by ffmpeg
//! and by Windows, frame `k` begins with input sample `1024 k`. Measured by the test
//! `sound_keeps_its_time`.

use std::mem::ManuallyDrop;
use std::ops::Range;

use bytes::Bytes;
use windows::Win32::Media::MediaFoundation::{
    IMFTransform, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_MT_AAC_PAYLOAD_TYPE,
    MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT,
    MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MFAudioFormat_AAC, MFAudioFormat_PCM,
    MFMediaType_Audio, MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_COMMAND_FLUSH,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::core::GUID;

use super::WHAT;
use crate::error::{Context, Result};
use crate::mf::{Runtime, media_type, with_bytes};
use crate::mfapi::{MFCreateMemoryBuffer, MFCreateSample};

/// `CLSID_AACMFTEncoder`. Asked for by name, so that no codec pack takes its place.
const MICROSOFT_AAC: GUID = GUID::from_u128(0x93af0c51_2275_45d2_a35b_f2ba21caed00);

pub(super) struct Transform {
    transform: IMFTransform,
    output_size: u32,
    /// Last, so that Media Foundation outlives the encoder.
    _runtime: Runtime,
}

// The encoder is a free-threaded object without ties to the thread that made it. COM stays up.
unsafe impl Send for Transform {}

impl Transform {
    pub fn new(sample_rate: u32, kbps: u32) -> Result<Self> {
        let runtime = Runtime::enter()?;
        let transform: IMFTransform =
            unsafe { CoCreateInstance(&MICROSOFT_AAC, None, CLSCTX_INPROC_SERVER) }
                .context("open the AAC encoder")?;
        let bytes_per_second = kbps * 1000 / 8;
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
            output_size: info.cbSize.max(8192),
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

    /// Returns what is still inside. A [`reset`](Self::reset) has to follow.
    pub fn drain(&mut self) -> Result<Vec<Bytes>> {
        unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0) }.context(WHAT)?;
        self.collect()
    }

    pub fn reset(&mut self) -> Result<()> {
        unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0) }
            .and_then(|()| self.begin())
            .context(WHAT)
    }

    /// Whole pairs, and their time since the last reset in steps of 100 ns.
    pub fn feed(&mut self, sound: &[i16], time: Range<i64>) -> Result<Vec<Bytes>> {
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
            sample.SetSampleTime(time.start)?;
            sample.SetSampleDuration(time.end - time.start)?;
            self.transform.ProcessInput(0, &sample, 0)
        })();
        input.context(WHAT)?;
        self.collect()
    }

    /// Everything that is ready. Taking it all means that the encoder accepts input again.
    fn collect(&mut self) -> Result<Vec<Bytes>> {
        let mut out = Vec::new();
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
                Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(out),
                Err(err) => return Err(err).context(WHAT),
            }
            let sample = sample.context(WHAT)?;
            out.push(with_bytes(&sample, Bytes::copy_from_slice).context(WHAT)?);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::AacEncoder;

    #[test]
    fn says_its_configuration_like_windows() {
        use windows::Win32::Media::MediaFoundation::MF_MT_USER_DATA;
        for (rate, wanted) in [(44_100, [0x12, 0x10]), (48_000, [0x11, 0x90])] {
            let encoder = AacEncoder::new(rate, 128).unwrap();
            assert_eq!(encoder.config(), wanted);
            // After the 12 bytes of HEAACWAVEINFO.
            let output = unsafe { encoder.transform.transform.GetOutputCurrentType(0) }.unwrap();
            let mut data = [0; 64];
            let mut length = 0;
            unsafe { output.GetBlob(&MF_MT_USER_DATA, &mut data, Some(&mut length)) }.unwrap();
            assert_eq!(data[12..length as usize], wanted);
        }
    }
}
