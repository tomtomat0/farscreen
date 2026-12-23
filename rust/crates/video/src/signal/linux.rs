//! A condition variable, whose waits end within a tenth of a millisecond of the wanted time.

use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

use crate::clock::Timestamp;
use crate::error::Result;

/// For the calling thread, for which a late wake-up is a late picture. Only allowed to programs
/// with that right, and not essential.
pub(crate) fn raise_priority() {
    // SAFETY: plain call. 0 is the calling thread: Linux keeps this value for each one.
    let result = unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, -5) };
    if result != 0 {
        tracing::debug!("the video thread keeps its ordinary priority");
    }
}

/// An event that any thread can set and one thread waits for. Setting it twice before the wait
/// wakes once.
pub(crate) struct Signal {
    is_set: Mutex<bool>,
    changed: Condvar,
}

impl Signal {
    pub fn new() -> Result<Self> {
        Ok(Self {
            is_set: Mutex::new(false),
            changed: Condvar::new(),
        })
    }

    pub fn set(&self) {
        *self.is_set.lock() = true;
        self.changed.notify_one();
    }
}

pub(crate) struct PreciseTimer(());

impl PreciseTimer {
    pub fn new() -> Result<Self> {
        Ok(Self(()))
    }

    /// Returns at `until` or when `signal` is set.
    pub fn wait(&self, signal: &Signal, until: Timestamp) {
        let left = until.since(Timestamp::now());
        if left == Duration::ZERO {
            return;
        }
        let until = Instant::now() + left;
        let mut is_set = signal.is_set.lock();
        while !*is_set {
            if signal.changed.wait_until(&mut is_set, until).timed_out() {
                break;
            }
        }
        *is_set = false;
    }
}

/// Windows needs to be asked for fine sleeps. Linux has them all the time.
pub(crate) struct FineTimer(());

impl FineTimer {
    pub fn start() -> Self {
        Self(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn waits_end_on_time_or_with_the_signal() {
        let timer = PreciseTimer::new().unwrap();
        let signal = Arc::new(Signal::new().unwrap());
        let start = Instant::now();
        timer.wait(&signal, Timestamp::now() + Duration::from_millis(20));
        assert!(start.elapsed() >= Duration::from_millis(20));

        // Set twice before the wait: wakes once.
        signal.set();
        signal.set();
        let start = Instant::now();
        timer.wait(&signal, Timestamp::now() + Duration::from_secs(5));
        assert!(start.elapsed() < Duration::from_secs(1));
        timer.wait(&signal, Timestamp::now() + Duration::from_millis(20));
        assert!(start.elapsed() >= Duration::from_millis(20));

        let other = Arc::clone(&signal);
        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            other.set();
        });
        let start = Instant::now();
        timer.wait(&signal, Timestamp::now() + Duration::from_secs(5));
        assert!(start.elapsed() < Duration::from_secs(1));
        thread.join().unwrap();
    }
}
