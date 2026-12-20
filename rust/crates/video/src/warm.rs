//! Keeps the encoder of a stopped pipeline for a few seconds. Opening one takes a third of a second
//! and leaks handles inside Intel's driver, and stopping is often followed by the next start.

use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};
use windows::Win32::Media::MediaFoundation::IMFDXGIDeviceManager;

use crate::catalog::EncoderInfo;
use crate::d3d::Device;
use crate::encoder::Encoder;
use crate::mf::Runtime;

/// Long enough for "stop here, start there", too short to count as using memory at idle.
const KEEP: Duration = Duration::from_secs(10);

/// An encoder that is ready for another pipeline, with what it was made from. Fields are dropped
/// in order.
pub(crate) struct Kit {
    pub encoder: Encoder,
    pub manager: IMFDXGIDeviceManager,
    pub device: Arc<Device>,
    /// The manager is an object of Media Foundation, too.
    pub _runtime: Runtime,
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
    /// How many [`Closing`] there are.
    closing: usize,
}

/// Something on a graphics card that is on its way out, on whatever thread. [`Warm::clear`] waits
/// until none is left.
pub(crate) struct Closing {
    slot: Arc<Slot>,
    kit: Option<Kit>,
}

impl Closing {
    /// `state` is that of `slot`, so that nobody sees the kit neither kept nor closing.
    fn new(slot: &Arc<Slot>, state: &mut State, kit: Option<Kit>) -> Self {
        state.closing += 1;
        let slot = Arc::clone(slot);
        Self { slot, kit }
    }
}

impl Drop for Closing {
    fn drop(&mut self) {
        // Closing an encoder takes a moment, so not under the lock.
        drop(self.kit.take());
        self.slot.state.lock().closing -= 1;
        self.slot.changed.notify_all();
    }
}

impl Warm {
    /// Only the newest one is kept.
    pub fn put(&self, kit: Kit) {
        let mut state = self.slot.state.lock();
        let old = state.kept.replace((kit, Instant::now() + KEEP));
        let mut old = old.map(|(kit, _)| Closing::new(&self.slot, &mut state, Some(kit)));
        if !state.watched {
            let slot = Arc::clone(&self.slot);
            let thread = std::thread::Builder::new().name("farscreen-warm".into());
            match thread.spawn(move || slot.watch()) {
                Ok(_) => state.watched = true,
                Err(err) => {
                    tracing::warn!(%err, "cannot keep the encoder");
                    let kit = state.kept.take().map(|(kit, _)| kit);
                    // Without a thread `old` is empty: nothing was kept.
                    old = Some(Closing::new(&self.slot, &mut state, kit));
                }
            }
        }
        drop(state);
        self.slot.changed.notify_all();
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

    /// For work that holds a graphics card and has been told to end.
    pub fn closing(&self) -> Closing {
        Closing::new(&self.slot, &mut self.slot.state.lock(), None)
    }

    /// Closes the kept encoder, on a thread of its own, as a driver may never return. Waits up to
    /// `wait` and returns whether nothing is left, also of what others are closing.
    pub fn clear(&self, wait: Duration) -> bool {
        let until = Instant::now() + wait;
        let mut state = self.slot.state.lock();
        if let Some((kit, _)) = state.kept.take() {
            let closing = Closing::new(&self.slot, &mut state, Some(kit));
            drop(state);
            self.slot.changed.notify_all();
            let thread = std::thread::Builder::new().name("farscreen-close".into());
            // Where no thread can be had, this closes it here.
            if let Err(err) = thread.spawn(move || drop(closing)) {
                tracing::warn!(%err, "closed an encoder without a thread");
            }
            state = self.slot.state.lock();
        }
        while state.closing > 0 {
            if self.slot.changed.wait_until(&mut state, until).timed_out() {
                return state.closing == 0;
            }
        }
        true
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        let state = self.slot.state.lock();
        state.kept.is_none() && state.closing == 0
    }
}

impl Drop for Warm {
    fn drop(&mut self) {
        // Usually the end of the process, which should not cut a driver off in the middle.
        self.clear(Duration::from_secs(1));
    }
}

impl Slot {
    fn watch(self: Arc<Self>) {
        let mut state = self.state.lock();
        while let Some((_, end)) = &state.kept {
            let end = *end;
            if Instant::now() >= end {
                break;
            }
            self.changed.wait_until(&mut state, end);
        }
        state.watched = false;
        let kit = state.kept.take().map(|(kit, _)| kit);
        let closing = kit.map(|kit| Closing::new(&self, &mut state, Some(kit)));
        drop(state);
        drop(closing);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clearing_waits_for_what_others_close_but_not_for_ever() {
        let warm = Warm::default();
        assert!(warm.clear(Duration::ZERO));
        let closing = warm.closing();
        let start = Instant::now();
        assert!(!warm.clear(Duration::from_millis(50)));
        assert!(start.elapsed() >= Duration::from_millis(50));
        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            drop(closing);
        });
        assert!(warm.clear(Duration::from_secs(5)));
        thread.join().unwrap();
        assert!(warm.is_empty());
    }
}
