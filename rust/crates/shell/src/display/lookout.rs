//! A thread that sees what the main loop may miss: that the display is gone, and the signals that ask the
//! program to end.
//!
//! GTK and GDK wait inside their own functions, for a token of the compositor for example, and some of these
//! waits go on for ever once the connection has ended. The main loop does not turn again then, and nothing
//! that hangs on it runs. The thread ends the program in its place.
//!
//! It never judges by the main loop alone, which may stand still for a while: somebody must have asked for
//! the end, or the display must be gone, after which nothing goes on in any case.

use std::{
    cell::Cell,
    ffi::c_int,
    io,
    os::fd::RawFd,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::SeqCst},
        mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError, channel},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use gtk::glib::{
    self,
    ffi::{GFALSE, GSource, GSourceFunc, gboolean, gpointer},
    translate::ToGlibPtr,
};

use super::{ending_signals, g_unix_fd_source_new, g_unix_signal_source_new};

/// How long the main loop may take to notice. The word that the computer goes to sleep holds it up for
/// almost as long.
const NOTICE_LIMIT: Duration = Duration::from_secs(2);
/// How long the shell may then take to end. Its app has almost three seconds to stop what it sends.
const END_LIMIT: Duration = Duration::from_secs(5);
const STEP: Duration = Duration::from_millis(100);

/// See [`ShellOptions::finish`](crate::ShellOptions::finish).
pub(crate) type Finish = Arc<dyn Fn() + Send + Sync>;

/// Must go before what it watches.
pub(crate) struct Lookout {
    context: glib::MainContext,
    /// The main loop has begun with the end.
    begun: Arc<AtomicBool>,
    /// Tells the thread by its end that the shell has ended.
    alive: Option<Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

thread_local! {
    /// On the thread: the program has to end.
    static ALARM: Cell<bool> = const { Cell::new(false) };
}

// Once is enough, so each source goes with its first call.
unsafe extern "C" fn on_signal(_: gpointer) -> gboolean {
    ALARM.set(true);
    GFALSE
}

unsafe extern "C" fn on_end(_: c_int, _: glib::ffi::GIOCondition, _: gpointer) -> gboolean {
    ALARM.set(true);
    GFALSE
}

impl Lookout {
    pub fn start(finish: Finish) -> io::Result<Self> {
        let context = glib::MainContext::new();
        let begun = Arc::new(AtomicBool::new(false));
        let (alive, ended) = channel();
        let thread = {
            let (context, begun) = (context.clone(), begun.clone());
            thread::Builder::new()
                .name("farscreen-lookout".into())
                .stack_size(256 * 1024)
                .spawn(move || look_out(&context, &begun, &ended, &*finish))?
        };
        let lookout = Self {
            context,
            begun,
            alive: Some(alive),
            thread: Some(thread),
        };
        for signal in ending_signals() {
            // SAFETY: a new source, with the function for its kind.
            unsafe { lookout.attach(g_unix_signal_source_new(signal), Some(on_signal)) };
        }
        Ok(lookout)
    }

    /// Also looks at this connection, which must stay open as long as `self`. Only its end counts, and
    /// nothing is ever read here.
    pub fn watch(&self, connection: RawFd) {
        // An X server on another computer only stops to send.
        let end = glib::ffi::G_IO_HUP | glib::ffi::G_IO_ERR | libc::POLLRDHUP as u32;
        type OnFd = unsafe extern "C" fn(c_int, glib::ffi::GIOCondition, gpointer) -> gboolean;
        // SAFETY: a new source. GLib casts the function back to the kind that this one calls.
        unsafe {
            let call =
                std::mem::transmute::<OnFd, unsafe extern "C" fn(gpointer) -> gboolean>(on_end);
            self.attach(g_unix_fd_source_new(connection, end), Some(call));
        }
    }

    /// The main loop has begun with the end, and only needs its time.
    pub fn has_begun(&self) {
        self.begun.store(true, SeqCst);
    }

    /// # Safety
    /// `source` is a new one, and calls this kind of function.
    unsafe fn attach(&self, source: *mut GSource, call: GSourceFunc) {
        // SAFETY: the function stays for ever, and from here on the context keeps the source.
        unsafe {
            glib::ffi::g_source_set_callback(source, call, std::ptr::null_mut(), None);
            glib::ffi::g_source_attach(source, self.context.to_glib_none().0);
            glib::ffi::g_source_unref(source);
        }
    }
}

impl Drop for Lookout {
    /// Waits for the thread. If that just ends the program, this does not return.
    fn drop(&mut self) {
        self.alive.take();
        self.context.wakeup();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn look_out(
    context: &glib::MainContext,
    begun: &AtomicBool,
    ended: &Receiver<()>,
    finish: &dyn Fn(),
) {
    while !ALARM.get() {
        context.iteration(true);
        if ended.try_recv() == Err(TryRecvError::Disconnected) {
            return;
        }
    }
    let mut left = NOTICE_LIMIT;
    let mut noticed = false;
    // In steps, so that the time for which the process was stopped counts as one of them only.
    while !left.is_zero() {
        if ended.recv_timeout(STEP) != Err(RecvTimeoutError::Timeout) {
            return;
        }
        left -= STEP;
        if !noticed && begun.load(SeqCst) {
            noticed = true;
            left = END_LIMIT;
        }
    }
    tracing::warn!("the windows do not answer, so Farscreen ends without them");
    finish();
}

#[cfg(test)]
mod tests {
    use std::{io::Write, os::fd::AsRawFd, os::unix::net::UnixStream, time::Instant};

    use super::*;

    #[test]
    fn only_the_end_of_the_display_ends_the_program_and_only_without_the_shell() {
        let (finish, finished) = channel();
        let finish: Finish = Arc::new(move || finish.send(Instant::now()).unwrap());
        let start = || {
            let lookout = Lookout::start(finish.clone()).unwrap();
            let (ours, server) = UnixStream::pair().unwrap();
            lookout.watch(ours.as_raw_fd());
            (lookout, ours, server)
        };
        let past = NOTICE_LIMIT + Duration::from_millis(500);

        // The display goes on, and nobody reads what it says.
        let (lookout, _ours, mut server) = start();
        server.write_all(b"event").unwrap();
        assert!(finished.recv_timeout(past).is_err());
        // It ends, and the main loop does not turn.
        let ended = Instant::now();
        drop(server);
        let took = finished.recv_timeout(past).unwrap() - ended;
        assert!(took > NOTICE_LIMIT / 2, "{took:?}");
        drop(lookout);

        // The shell ends in time.
        let (lookout, _ours, server) = start();
        drop(server);
        thread::sleep(NOTICE_LIMIT / 2);
        lookout.has_begun();
        assert!(finished.recv_timeout(past).is_err());
        drop(lookout);

        // It begins, and does not come to its end.
        let (lookout, _ours, server) = start();
        lookout.has_begun();
        drop(server);
        assert!(finished.recv_timeout(END_LIMIT * 2).is_ok());
        drop(lookout);
        assert!(finished.try_recv().is_err());
    }
}
