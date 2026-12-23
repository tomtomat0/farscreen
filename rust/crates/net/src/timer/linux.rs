//! `clock_nanosleep` to a moment on `CLOCK_MONOTONIC`, the clock behind [`Instant`]. The kernel
//! uses high-resolution timers for it, so nothing has to be opened or set up.

use std::cell::Cell;
use std::io;
use std::marker::PhantomData;
use std::time::{Duration, Instant};

/// The most a pacing thread asks for. -20 would compete with threads of the kernel.
const NICE: i32 = -10;

/// A timer for one thread. Pacers wait for absolute moments, so lateness does not add up, and
/// send what is due in a burst when they wake late.
///
/// Call [`raise_thread_priority`] on the pacing thread first.
pub struct PreciseTimer {
    /// `Send` but not `Sync`, as on Windows.
    one_thread: PhantomData<Cell<()>>,
}

impl PreciseTimer {
    /// Never fails on Linux.
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            one_thread: PhantomData,
        })
    }

    /// Always true: every kernel we support has high-resolution timers.
    pub fn is_high_resolution(&self) -> bool {
        true
    }

    /// Returns at `deadline`, at once when it has passed.
    pub fn sleep_until(&self, deadline: Instant) {
        loop {
            // The clock is read before the time left, so a pause in between makes the sleep end
            // early, which the loop corrects, and never late.
            let now = monotonic_now();
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            let until = after(now, left);
            // SAFETY: `until` is a live timespec, and no remainder is asked for.
            let status = unsafe {
                libc::clock_nanosleep(
                    libc::CLOCK_MONOTONIC,
                    libc::TIMER_ABSTIME,
                    &until,
                    std::ptr::null_mut(),
                )
            };
            // A signal ends the sleep early; the loop goes on with what is left.
            if status != 0 && status != libc::EINTR {
                std::thread::sleep(left);
            }
        }
    }

    /// Returns after `duration`.
    pub fn sleep(&self, duration: Duration) {
        if duration.is_zero() {
            return;
        }
        match Instant::now().checked_add(duration) {
            Some(deadline) => self.sleep_until(deadline),
            None => std::thread::sleep(duration),
        }
    }
}

fn monotonic_now() -> libc::timespec {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `now` is a live local. The clock always exists, so the call cannot fail.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
    now
}

/// `now` plus `left`. The furthest moment there is when that does not fit.
fn after(now: libc::timespec, left: Duration) -> libc::timespec {
    // Both parts are below 10^9, so the sum fits.
    let nanos = now.tv_nsec + i64::from(left.subsec_nanos());
    let seconds = i64::try_from(left.as_secs()).unwrap_or(i64::MAX);
    libc::timespec {
        tv_sec: now
            .tv_sec
            .saturating_add(seconds)
            .saturating_add(nanos / 1_000_000_000),
        tv_nsec: nanos % 1_000_000_000,
    }
}

/// Lets the calling thread run before ordinary threads when its timer fires, so a busy computer
/// delays it less. For pacing threads that sleep most of the time; affects only this thread.
///
/// Never fails. Where the user may not raise priorities, which is the default on most systems,
/// RealtimeKit is asked in the background; it answers without a prompt. Without it the thread
/// stays as it is.
pub fn raise_thread_priority() -> io::Result<()> {
    // Without this the kernel may fire the timers of a thread 50 us late to save wakes.
    // SAFETY: the option takes one number and changes only this thread.
    unsafe { libc::prctl(libc::PR_SET_TIMERSLACK, 1 as libc::c_ulong) };
    // SAFETY: no pointers. On Linux the "process" 0 is the calling thread.
    if unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, NICE) } == 0 {
        return Ok(());
    }
    // SAFETY: no arguments, cannot fail.
    let thread = unsafe { libc::gettid() };
    let ask = move || match ask_realtime_kit(thread) {
        Ok(()) => tracing::debug!("RealtimeKit raised the priority of thread {thread}"),
        Err(error) => tracing::debug!("thread {thread} keeps its priority: {error}"),
    };
    // In a thread of its own, because the bus may take long and the caller has media to pace.
    let started = std::thread::Builder::new()
        .name("farscreen-rtkit".into())
        .spawn(ask);
    if let Err(error) = started {
        tracing::debug!("thread {thread} keeps its priority: {error}");
    }
    Ok(())
}

/// The service that desktops use for sound servers. It raises threads of the calling program only.
fn ask_realtime_kit(thread: libc::pid_t) -> io::Result<()> {
    const SERVICE: &str = "org.freedesktop.RealtimeKit1";
    let thread = u64::try_from(thread).map_err(io::Error::other)?;
    let call = async {
        let bus = zbus::Connection::system().await?;
        bus.call_method(
            Some(SERVICE),
            "/org/freedesktop/RealtimeKit1",
            Some(SERVICE),
            "MakeThreadHighPriority",
            &(thread, NICE),
        )
        .await
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async { tokio::time::timeout(Duration::from_secs(5), call).await })?
        .map_err(io::Error::other)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adds_to_a_moment() {
        let now = libc::timespec {
            tv_sec: 5,
            tv_nsec: 999_999_999,
        };
        let next = after(now, Duration::new(2, 1));
        assert_eq!((next.tv_sec, next.tv_nsec), (8, 0));
        let far = after(now, Duration::MAX);
        assert_eq!(far.tv_sec, i64::MAX);
        assert!((0..1_000_000_000).contains(&far.tv_nsec));
    }

    #[test]
    fn never_wakes_early() {
        let timer = PreciseTimer::new().expect("a timer");
        for _ in 0..50 {
            let due = Instant::now() + Duration::from_micros(300);
            timer.sleep_until(due);
            assert!(Instant::now() >= due);
        }
    }

    /// Only the calling thread changes, and a refusal is no error.
    #[test]
    fn raises_only_the_calling_thread() {
        // SAFETY: no pointers; 0 is the calling thread.
        let nice = || unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) };
        let before = nice();
        let raised = std::thread::spawn(move || {
            raise_thread_priority().expect("never fails");
            nice()
        });
        assert!(raised.join().expect("the thread") <= before);
        assert_eq!(nice(), before);
    }
}
