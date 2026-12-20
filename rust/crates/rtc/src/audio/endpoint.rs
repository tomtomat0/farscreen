//! The two ways to capture what is being played with WASAPI.

use std::mem::ManuallyDrop;
use std::ptr::null_mut;
use std::time::Duration;

use crossbeam_channel::{Sender, bounded};
use windows::Win32::Foundation::E_UNEXPECTED;
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK,
    AUDIOCLIENT_ACTIVATION_PARAMS, AUDIOCLIENT_ACTIVATION_PARAMS_0,
    AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK, AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS,
    ActivateAudioInterfaceAsync, IActivateAudioInterfaceAsyncOperation,
    IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Impl,
    IAudioCaptureClient, IAudioClient, IMMDevice, IMMDeviceEnumerator,
    PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE, VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
    WAVE_FORMAT_PCM, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, eConsole, eRender,
};
use windows::Win32::Media::KernelStreaming::{KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE};
use windows::Win32::Media::Multimedia::{KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT};
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
};
use windows::Win32::System::Com::{BLOB, CLSCTX_ALL, CoTaskMemFree};
use windows::Win32::System::Variant::VT_BLOB;
use windows::core::{IUnknown, Interface, Ref, Result as WinResult, implement};

use crate::AudioError;

/// The device keeps this much if the thread is late, in units of 100 ns.
const BUFFER: i64 = 2_000_000;

/// The sample rate asked for with [`SoundSource::Programs`].
pub(super) const PROGRAMS_RATE: u32 = 48_000;

/// Where the sound is taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SoundSource {
    /// What the programs play, before the volume and the effects of the sound device. Sound of
    /// this process is left out. Needs Windows 10 2004, otherwise `Device` is used.
    #[default]
    Programs,
    /// The signal on its way to the default device. Depending on the driver, the volume, the mute
    /// switch and effects for small loudspeakers are part of it.
    Device,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sample {
    F32,
    I16,
    I24,
    I32,
}

impl Sample {
    fn bytes(self) -> usize {
        match self {
            Self::I16 => 2,
            Self::I24 => 3,
            Self::F32 | Self::I32 => 4,
        }
    }

    fn read(self, b: &[u8]) -> f32 {
        match (self, b) {
            (Self::F32, &[a, b, c, d]) => f32::from_le_bytes([a, b, c, d]),
            (Self::I16, &[a, b]) => f32::from(i16::from_le_bytes([a, b])) / 32_768.0,
            (Self::I24, &[a, b, c]) => i32::from_le_bytes([0, a, b, c]) as f32 / 2_147_483_648.0,
            (Self::I32, &[a, b, c, d]) => i32::from_le_bytes([a, b, c, d]) as f32 / 2_147_483_648.0,
            _ => 0.0,
        }
    }
}

/// The format Windows mixes all sound in before it goes to the device.
#[derive(Debug, Clone, PartialEq)]
pub struct MixFormat {
    pub sample_rate: u32,
    pub channels: u16,
    sample: Sample,
    /// Share of each channel in the left and right output.
    gains: Vec<[f32; 2]>,
}

impl MixFormat {
    fn new(sample_rate: u32, channels: u16, sample: Sample, mask: u32) -> Self {
        Self {
            sample_rate,
            channels,
            sample,
            gains: downmix(channels, mask),
        }
    }

    /// # Safety
    /// `format` must point to a valid format including its extension.
    unsafe fn parse(format: *const WAVEFORMATEX) -> Result<Self, AudioError> {
        let f = unsafe { format.read_unaligned() };
        let (tag, bits, channels, rate) = (
            u32::from(f.wFormatTag),
            f.wBitsPerSample,
            f.nChannels,
            f.nSamplesPerSec,
        );
        let (float, pcm, mask) = if tag == WAVE_FORMAT_EXTENSIBLE && f.cbSize >= 22 {
            let e = unsafe { format.cast::<WAVEFORMATEXTENSIBLE>().read_unaligned() };
            let kind = e.SubFormat;
            (
                kind == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
                kind == KSDATAFORMAT_SUBTYPE_PCM,
                e.dwChannelMask,
            )
        } else {
            (tag == WAVE_FORMAT_IEEE_FLOAT, tag == WAVE_FORMAT_PCM, 0)
        };
        let sample = match bits {
            32 if float => Sample::F32,
            16 if pcm => Sample::I16,
            24 if pcm => Sample::I24,
            32 if pcm => Sample::I32,
            _ => return Err(AudioError::Format(format!("type {tag:#x}, {bits} bit"))),
        };
        let block = f.nBlockAlign;
        if channels == 0
            || !(8_000..=768_000).contains(&rate)
            || usize::from(block) != usize::from(channels) * sample.bytes()
        {
            return Err(AudioError::Format(format!(
                "{channels} channels at {rate} Hz, {block} bytes per frame"
            )));
        }
        Ok(Self::new(rate, channels, sample, mask))
    }

    fn frame_bytes(&self) -> usize {
        usize::from(self.channels) * self.sample.bytes()
    }

    fn to_stereo(&self, data: &[u8], out: &mut Vec<f32>) {
        for frame in data.chunks_exact(self.frame_bytes()) {
            let mut sum = [0.0; 2];
            for (sample, gain) in frame.chunks_exact(self.sample.bytes()).zip(&self.gains) {
                let value = self.sample.read(sample);
                // A single NaN from a driver would stay in every filter after this.
                let value = if value.is_finite() { value } else { 0.0 };
                sum[0] += value * gain[0];
                sum[1] += value * gain[1];
            }
            out.extend(sum.map(|s| s.clamp(-1.0, 1.0)));
        }
    }
}

/// Channels come in the order of the bits in `mask`. Without one, the usual order is assumed.
fn downmix(channels: u16, mask: u32) -> Vec<[f32; 2]> {
    const HALF: f32 = std::f32::consts::FRAC_1_SQRT_2;
    const LEFT: u32 = 0x1 | 0x10 | 0x40 | 0x200 | 0x1000 | 0x8000;
    const RIGHT: u32 = 0x2 | 0x20 | 0x80 | 0x400 | 0x4000 | 0x2_0000;
    const FRONT: u32 = 0x1 | 0x2;
    const LOW_FREQUENCY: u32 = 0x8;
    if channels == 1 {
        return vec![[1.0, 1.0]];
    }
    let usual = match channels {
        4 => 0x33,
        6 => 0x3f,
        8 => 0x63f,
        _ => FRONT,
    };
    let mask = if mask.count_ones() == u32::from(channels) {
        mask
    } else {
        usual
    };
    let mut positions = (0..32).map(|i| 1u32 << i).filter(|bit| mask & bit != 0);
    let gain = |bit: u32| {
        let level = if bit & FRONT != 0 { 1.0 } else { HALF };
        match bit {
            LOW_FREQUENCY => [0.0, 0.0],
            b if b & LEFT != 0 => [level, 0.0],
            b if b & RIGHT != 0 => [0.0, level],
            _ => [HALF, HALF], // centre
        }
    };
    (0..channels)
        .map(|_| positions.next().map_or([0.0, 0.0], gain))
        .collect()
}

pub(super) struct Endpoint {
    /// Identifies the device Windows played on when this was opened.
    pub id: String,
    /// The sound is taken before the mute switch of the device.
    pub before_mute: bool,
    pub format: MixFormat,
    client: IAudioClient,
    capture: IAudioCaptureClient,
}

// SAFETY: the audio interfaces are free-threaded, and every thread here that touches them is in
// the multithreaded apartment, so a pointer made on one is valid on the other.
unsafe impl Send for Endpoint {}

/// The device Windows plays on now.
pub(super) fn default_device(devices: &IMMDeviceEnumerator) -> WinResult<(IMMDevice, String)> {
    // SAFETY: plain COM calls. The id is a string that the caller has to free.
    unsafe {
        let device = devices.GetDefaultAudioEndpoint(eRender, eConsole)?;
        let raw = device.GetId()?;
        let id = raw.to_string().unwrap_or_default();
        CoTaskMemFree(Some(raw.0.cast()));
        Ok((device, id))
    }
}

#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Activated(Sender<()>);

impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl {
    fn ActivateCompleted(&self, _: Ref<IActivateAudioInterfaceAsyncOperation>) -> WinResult<()> {
        let _ = self.0.try_send(());
        Ok(())
    }
}

/// A client for the sound of all processes except this one and its children.
fn activate_without(process: u32) -> Result<IAudioClient, AudioError> {
    let mut parameters = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: process,
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
            },
        },
    };
    let blob = BLOB {
        cbSize: size_of_val(&parameters) as u32,
        pBlobData: (&raw mut parameters).cast(),
    };
    // Dropping it would free `parameters`, which is on the stack.
    let variant = ManuallyDrop::new(PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_BLOB,
                Anonymous: PROPVARIANT_0_0_0 { blob },
                ..Default::default()
            }),
        },
    });
    let (done, activated) = bounded(1);
    let handler: IActivateAudioInterfaceCompletionHandler = Activated(done).into();
    // SAFETY: the parameters are copied by the call. The results are valid once the handler ran.
    unsafe {
        let path = VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK;
        let operation =
            ActivateAudioInterfaceAsync(path, &IAudioClient::IID, Some(&*variant), &handler)?;
        activated
            .recv_timeout(Duration::from_secs(3))
            .map_err(|_| AudioError::Timeout)?;
        let (mut result, mut client) = (E_UNEXPECTED, None::<IUnknown>);
        operation.GetActivateResult(&mut result, &mut client)?;
        result.ok()?;
        Ok(client
            .ok_or(windows::core::Error::from(E_UNEXPECTED))?
            .cast()?)
    }
}

impl Endpoint {
    pub fn open(devices: &IMMDeviceEnumerator, source: SoundSource) -> Result<Self, AudioError> {
        let (device, id) = default_device(devices)?;
        if source == SoundSource::Programs {
            match Self::programs() {
                Ok((client, format)) => return Self::start(id, true, client, format),
                Err(err) => tracing::info!(%err, "using the loopback of the sound device"),
            }
        }
        // SAFETY: plain COM calls. The format is freed on all paths, after its last use.
        unsafe {
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            let raw = client.GetMixFormat()?;
            let format = MixFormat::parse(raw).and_then(|format| {
                // Events are of no use here: a loopback gets none while nothing is playing.
                client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_LOOPBACK,
                    BUFFER,
                    0,
                    raw,
                    None,
                )?;
                Ok(format)
            });
            CoTaskMemFree(Some(raw.cast()));
            Self::start(id, false, client, format?)
        }
    }

    /// The mix of all programs but this one. Windows converts it to the requested format.
    fn programs() -> Result<(IAudioClient, MixFormat), AudioError> {
        let (sample_rate, channels, bytes) = (PROGRAMS_RATE, 2, 8);
        let wave = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_IEEE_FLOAT as u16,
            nChannels: channels,
            nSamplesPerSec: sample_rate,
            nAvgBytesPerSec: sample_rate * u32::from(bytes),
            nBlockAlign: bytes,
            wBitsPerSample: 32,
            cbSize: 0,
        };
        let client = activate_without(std::process::id())?;
        // SAFETY: plain COM call with a format that lives longer than it.
        unsafe {
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK,
                BUFFER,
                0,
                &wave,
                None,
            )?
        };
        Ok((
            client,
            MixFormat::new(sample_rate, channels, Sample::F32, 0),
        ))
    }

    fn start(
        id: String,
        before_mute: bool,
        client: IAudioClient,
        format: MixFormat,
    ) -> Result<Self, AudioError> {
        // SAFETY: plain COM calls.
        unsafe {
            let capture: IAudioCaptureClient = client.GetService()?;
            client.Start()?;
            Ok(Self {
                id,
                before_mute,
                format,
                client,
                capture,
            })
        }
    }

    /// Appends everything captured since the last call as interleaved stereo.
    pub fn read(&self, out: &mut Vec<f32>) -> WinResult<()> {
        // SAFETY: the buffer is valid between GetBuffer and ReleaseBuffer and has `frames` frames.
        unsafe {
            while self.capture.GetNextPacketSize()? > 0 {
                let (mut data, mut frames, mut flags) = (null_mut(), 0, 0);
                self.capture
                    .GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                let length = frames as usize;
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                    out.resize(out.len() + length * 2, 0.0);
                } else {
                    let bytes =
                        std::slice::from_raw_parts(data, length * self.format.frame_bytes());
                    self.format.to_stereo(bytes, out);
                }
                self.capture.ReleaseBuffer(frames)?;
            }
        }
        Ok(())
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        // SAFETY: plain COM call. It fails when the device is gone, which is fine here.
        let _ = unsafe { self.client.Stop() };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_every_sample_type() {
        assert_eq!(Sample::I16.read(&(-16384i16).to_le_bytes()), -0.5);
        assert_eq!(Sample::I24.read(&[0, 0, 0x40]), 0.5);
        assert_eq!(Sample::I32.read(&(1i32 << 30).to_le_bytes()), 0.5);
        assert_eq!(Sample::F32.read(&0.25f32.to_le_bytes()), 0.25);
    }

    fn stereo(channels: u16, mask: u32, frame: &[f32]) -> [f32; 2] {
        let data: Vec<u8> = frame.iter().flat_map(|s| s.to_le_bytes()).collect();
        let mut out = Vec::new();
        MixFormat::new(48000, channels, Sample::F32, mask).to_stereo(&data, &mut out);
        [out[0], out[1]]
    }

    #[test]
    fn mixes_down_by_position() {
        assert_eq!(stereo(1, 0, &[0.5]), [0.5, 0.5]);
        assert_eq!(stereo(2, 3, &[0.1, 0.2]), [0.1, 0.2]);
        // 5.1: left, right, centre, low frequency, side left, side right.
        let [l, r] = stereo(6, 0x60f, &[0.1, 0.2, 0.1, 0.9, 0.1, 0.0]);
        assert!(
            (l - 0.2414).abs() < 1e-3 && (r - 0.2707).abs() < 1e-3,
            "{l} {r}"
        );
        assert_eq!(stereo(2, 3, &[f32::NAN, 7.0]), [0.0, 1.0]);
    }
}
