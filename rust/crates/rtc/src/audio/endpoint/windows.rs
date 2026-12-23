//! The two ways to capture what is being played with WASAPI.

use std::mem::ManuallyDrop;
use std::ptr::null_mut;
use std::time::Duration;

use crossbeam_channel::{Sender, bounded};
use windows::Win32::Foundation::{E_UNEXPECTED, PROPERTYKEY};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK,
    AUDIOCLIENT_ACTIVATION_PARAMS, AUDIOCLIENT_ACTIVATION_PARAMS_0,
    AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK, AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS,
    ActivateAudioInterfaceAsync, DEVICE_STATE, EDataFlow, ERole,
    IActivateAudioInterfaceAsyncOperation, IActivateAudioInterfaceCompletionHandler,
    IActivateAudioInterfaceCompletionHandler_Impl, IAudioCaptureClient, IAudioClient, IMMDevice,
    IMMDeviceEnumerator, IMMNotificationClient, IMMNotificationClient_Impl, MMDeviceEnumerator,
    PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE, VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
    WAVE_FORMAT_PCM, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, eConsole, eRender,
};
use windows::Win32::Media::KernelStreaming::{KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE};
use windows::Win32::Media::Multimedia::{KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT};
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
};
use windows::Win32::System::Com::{BLOB, CLSCTX_ALL, CoCreateInstance, CoTaskMemFree};
use windows::Win32::System::Variant::VT_BLOB;
use windows::core::{IUnknown, Interface, PCWSTR, Ref, Result as WinResult, implement};

use super::super::format::{MixFormat, Sample};
use super::{PROGRAMS_RATE, SoundSource};
use crate::AudioError;

/// The device keeps this much if the thread is late, in units of 100 ns.
const BUFFER: i64 = 2_000_000;

/// The sound devices of the computer, and news of them until this is dropped. The thread must be in
/// an apartment.
pub(crate) struct Devices {
    list: IMMDeviceEnumerator,
    watcher: IMMNotificationClient,
}

impl Devices {
    /// `changed` is called when a device came or went, or another one is the default now.
    pub fn watch(changed: impl Fn() + Send + Sync + 'static) -> WinResult<Self> {
        // SAFETY: plain COM calls. The watcher is unregistered before the enumerator is released.
        let list: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };
        let watcher: IMMNotificationClient = DeviceWatcher(Box::new(changed)).into();
        unsafe { list.RegisterEndpointNotificationCallback(&watcher)? };
        Ok(Self { list, watcher })
    }

    /// The device that is played on now.
    pub fn default_id(&self) -> Option<String> {
        default_device(&self.list).map(|(_, id)| id).ok()
    }

    /// What silences `endpoint` for [`LocalMute`](super::super::LocalMute), and whether its sound
    /// is still captured then. The outer None: not known yet.
    pub fn mute_switch(&self, endpoint: &Endpoint) -> Option<(String, bool)> {
        Some((endpoint.id.clone(), endpoint.before_mute))
    }
}

impl Drop for Devices {
    fn drop(&mut self) {
        // SAFETY: see `watch`.
        let _ = unsafe {
            self.list
                .UnregisterEndpointNotificationCallback(&self.watcher)
        };
    }
}

/// Windows calls this from its own threads when a device comes, goes or becomes the default.
#[implement(IMMNotificationClient)]
struct DeviceWatcher(Box<dyn Fn() + Send + Sync>);

impl IMMNotificationClient_Impl for DeviceWatcher_Impl {
    fn OnDefaultDeviceChanged(&self, flow: EDataFlow, role: ERole, _: &PCWSTR) -> WinResult<()> {
        if flow == eRender && role == eConsole {
            (self.0)();
        }
        Ok(())
    }

    // A device that disappears also fails the next read. One that returns may still be muted.
    fn OnDeviceStateChanged(&self, _: &PCWSTR, _: DEVICE_STATE) -> WinResult<()> {
        (self.0)();
        Ok(())
    }

    fn OnDeviceAdded(&self, _: &PCWSTR) -> WinResult<()> {
        Ok(())
    }

    fn OnDeviceRemoved(&self, _: &PCWSTR) -> WinResult<()> {
        Ok(())
    }

    fn OnPropertyValueChanged(&self, _: &PCWSTR, _: &PROPERTYKEY) -> WinResult<()> {
        Ok(())
    }
}

/// # Safety
/// `format` must point to a valid format including its extension.
unsafe fn parse(format: *const WAVEFORMATEX) -> Result<MixFormat, AudioError> {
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
    Ok(MixFormat::new(rate, channels, sample, mask))
}

pub(crate) struct Endpoint {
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
pub(crate) fn default_device(devices: &IMMDeviceEnumerator) -> WinResult<(IMMDevice, String)> {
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
    /// The thread must be in an apartment.
    pub fn open(source: SoundSource) -> Result<Self, AudioError> {
        // SAFETY: plain COM call.
        let devices: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };
        let (device, id) = default_device(&devices)?;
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
            let format = parse(raw).and_then(|format| {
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

    /// How many seconds ago the last sound was heard that [`read`](Self::read) returned. WASAPI
    /// says nothing about it, and it is little.
    pub fn age(&self) -> f64 {
        0.0
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        // SAFETY: plain COM call. It fails when the device is gone, which is fine here.
        let _ = unsafe { self.client.Stop() };
    }
}
