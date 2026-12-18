//! Plays a barely audible tone on the default device, to test the loopback.
//! `tone [hz] [seconds] [left|right|both] [amplitude, at most 0.001] [raw]`
//!
//! `raw` skips the effects of the sound driver for this tone, which may amplify quiet sounds.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::ISimpleAudioVolume;
use windows::Win32::Media::Audio::{
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMOPTIONS_RAW, AudioClientProperties, IAudioClient,
    IAudioClient2, IAudioRenderClient, IMMDeviceEnumerator, MMDeviceEnumerator, eConsole, eRender,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::core::Interface;

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let number = |i: usize, default: f64| args.get(i).map_or(Ok(default), |a| a.parse());
    let (hz, seconds) = (number(0, 1000.0)?, number(1, 5.0)?);
    let side = args.get(2).map_or("both", String::as_str);
    // Never louder: this may run while somebody is wearing headphones.
    let amplitude = number(3, 0.001)?.clamp(0.0, 0.001) as f32;
    // SAFETY: plain COM calls; the render buffer is used only between GetBuffer and ReleaseBuffer.
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let device = devices.GetDefaultAudioEndpoint(eRender, eConsole)?;
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None).context("activate")?;
        if args.get(4).is_some_and(|a| a == "raw") {
            client
                .cast::<IAudioClient2>()?
                .SetClientProperties(&AudioClientProperties {
                    cbSize: size_of::<AudioClientProperties>() as u32,
                    Options: AUDCLNT_STREAMOPTIONS_RAW,
                    ..Default::default()
                })?;
        }
        let format = client.GetMixFormat()?;
        let f = format.read_unaligned();
        let (rate, channels, bits) = (f.nSamplesPerSec, usize::from(f.nChannels), f.wBitsPerSample);
        if bits != 32 {
            bail!("only for devices mixed in 32-bit float");
        }
        client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 1_000_000, 0, format, None)?;
        let render: IAudioRenderClient = client.GetService()?;
        let size = client.GetBufferSize()?;
        client.Start()?;
        // Only read: whether the loopback follows the volume depends on the device.
        let volume: IAudioEndpointVolume = device.Activate(CLSCTX_ALL, None)?;
        let session: ISimpleAudioVolume = client.GetService()?;
        println!(
            "device volume {:.3} ({:.1} dB), muted {}, hardware support {:#x}; program volume {:.3}, muted {}",
            volume.GetMasterVolumeLevelScalar()?,
            volume.GetMasterVolumeLevel()?,
            volume.GetMute()?.as_bool(),
            volume.QueryHardwareSupport()?,
            session.GetMasterVolume()?,
            session.GetMute()?.as_bool()
        );
        println!("{hz} Hz, {side}, amplitude {amplitude}, {rate} Hz with {channels} channels");
        let end = Instant::now() + Duration::from_secs_f64(seconds);
        let mut n = 0u64;
        while Instant::now() < end {
            let free = size - client.GetCurrentPadding()?;
            if free > 0 {
                let data = render.GetBuffer(free)?.cast::<f32>();
                let data = std::slice::from_raw_parts_mut(data, free as usize * channels);
                for frame in data.chunks_exact_mut(channels) {
                    let value = (std::f64::consts::TAU * hz * n as f64 / f64::from(rate)).sin()
                        as f32
                        * amplitude;
                    frame.fill(0.0);
                    if side != "right" {
                        frame[0] = value;
                    }
                    if side != "left" && channels > 1 {
                        frame[1] = value;
                    }
                    n += 1;
                }
                render.ReleaseBuffer(free, 0)?;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        client.Stop()?;
    }
    Ok(())
}
