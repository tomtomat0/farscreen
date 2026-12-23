//! A tone nobody hears, so the tests can tell that the sound of the computer really arrives:
//! 20 Hz at -60 dB is far below what an ear can notice, but not below what the loopback delivers.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use windows::Win32::Media::Audio::{
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMOPTIONS_RAW, AudioClientProperties, IAudioClient,
    IAudioClient2, IAudioRenderClient, IMMDeviceEnumerator, MMDeviceEnumerator, eConsole, eRender,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
};
use windows::core::Interface;

const HZ: f64 = 20.0;
/// The most a test may play (ARCHITECTURE.md, section 9).
const AMPLITUDE: f64 = 0.001;

/// Plays on the default device until `ended`. Changes no volume.
pub fn play(ended: &AtomicBool) -> Result<(), Box<dyn std::error::Error>> {
    // SAFETY: plain COM calls; the buffer is used only between GetBuffer and ReleaseBuffer, and
    // the format until it is freed.
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let device = devices.GetDefaultAudioEndpoint(eRender, eConsole)?;
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        // The effects of a sound driver may amplify quiet sounds.
        client
            .cast::<IAudioClient2>()?
            .SetClientProperties(&AudioClientProperties {
                cbSize: size_of::<AudioClientProperties>() as u32,
                Options: AUDCLNT_STREAMOPTIONS_RAW,
                ..Default::default()
            })?;
        let format = client.GetMixFormat()?;
        let f = format.read_unaligned();
        let (rate, channels, bits) = (f.nSamplesPerSec, usize::from(f.nChannels), f.wBitsPerSample);
        let opened = client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 2_000_000, 0, format, None);
        CoTaskMemFree(Some(format as *const _));
        opened?;
        if bits != 32 {
            return Err("only for devices mixed in 32-bit float".into());
        }
        let render: IAudioRenderClient = client.GetService()?;
        let size = client.GetBufferSize()?;
        client.Start()?;
        let step = std::f64::consts::TAU * HZ / f64::from(rate);
        let mut n = 0u64;
        while !ended.load(Ordering::Relaxed) {
            let free = size - client.GetCurrentPadding()?;
            if free > 0 {
                let data = render.GetBuffer(free)?.cast::<f32>();
                let data = std::slice::from_raw_parts_mut(data, free as usize * channels);
                for frame in data.chunks_exact_mut(channels) {
                    frame.fill(((step * n as f64).sin() * AMPLITUDE) as f32);
                    n += 1;
                }
                render.ReleaseBuffer(free, 0)?;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        client.Stop()?;
    }
    Ok(())
}
