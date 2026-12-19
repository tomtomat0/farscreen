//! Keeps the encoder of a stopped pipeline for a few seconds. Opening one takes a third of a second
//! and leaks handles inside Intel's driver, and stopping is often followed by the next start.

use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};
use windows::Win32::Media::MediaFoundation::IMFDXGIDeviceManager;

use crate::catalog::EncoderInfo;
use crate::d3d::Device;
use crate::encoder::Encoder;

/// Long enough for "stop here, start there", too short to count as using memory at idle.
const KEEP: Duration = Duration::from_secs(10);

/// An encoder that is ready for another pipeline, with what it was made from. Fields are dropped
/// in order.
pub(crate) struct Kit {
    pub encoder: Encoder,
    pub manager: IMFDXGIDeviceManager,
    pub device: Arc<Device>,
}

// The device manager is free-threaded; for the others see there.
unsafe impl Send for Kit {}

#[derive(Default)]
pub(crate) struct Warm {
    slot: Arc<Slot>,
}

#[derive(Default)]
struct Slot {
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    kept: Option<(Kit, Instant)>,
    /// A thread waits for the end of `kept`. It exists only as long as there is something to keep.
    watched: bool,
}

impl Warm {
    /// Only the newest one is kept.
    pub fn put(&self, kit: Kit) {
        let mut state = self.slot.state.lock();
        let old = state.kept.replace((kit, Instant::now() + KEEP));
        if !state.watched {
            let slot = Arc::clone(&self.slot);
            let thread = std::thread::Builder::new().name("farscreen-warm".into());
            match thread.spawn(move || slot.watch()) {
                Ok(_) => state.watched = true,
                Err(err) => {
                    tracing::warn!(%err, "cannot keep the encoder");
                    let kit = state.kept.take();
                    drop(state);
                    drop(kit);
                    return;
                }
            }
        }
        drop(state);
        self.slot.changed.notify_all();
        // Closing an encoder takes a moment, so not under the lock.
        drop(old);
    }

    pub fn take(&self, info: &EncoderInfo) -> Option<Kit> {
        let mut state = self.slot.state.lock();
        let (kit, _) = state
            .kept
            .take_if(|(kit, _)| kit.encoder.info() == info && !kit.device.is_lost())?;
        drop(state);
        self.slot.changed.notify_all();
        Some(kit)
    }

    /// Closes the kept encoder now. Returns when that is done.
    pub fn clear(&self) {
        let kit = self.slot.state.lock().kept.take();
        self.slot.changed.notify_all();
        drop(kit);
    }
}

impl Drop for Warm {
    fn drop(&mut self) {
        self.clear();
    }
}

impl Slot {
    fn watch(&self) {
        let mut state = self.state.lock();
        while let Some((_, end)) = &state.kept {
            let end = *end;
            if Instant::now() >= end {
                break;
            }
            self.changed.wait_until(&mut state, end);
        }
        state.watched = false;
        let kit = state.kept.take();
        drop(state);
        drop(kit);
    }
}
