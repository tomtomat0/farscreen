//! The multimedia class scheduler.

use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW,
};
use windows::core::w;

/// Better scheduling under load, until it is dropped on the same thread. Windows does not close the
/// handle when the thread ends.
pub(crate) struct Priority(Option<HANDLE>);

/// Threads work without it, too.
pub(crate) fn prioritize() -> Priority {
    let mut task = 0;
    // SAFETY: plain call with a constant name.
    Priority(unsafe { AvSetMmThreadCharacteristicsW(w!("Audio"), &mut task) }.ok())
}

impl Drop for Priority {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            // SAFETY: from AvSetMmThreadCharacteristicsW, given back once.
            let _ = unsafe { AvRevertMmThreadCharacteristics(handle) };
        }
    }
}
