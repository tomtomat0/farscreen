//! Sleep, wake and the display switching off, from WM_POWERBROADCAST.

use std::cell::Cell;

use windows::{
    Win32::{
        Foundation::{HANDLE, HWND},
        System::{
            Power::{
                HPOWERNOTIFY, POWERBROADCAST_SETTING, RegisterPowerSettingNotification,
                RegisterSuspendResumeNotification, UnregisterPowerSettingNotification,
                UnregisterSuspendResumeNotification,
            },
            SystemServices::GUID_SESSION_DISPLAY_STATUS,
        },
        UI::WindowsAndMessaging::{
            DEVICE_NOTIFY_WINDOW_HANDLE, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMECRITICAL,
            PBT_APMRESUMESUSPEND, PBT_APMSUSPEND, PBT_POWERSETTINGCHANGE,
        },
    },
    core::Result as WinResult,
};

use crate::shell::ShellEvent;

/// Lives as long as the control window it is for.
pub(crate) struct Power {
    suspend: WinResult<HPOWERNOTIFY>,
    display: WinResult<HPOWERNOTIFY>,
    suspended: Cell<bool>,
    display_on: Cell<bool>,
}

impl Power {
    pub fn watch(owner: HWND) -> Self {
        let owner = HANDLE(owner.0);
        // SAFETY: the window exists, and both registrations are undone in Drop.
        let this = unsafe {
            Self {
                // PCs with modern standby send no suspend messages without this.
                suspend: RegisterSuspendResumeNotification(owner, DEVICE_NOTIFY_WINDOW_HANDLE),
                display: RegisterPowerSettingNotification(
                    owner,
                    &GUID_SESSION_DISPLAY_STATUS,
                    DEVICE_NOTIFY_WINDOW_HANDLE,
                ),
                suspended: Cell::new(false),
                display_on: Cell::new(true),
            }
        };
        for failed in [&this.suspend, &this.display] {
            if let Err(e) = failed {
                tracing::warn!(%e, "Windows will not tell about standby or the display");
            }
        }
        this
    }

    /// `None` for everything that changes nothing. Windows repeats itself: a resume has one message
    /// for the computer and one for the user, older PCs send suspend messages twice (broadcast and
    /// registration), and the display state also comes right after registering.
    ///
    /// # Safety
    /// The arguments are those of a WM_POWERBROADCAST that is being handled.
    pub unsafe fn message(&self, wparam: usize, lparam: isize) -> Option<ShellEvent> {
        match wparam as u32 {
            PBT_APMSUSPEND => (!self.suspended.replace(true)).then_some(ShellEvent::Suspend),
            PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND | PBT_APMRESUMECRITICAL => {
                self.suspended.replace(false).then_some(ShellEvent::Resume)
            }
            PBT_POWERSETTINGCHANGE => {
                // SAFETY: Windows passes a POWERBROADCAST_SETTING with this message.
                let setting = unsafe { (lparam as *const POWERBROADCAST_SETTING).as_ref() }?;
                if setting.PowerSetting != GUID_SESSION_DISPLAY_STATUS {
                    return None;
                }
                // 0 off, 1 on, 2 dimmed: a little-endian DWORD, of which one byte is declared.
                let on = setting.Data[0] != 0;
                (self.display_on.replace(on) != on).then_some(ShellEvent::DisplayOn(on))
            }
            _ => None,
        }
    }
}

impl Drop for Power {
    fn drop(&mut self) {
        // SAFETY: from the matching register functions, undone once.
        unsafe {
            if let Ok(handle) = self.suspend {
                let _ = UnregisterSuspendResumeNotification(handle);
            }
            if let Ok(handle) = self.display {
                let _ = UnregisterPowerSettingNotification(handle);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Without registering, so that the real display cannot interfere.
    #[test]
    fn only_changes_of_the_display_are_told() {
        let power = Power {
            suspend: Err(windows::core::Error::empty()),
            display: Err(windows::core::Error::empty()),
            suspended: Cell::new(false),
            display_on: Cell::new(true),
        };
        let told = |id, state| {
            let setting = POWERBROADCAST_SETTING {
                PowerSetting: id,
                DataLength: 4,
                Data: [state],
            };
            // SAFETY: the pointer is valid during the call.
            match unsafe {
                power.message(
                    PBT_POWERSETTINGCHANGE as usize,
                    (&raw const setting) as isize,
                )
            } {
                Some(ShellEvent::DisplayOn(on)) => Some(on),
                _ => None,
            }
        };
        let display = GUID_SESSION_DISPLAY_STATUS;
        let states = [1, 0, 0, 2, 1].map(|state| told(display, state));
        assert_eq!(states, [None, Some(false), None, Some(true), None]);
        assert_eq!(told(windows::core::GUID::zeroed(), 0), None);
        // SAFETY: null is checked.
        assert!(unsafe { power.message(PBT_POWERSETTINGCHANGE as usize, 0) }.is_none());
    }
}
