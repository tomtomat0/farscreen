//! Places where tests break things on purpose. In normal builds every check is empty.

use crate::error::Result;

/// Where a failure can be injected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Spot {
    /// Opening or reworking an encoder.
    Open { hardware: bool },
    /// Handing a picture to the encoder.
    Encode { hardware: bool },
    /// Starting the capture of a screen or window.
    Capture,
}

#[cfg(not(test))]
#[derive(Default)]
pub(crate) struct Faults;

#[cfg(not(test))]
impl Faults {
    #[inline]
    pub fn check(&self, _spot: Spot) -> Result<()> {
        Ok(())
    }

    #[inline]
    pub fn no_textures(&self) -> bool {
        false
    }
}

/// Where the thread behind a hardware encoder can be stopped.
#[cfg(not(test))]
#[inline]
pub(crate) fn event_gate() {}

#[cfg(test)]
pub(crate) use injected::{Faults, event_gate, hold_events};

#[cfg(test)]
mod injected {
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::SeqCst};
    use std::time::Duration;

    use parking_lot::{Condvar, Mutex};

    use super::{Result, Spot};
    use crate::error::VideoError;

    #[derive(Default)]
    pub(crate) struct Faults {
        /// The graphics card is away: everything that needs its encoder fails.
        pub card_gone: AtomicBool,
        /// How often a hardware encoder was opened or reworked, or at least tried.
        pub opens: AtomicU32,
        pub no_textures: AtomicBool,
        pub panic: AtomicBool,
        /// Encoding does not return until this is false again, like a stuck driver.
        pub stuck: Mutex<bool>,
        /// The system refuses every new capture with "access denied", as in a session that may not
        /// capture.
        pub capture_denied: AtomicBool,
        pub unstuck: Condvar,
    }

    #[cfg(windows)]
    fn access_denied() -> VideoError {
        VideoError::Windows {
            what: "injected failure",
            source: windows::Win32::Foundation::E_ACCESSDENIED.into(),
        }
    }

    #[cfg(windows)]
    fn card_removed() -> VideoError {
        VideoError::Windows {
            what: "injected failure",
            source: windows::Win32::Graphics::Dxgi::DXGI_ERROR_DEVICE_REMOVED.into(),
        }
    }

    #[cfg(target_os = "linux")]
    fn access_denied() -> VideoError {
        VideoError::System {
            what: "injected failure",
            detail: "access denied".into(),
        }
    }

    #[cfg(target_os = "linux")]
    fn card_removed() -> VideoError {
        VideoError::System {
            what: "injected failure",
            detail: "the graphics card is gone".into(),
        }
    }

    /// For all encoders, as their threads know nothing of engines.
    static HELD: Mutex<bool> = Mutex::new(false);
    static FREE: Condvar = Condvar::new();

    pub(crate) fn event_gate() {
        let mut held = HELD.lock();
        while *held {
            FREE.wait(&mut held);
        }
    }

    pub(crate) fn hold_events(hold: bool) {
        *HELD.lock() = hold;
        FREE.notify_all();
    }

    impl Faults {
        pub fn check(&self, spot: Spot) -> Result<()> {
            if let Spot::Encode { .. } = spot {
                let mut stuck = self.stuck.lock();
                while *stuck {
                    self.unstuck.wait_for(&mut stuck, Duration::from_secs(60));
                }
                assert!(!self.panic.swap(false, SeqCst), "injected panic");
            }
            if spot == (Spot::Open { hardware: true }) {
                self.opens.fetch_add(1, SeqCst);
            }
            if spot == Spot::Capture {
                if self.capture_denied.load(SeqCst) {
                    return Err(access_denied());
                }
                return Ok(());
            }
            let (Spot::Open { hardware } | Spot::Encode { hardware }) = spot else {
                return Ok(());
            };
            if hardware && self.card_gone.load(SeqCst) {
                return Err(card_removed());
            }
            Ok(())
        }

        pub fn no_textures(&self) -> bool {
            self.no_textures.load(SeqCst)
        }

        pub fn release(&self) {
            *self.stuck.lock() = false;
            self.unstuck.notify_all();
        }
    }
}
