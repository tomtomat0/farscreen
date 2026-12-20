use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};

/// Membership of this thread in the multithreaded apartment. Must outlive the COM objects that
/// the thread uses.
pub(super) struct Apartment(bool);

impl Apartment {
    pub fn enter() -> Self {
        // SAFETY: plain call, paired with the one in `drop`. It fails in a thread that chose the
        // other kind of apartment, where COM works as well.
        Self(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok())
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: see above.
            unsafe { CoUninitialize() };
        }
    }
}
