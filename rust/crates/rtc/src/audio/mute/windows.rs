//! The mute switches of WASAPI.

use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{IMMDeviceEnumerator, MMDeviceEnumerator};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
use windows::core::{HSTRING, Result as WinResult};

use super::super::apartment::Apartment;
use super::Switches;

pub(super) struct SystemSwitches;

impl SystemSwitches {
    /// The caller must be in an apartment for as long as it keeps the result.
    fn volume(device: &str) -> WinResult<IAudioEndpointVolume> {
        // SAFETY: plain COM calls.
        unsafe {
            let devices: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            devices
                .GetDevice(&HSTRING::from(device))?
                .Activate(CLSCTX_ALL, None)
        }
    }
}

impl Switches for SystemSwitches {
    fn is_muted(&self, device: &str) -> WinResult<bool> {
        let _apartment = Apartment::enter();
        // SAFETY: plain COM call.
        Ok(unsafe { Self::volume(device)?.GetMute()? }.as_bool())
    }

    fn set_muted(&self, device: &str, muted: bool) -> WinResult<()> {
        let _apartment = Apartment::enter();
        // SAFETY: plain COM call without an event context.
        unsafe { Self::volume(device)?.SetMute(muted, std::ptr::null()) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::endpoint::Devices;

    /// Only reads the switch of the default device.
    #[test]
    #[ignore = "needs a sound device"]
    fn reads_the_real_switch() {
        let _apartment = Apartment::enter();
        let id = Devices::watch(|| {}).unwrap().default_id().unwrap();
        println!("{id} muted: {}", SystemSwitches.is_muted(&id).unwrap());
        assert!(SystemSwitches.is_muted("no such device").is_err());
    }
}
