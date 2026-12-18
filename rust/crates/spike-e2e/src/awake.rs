//! Keeps the display on while it is being sent: Windows stops capture when it goes dark. This is
//! a request that ends with the process, not a change of the power settings.

use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Power::{
    PowerCreateRequest, PowerRequestDisplayRequired, PowerRequestSystemRequired, PowerSetRequest,
};
use windows::Win32::System::Threading::{
    POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT, REASON_CONTEXT_0,
};
use windows::core::{PWSTR, Result};

/// Closing the handle takes the request back.
pub struct KeepAwake(#[expect(dead_code, reason = "held until it is dropped")] OwnedHandle);

impl KeepAwake {
    pub fn start() -> Result<Self> {
        let mut reason: Vec<u16> = "Sending the screen\0".encode_utf16().collect();
        let context = REASON_CONTEXT {
            Version: 0,
            Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
            Reason: REASON_CONTEXT_0 {
                SimpleReasonString: PWSTR(reason.as_mut_ptr()),
            },
        };
        // SAFETY: Windows copies the text during the call, and nobody else owns the new handle.
        unsafe {
            let handle = OwnedHandle::from_raw_handle(PowerCreateRequest(&context)?.0);
            let request = HANDLE(handle.as_raw_handle());
            PowerSetRequest(request, PowerRequestDisplayRequired)?;
            PowerSetRequest(request, PowerRequestSystemRequired)?;
            Ok(Self(handle))
        }
    }
}
