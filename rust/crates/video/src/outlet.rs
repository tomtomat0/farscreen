//! Callbacks that can be taken away from the threads that call them.

use std::sync::atomic::{AtomicBool, Ordering};

use parking_lot::Mutex;

use crate::error::{Result, VideoError, catch};

type Callback<T> = Box<dyn FnMut(T) + Send>;

/// Holds a callback behind a lock that is kept during every call. Once [`Outlet::close`] has
/// returned, no call is running and none can start, whatever other threads still do. A flag that
/// is checked before the call could not promise that.
pub(crate) struct Outlet<T> {
    callback: Mutex<Option<Callback<T>>>,
    broken: AtomicBool,
    panic: Mutex<Option<VideoError>>,
}

impl<T> Outlet<T> {
    pub fn new(callback: Callback<T>) -> Self {
        Self {
            callback: Mutex::new(Some(callback)),
            broken: AtomicBool::new(false),
            panic: Mutex::new(None),
        }
    }

    /// After a panic the callback is left alone, see [`Outlet::take_panic`].
    pub fn call(&self, value: T) -> Result<()> {
        if self.broken.load(Ordering::Acquire) {
            return Ok(());
        }
        let result = self.run(value);
        if let Err(err) = &result {
            *self.panic.lock() = Some(err.clone());
            self.broken.store(true, Ordering::Release);
        }
        result
    }

    /// The last message, sent even to a callback that has panicked before.
    pub fn call_last(&self, value: T) {
        if let Err(err) = self.run(value) {
            tracing::error!(%err, "the last event could not be delivered");
        }
        self.close();
    }

    fn run(&self, value: T) -> Result<()> {
        match &mut *self.callback.lock() {
            Some(callback) => catch("the callback for pictures", || callback(value)),
            None => Ok(()),
        }
    }

    /// The panic of an earlier call, once.
    pub fn take_panic(&self) -> Option<VideoError> {
        self.panic.lock().take()
    }

    pub fn replace(&self, callback: Callback<T>) {
        *self.callback.lock() = Some(callback);
        self.broken.store(false, Ordering::Release);
    }

    /// Waits for a running call. Must not be called from inside the callback.
    pub fn close(&self) {
        *self.callback.lock() = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::AtomicU32;
    use std::time::Duration;

    #[test]
    fn nothing_is_called_after_closing() {
        let calls = Arc::new(AtomicU32::new(0));
        let counter = Arc::clone(&calls);
        let outlet = Arc::new(Outlet::new(Box::new(move |()| {
            std::thread::sleep(Duration::from_millis(2));
            counter.fetch_add(1, Ordering::SeqCst);
        })));
        let caller = Arc::clone(&outlet);
        let running = Arc::new(AtomicBool::new(true));
        let go_on = Arc::clone(&running);
        let thread = std::thread::spawn(move || {
            while go_on.load(Ordering::SeqCst) {
                caller.call(()).unwrap();
            }
        });
        std::thread::sleep(Duration::from_millis(30));
        outlet.close();
        let after = calls.load(Ordering::SeqCst);
        assert!(after > 0);
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(calls.load(Ordering::SeqCst), after);
        running.store(false, Ordering::SeqCst);
        thread.join().unwrap();
    }

    #[test]
    fn a_panic_is_kept_and_the_last_event_still_arrives() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        let outlet = Outlet::new(Box::new(move |value: u32| {
            assert!(value != 2, "two is bad");
            log.lock().push(value);
        }));
        outlet.call(1).unwrap();
        assert!(outlet.call(2).is_err());
        outlet.call(3).unwrap();
        let panic = outlet.take_panic().unwrap().to_string();
        assert!(panic.contains("two is bad"), "{panic}");
        assert!(outlet.take_panic().is_none());
        outlet.call_last(4);
        outlet.call_last(5);
        assert_eq!(*seen.lock(), [1, 4]);
    }
}
