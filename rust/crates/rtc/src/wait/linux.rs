//! An eventfd, in an epoll set together with the sockets that share it.

use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::ptr::null;
use std::time::{Duration, Instant};

use crate::error::{SystemError, SystemResult};

/// Marks the eventfd among the ready ones. Sockets have 1.
const WAKE: u64 = 0;
const SOCKET: u64 = 1;

/// Auto-reset event: one `set` wakes one wait, also when it comes first.
pub(crate) struct Event {
    wake: OwnedFd,
    /// Readable while the event is set or one of the sockets has something.
    any: OwnedFd,
}

fn owned(what: &'static str, fd: RawFd) -> SystemResult<OwnedFd> {
    if fd < 0 {
        return Err(SystemError::last(what));
    }
    // SAFETY: the new descriptor is owned by nobody else.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

impl Event {
    pub fn new() -> SystemResult<Self> {
        // SAFETY: plain calls.
        let (wake, any) = unsafe {
            (
                owned(
                    "make an event",
                    libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK),
                )?,
                owned("watch an event", libc::epoll_create1(libc::EPOLL_CLOEXEC))?,
            )
        };
        let event = Self { wake, any };
        event
            .add(event.wake.as_raw_fd(), WAKE)
            .map_err(|_| SystemError::last("watch an event"))?;
        Ok(event)
    }

    pub fn set(&self) {
        let once = 1u64;
        // SAFETY: writes 8 bytes. It can only fail when the counter is full, and then it is set.
        unsafe { libc::write(self.wake.as_raw_fd(), (&raw const once).cast(), 8) };
    }

    /// From now on, the event also counts as set while this socket has something to read. Closing
    /// the socket ends that.
    pub fn watch(&self, socket: BorrowedFd<'_>) -> io::Result<()> {
        self.add(socket.as_raw_fd(), SOCKET)
    }

    /// Readable while the event is set, for loops of their own. [`take`](Self::take) resets it.
    pub fn as_raw_fd(&self) -> RawFd {
        self.any.as_raw_fd()
    }

    fn add(&self, fd: RawFd, kind: u64) -> io::Result<()> {
        let mut event = libc::epoll_event {
            events: libc::EPOLLIN as u32,
            u64: kind,
        };
        // SAFETY: both descriptors are open, and the event is only read.
        let added =
            unsafe { libc::epoll_ctl(self.any.as_raw_fd(), libc::EPOLL_CTL_ADD, fd, &mut event) };
        if added == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    /// Resets the event. True when it was set.
    pub fn take(&self) -> bool {
        let mut ready = [libc::epoll_event { events: 0, u64: 0 }; 8];
        // SAFETY: the list has room for as many as it says.
        let count = unsafe {
            libc::epoll_wait(
                self.any.as_raw_fd(),
                ready.as_mut_ptr(),
                ready.len() as i32,
                0,
            )
        };
        let mut set = false;
        for event in &ready[..count.max(0) as usize] {
            set |= if event.u64 == WAKE {
                let mut times = 0u64;
                // SAFETY: reads 8 bytes. It fails when another wait was faster.
                (unsafe { libc::read(self.wake.as_raw_fd(), (&raw mut times).cast(), 8) }) == 8
            } else {
                true
            };
        }
        set
    }
}

/// The timeouts of `ppoll` are precise by themselves. This only exists because Windows needs a
/// timer for that.
pub(crate) struct Timer(());

impl Timer {
    pub fn new() -> SystemResult<Self> {
        Ok(Self(()))
    }
}

/// Waits for the event or the deadline. True when the event was set.
pub(crate) fn wait(event: &Event, _timer: &Timer, deadline: Option<Instant>) -> bool {
    loop {
        if event.take() {
            return true;
        }
        let left = deadline.map(|d| d.saturating_duration_since(Instant::now()));
        if left == Some(Duration::ZERO) {
            return false;
        }
        let left = left.map(|left| libc::timespec {
            tv_sec: left.as_secs().min(i32::MAX as u64) as libc::time_t,
            tv_nsec: left.subsec_nanos().into(),
        });
        let mut any = libc::pollfd {
            fd: event.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: the descriptor stays open, and `left` lives until the call returns. Whether it
        // was woken, too late or interrupted by a signal is found out above.
        unsafe {
            let left = left.as_ref().map_or(null(), |left| left as *const _);
            libc::ppoll(&mut any, 1, left, null());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::thread;

    /// Packets are paced by this, and a thread must not sleep through what comes meanwhile.
    #[test]
    fn wakes_within_a_millisecond() {
        let (there, back) = (
            Arc::new(Event::new().unwrap()),
            Arc::new(Event::new().unwrap()),
        );
        let (from, to) = (there.clone(), back.clone());
        const TURNS: usize = 200;
        let echo = thread::spawn(move || {
            let timer = Timer::new().unwrap();
            (0..TURNS).for_each(|_| {
                wait(&from, &timer, None);
                to.set();
            });
        });
        let timer = Timer::new().unwrap();
        let mut times: Vec<_> = (0..TURNS)
            .map(|_| {
                let start = Instant::now();
                there.set();
                wait(&back, &timer, None);
                start.elapsed()
            })
            .collect();
        echo.join().unwrap();
        let mut late: Vec<_> = (0..100)
            .map(|_| {
                let end = Instant::now() + Duration::from_micros(300);
                assert!(!wait(&back, &timer, Some(end)));
                end.elapsed()
            })
            .collect();
        times.sort();
        late.sort();
        println!(
            "there and back {:?}, too late by {:?}",
            times[TURNS / 2],
            late[50]
        );
        // The middle one: another process may take the processor away now and then.
        assert!(times[TURNS / 2] < Duration::from_millis(1));
        assert!(late[50] < Duration::from_millis(1));
    }

    #[test]
    fn many_sets_are_one_wake_up() {
        let (event, timer) = (Event::new().unwrap(), Timer::new().unwrap());
        (0..5).for_each(|_| event.set());
        assert!(wait(&event, &timer, None));
        assert!(!wait(&event, &timer, Some(Instant::now())));
    }
}
