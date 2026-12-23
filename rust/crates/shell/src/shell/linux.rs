//! The main loop, which is that of GTK. GTK itself starts with the first window.

use std::rc::Rc;

use gtk::glib;

use super::{CURRENT, Shell, ShellHandler, ShellOptions, current};
use crate::{
    error::{Result, ShellError},
    inner::{Inner, System},
};

impl Shell {
    /// Fails when there is no display to show anything on.
    pub fn new(options: ShellOptions, handler: impl ShellHandler) -> Result<Self> {
        if current().is_some() {
            return Err(ShellError::AlreadyRunning);
        }
        let system = System::new(&options)?;
        let inner = Rc::new(Inner::new(options, Box::new(handler), system));
        CURRENT.set(Some(inner.clone()));
        Ok(Self(inner))
    }

    /// Shows the tray icon and handles events until [`ShellHandle::quit`], a signal that asks the
    /// program to end, or the end of the session.
    pub fn run(self) -> Result<()> {
        self.0.start();
        // A quit that came first would not end a loop that has not started.
        if !self.0.ending.get() {
            self.0.system.main_loop().run();
        }
        Ok(())
    }
}

/// The right to run the main loop of GTK, which only one thread can have at a time. GTK never gives
/// it back once it has started.
pub(crate) struct MainThread(());

impl MainThread {
    pub fn enter() -> Result<Self> {
        // SAFETY: null is the default context.
        if unsafe { glib::ffi::g_main_context_acquire(std::ptr::null_mut()) } == glib::ffi::GFALSE {
            let why = "another thread of this program already does";
            return Err(ShellError::system("this thread cannot show windows", why));
        }
        Ok(Self(()))
    }
}

impl Drop for MainThread {
    fn drop(&mut self) {
        // SAFETY: see `enter`; it is the same thread, as nothing around this can be sent.
        unsafe { glib::ffi::g_main_context_release(std::ptr::null_mut()) };
    }
}
