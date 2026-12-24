//! The connection to the display server, and what GTK needs to be told or asked about it.
//!
//! The connection is there from the start, long before GTK: it shows a missing display at once, it
//! carries the hotkeys on X11, and its end is the end of the session.

mod lookout;
mod startup;

use std::{
    env,
    ffi::{CStr, OsString, c_int, c_uint, c_ulong, c_void},
    os::{fd::AsRawFd, unix::net::UnixStream},
    path::PathBuf,
};

use gtk::{
    gdk,
    glib::{
        self,
        ffi::{gboolean, gpointer},
        translate::ToGlibPtr,
    },
    prelude::*,
};
use x11rb::{
    connection::Connection,
    protocol::{
        Event,
        xproto::{ConnectionExt, InputFocus},
    },
    rust_connection::RustConnection,
};

pub(crate) use self::lookout::{Finish, Lookout};
use crate::{
    desktop::APP_ID,
    error::{Result, ShellError},
    placement::{Display, Rect},
    shell::current,
};

const NONE: &str = "there is no display to show anything on";

pub(crate) enum Link {
    X11 {
        x: Box<RustConnection>,
        root: u32,
    },
    /// Nothing is ever said on it.
    Wayland(UnixStream),
}

fn set(name: &str) -> Option<OsString> {
    env::var_os(name).filter(|v| !v.is_empty())
}

fn wayland_socket() -> Option<PathBuf> {
    let name = match set("WAYLAND_DISPLAY") {
        Some(name) => Some(name),
        None => set("XDG_SESSION_TYPE")
            .filter(|kind| kind == "wayland")
            .map(|_| "wayland-0".into()),
    };
    // An absolute name replaces the folder.
    Some(PathBuf::from(set("XDG_RUNTIME_DIR").unwrap_or_default()).join(name?))
}

impl Link {
    pub fn connect() -> Result<Self> {
        if let Some(socket) = wayland_socket() {
            match UnixStream::connect(&socket) {
                Ok(stream) => return Ok(Self::Wayland(stream)),
                Err(e) if set("DISPLAY").is_none() => return Err(ShellError::system(NONE, e)),
                Err(e) => tracing::warn!(%e, "no Wayland display, trying X11"),
            }
        }
        if set("DISPLAY").is_none() {
            let why = "neither WAYLAND_DISPLAY nor DISPLAY is set";
            return Err(ShellError::system(NONE, why));
        }
        let (x, screen) = RustConnection::connect(None).map_err(|e| ShellError::system(NONE, e))?;
        let root = x.setup().roots[screen].root;
        Ok(Self::X11 {
            x: Box::new(x),
            root,
        })
    }

    pub fn fd(&self) -> c_int {
        match self {
            Self::X11 { x, .. } => x.stream().as_raw_fd(),
            Self::Wayland(stream) => stream.as_raw_fd(),
        }
    }

    /// Whether the X server sends keys to this window or to one inside it, apart from grabs.
    pub fn has_focus(&self, window: u32) -> bool {
        let Self::X11 { x, .. } = self else {
            return false;
        };
        let focus = x
            .get_input_focus()
            .ok()
            .and_then(|asked| asked.reply().ok());
        let mut at = focus.map_or(0, |f| f.focus);
        // GTK has the focus in a window of its own, right inside.
        for _ in 0..4 {
            if at == window {
                return true;
            }
            if at <= u32::from(InputFocus::POINTER_ROOT) {
                return false; // nowhere
            }
            let tree = x.query_tree(at).ok().and_then(|asked| asked.reply().ok());
            at = tree.map_or(0, |t| t.parent);
        }
        false
    }

    /// The next thing that arrived, without waiting. An error means that the display is gone.
    pub fn next(&self) -> Result<Option<Event>, ()> {
        match self {
            Self::X11 { x, .. } => x.poll_for_event().map_err(|_| ()),
            // Only its end can arrive.
            Self::Wayland(_) => Err(()),
        }
    }
}

/// A source of the main loop, removed on drop.
pub(crate) struct Source(c_uint);

impl Drop for Source {
    fn drop(&mut self) {
        // SAFETY: ours, and callbacks that keep their source never remove it.
        unsafe { glib::ffi::g_source_remove(self.0) };
    }
}

// Of glib, which gtk links. The Rust bindings have them in a crate of their own.
unsafe extern "C" {
    fn g_unix_fd_add_full(
        priority: c_int,
        fd: c_int,
        condition: glib::ffi::GIOCondition,
        function: unsafe extern "C" fn(c_int, glib::ffi::GIOCondition, gpointer) -> gboolean,
        data: gpointer,
        notify: glib::ffi::GDestroyNotify,
    ) -> c_uint;
    fn g_unix_fd_source_new(
        fd: c_int,
        condition: glib::ffi::GIOCondition,
    ) -> *mut glib::ffi::GSource;
    fn g_unix_signal_source_new(signal: c_int) -> *mut glib::ffi::GSource;
    fn g_unix_signal_add_full(
        priority: c_int,
        signal: c_int,
        function: unsafe extern "C" fn(gpointer) -> gboolean,
        data: gpointer,
        notify: glib::ffi::GDestroyNotify,
    ) -> c_uint;
}

const KEEP: gboolean = glib::ffi::GTRUE;

/// Calls `readable` on this thread whenever `fd` has something, or has ended. The descriptor must
/// stay open as long as the source.
///
/// It takes turns with the events of GTK. What goes before them runs while GDK is still about to
/// read from the Wayland compositor. Asking for the focus waits there for an answer, which nobody
/// could read then.
pub(crate) fn watch_fd(fd: c_int, readable: fn()) -> Source {
    watch_fd_at(glib::ffi::G_PRIORITY_DEFAULT, fd, readable)
}

fn watch_fd_at(priority: c_int, fd: c_int, readable: fn()) -> Source {
    unsafe extern "C" fn call(_: c_int, _: glib::ffi::GIOCondition, data: gpointer) -> gboolean {
        // SAFETY: the function pointer from below.
        let act = unsafe { std::mem::transmute::<gpointer, fn()>(data) };
        act();
        KEEP
    }
    let when = glib::ffi::G_IO_IN | glib::ffi::G_IO_HUP | glib::ffi::G_IO_ERR;
    // SAFETY: a function pointer needs no freeing.
    Source(unsafe { g_unix_fd_add_full(priority, fd, when, call, readable as gpointer, None) })
}

/// Before the events of GTK, which ends the process when the display is gone. The end of its connection may
/// still be seen first, see [`hear_of_the_end`].
pub(crate) fn watch_display(link: &Link, readable: fn()) -> Source {
    watch_fd_at(glib::ffi::G_PRIORITY_HIGH, link.fd(), readable)
}

/// The signals that ask a program to end. One that was ignored when we started, as `nohup` does, stays
/// ignored.
fn ending_signals() -> impl Iterator<Item = c_int> {
    let ignored = |signal| {
        // SAFETY: only asks; `now` is plain data and outlives the call.
        unsafe {
            let mut now: libc::sigaction = std::mem::zeroed();
            libc::sigaction(signal, std::ptr::null(), &mut now) == 0
                && now.sa_sigaction == libc::SIG_IGN
        }
    };
    let all = [libc::SIGTERM, libc::SIGINT, libc::SIGHUP];
    all.into_iter().filter(move |signal| !ignored(*signal))
}

/// Handles them on this thread like any other event.
///
/// SIGTERM and SIGHUP never end the process by themselves any more, not even after the sources are
/// gone: at the end of a session a second one can come while the program still puts everything in
/// order.
pub(crate) fn watch_signals(asked: fn()) -> Vec<Source> {
    unsafe extern "C" fn call(data: gpointer) -> gboolean {
        // SAFETY: the function pointer from below.
        let act = unsafe { std::mem::transmute::<gpointer, fn()>(data) };
        act();
        KEEP
    }
    static HELD: std::sync::Once = std::sync::Once::new();
    HELD.call_once(|| {
        for signal in ending_signals().filter(|signal| *signal != libc::SIGINT) {
            // SAFETY: glib puts the default back when the last source of a signal is gone. This one is
            // never attached and never freed.
            unsafe { g_unix_signal_source_new(signal) };
        }
    });
    ending_signals()
        // SAFETY: a function pointer needs no freeing.
        .map(|signal| {
            Source(unsafe {
                g_unix_signal_add_full(
                    glib::ffi::G_PRIORITY_DEFAULT,
                    signal,
                    call,
                    asked as gpointer,
                    None,
                )
            })
        })
        .collect()
}

/// Starts GTK, once for the whole run and only on this thread.
pub(crate) fn start_gtk() -> Result<()> {
    if gtk::is_initialized_main_thread() {
        return Ok(());
    }
    if gtk::is_initialized() {
        return Err(ShellError::system(
            "the windows could not start",
            "they already ran on another thread",
        ));
    }
    // Windows then belong to our desktop file, and get its icon.
    glib::set_prgname(Some(APP_ID));
    // SAFETY: before GTK starts, on its thread. By itself GTK would change the way that numbers are
    // written in this whole process, and with it what ffmpeg and GStreamer read. Text input and the
    // messages of the system may follow the user.
    unsafe {
        gtk::ffi::gtk_disable_setlocale();
        libc::setlocale(libc::LC_CTYPE, c"".as_ptr());
        libc::setlocale(libc::LC_MESSAGES, c"".as_ptr());
    }
    gtk::init().map_err(|e| ShellError::system(NONE, e))?;
    gdk::set_program_class(APP_ID);
    survive_the_display();
    hear_of_the_end();
    Ok(())
}

/// A function of a library that is loaded already, where it exists: GTK can be built without X11 or
/// without Wayland, and the older ones lack some.
fn loaded(name: &CStr) -> Option<*mut c_void> {
    // SAFETY: the name ends with zero.
    let found = unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) };
    Some(found).filter(|f| !f.is_null())
}

macro_rules! loaded {
    ($name:literal as $kind:ty) => {
        // SAFETY: the type is that of the header; see each use.
        loaded($name).map(|f| unsafe { std::mem::transmute::<*mut c_void, $kind>(f) })
    };
}

type XDisplay = *mut c_void;

/// Whether the windows of GTK are X11 windows, on X11 or through Xwayland.
pub(crate) fn is_x11() -> bool {
    gtk::is_initialized()
        && gdk::Display::default().is_some_and(|d| d.type_().name() == "GdkX11Display")
}

fn x_display() -> Option<XDisplay> {
    let display = gdk::Display::default().filter(|_| is_x11())?;
    let get = loaded!(
        c"gdk_x11_display_get_xdisplay"
            as unsafe extern "C" fn(*mut gdk::ffi::GdkDisplay) -> XDisplay
    )?;
    // SAFETY: an X11 display.
    Some(unsafe { get(display.to_glib_none().0) })
}

/// When the X server ends, Xlib ends the process, and GTK does the same. Everything must be saved
/// first, and the rest of the program should end in its own way.
fn survive_the_display() {
    unsafe extern "C" fn gone(_: XDisplay) -> c_int {
        if let Some(shell) = current() {
            shell.display_gone();
        }
        0
    }
    unsafe extern "C" fn stay(_: XDisplay, _: *mut c_void) {}
    type OnError = unsafe extern "C" fn(XDisplay) -> c_int;
    type OnExit = unsafe extern "C" fn(XDisplay, *mut c_void);
    let Some(display) = x_display() else { return };
    let set = loaded!(c"XSetIOErrorHandler" as unsafe extern "C" fn(OnError) -> *mut c_void);
    // Since libX11 1.7. Without it the process ends right after `gone`.
    let set_exit =
        loaded!(c"XSetIOErrorExitHandler" as unsafe extern "C" fn(XDisplay, OnExit, *mut c_void));
    // SAFETY: the types are those of Xlib.h, and both functions stay for ever.
    unsafe {
        if let Some(set) = set {
            set(gone);
        }
        if let Some(set) = set_exit {
            set(display, stay, std::ptr::null_mut());
        }
    }
}

/// When the Wayland compositor is gone, GDK writes a line about it and ends the process with `_exit`, in the
/// middle of the main loop and wherever else it notices. No function can be set for that, but the line goes
/// through us, and nothing goes on before we return.
fn hear_of_the_end() {
    unsafe extern "C" fn written(
        level: glib::ffi::GLogLevelFlags,
        fields: *const glib::ffi::GLogField,
        count: usize,
        data: gpointer,
    ) -> glib::ffi::GLogWriterOutput {
        // SAFETY: handed on as it came.
        let output = unsafe { glib::ffi::g_log_writer_default(level, fields, count, data) };
        if level & glib::ffi::G_LOG_LEVEL_MESSAGE != 0
            && gtk::is_initialized_main_thread()
            && compositor_is_gone()
            && let Some(shell) = current()
        {
            shell.cut_off();
        }
        output
    }
    if !is_x11() {
        // SAFETY: the function stays for ever. Nobody else sets one, and GTK starts only once.
        unsafe { glib::ffi::g_log_set_writer_func(Some(written), std::ptr::null_mut(), None) };
    }
}

type WlDisplay = *mut c_void;

fn wl_display() -> Option<WlDisplay> {
    let display = gdk::Display::default().filter(|_| !is_x11())?;
    let get = loaded!(
        c"gdk_wayland_display_get_wl_display"
            as unsafe extern "C" fn(*mut gdk::ffi::GdkDisplay) -> WlDisplay
    )?;
    // SAFETY: a Wayland display, as GTK has no other kind that runs with this function.
    Some(unsafe { get(display.to_glib_none().0) })
}

/// The connection of GDK, once GTK has started. It is never closed.
pub(crate) fn gdk_fd() -> Option<c_int> {
    let (display, get) = match x_display() {
        Some(x) => (x, loaded(c"XConnectionNumber")?),
        None => (wl_display()?, loaded(c"wl_display_get_fd")?),
    };
    // SAFETY: both take the display that they are for, and only return a number.
    unsafe {
        let get =
            std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut c_void) -> c_int>(get);
        Some(get(display))
    }
}

/// Whether the connection of GDK has ended, or is of no use any more.
fn compositor_is_gone() -> bool {
    let (Some(wayland), Some(fd), Some(error)) = (
        wl_display(),
        gdk_fd(),
        loaded!(c"wl_display_get_error" as unsafe extern "C" fn(WlDisplay) -> c_int),
    ) else {
        return false;
    };
    let mut end = libc::pollfd {
        fd,
        events: 0,
        revents: 0,
    };
    // SAFETY: the display of GDK. `poll` only looks, and does not wait.
    unsafe { error(wayland) != 0 || libc::poll(&mut end, 1, 0) > 0 }
}

/// The XID of a window. Wayland has no such number.
pub(crate) fn xid(window: &gtk::Window) -> Option<isize> {
    let window = window.window().filter(|_| is_x11())?;
    let get = loaded!(
        c"gdk_x11_window_get_xid" as unsafe extern "C" fn(*mut gdk::ffi::GdkWindow) -> c_ulong
    )?;
    // SAFETY: a window of an X11 display.
    Some(unsafe { get(window.to_glib_none().0) } as isize)
}

/// Whoever started a second copy shows a busy pointer until somebody says that this is done. On
/// Wayland using the token for a window says it too.
pub(crate) fn end_start(token: &str) {
    if is_x11() {
        if let Some(display) = gdk::Display::default() {
            display.notify_startup_complete(token);
        }
    } else if let Some(socket) = wayland_socket()
        && let Err(e) = startup::end(&socket, token)
    {
        tracing::debug!(%e, "the desktop was not told that the start has ended");
    }
}

/// Brings a window to the front. Desktops only allow that for something the user has just done: a
/// token proves it on Wayland, the present time is enough on X11.
pub(crate) fn raise(window: &gtk::Window, token: Option<String>) {
    let mut now = gdk::ffi::GDK_CURRENT_TIME as u32;
    if is_x11() {
        if let (Some(at), Some(get)) = (
            window.window(),
            loaded!(
                c"gdk_x11_get_server_time" as unsafe extern "C" fn(*mut gdk::ffi::GdkWindow) -> u32
            ),
        ) {
            // SAFETY: a window of an X11 display.
            now = unsafe { get(at.to_glib_none().0) };
        }
    } else if let (Some(token), Some(display), Some(set)) = (
        token,
        gdk::Display::default(),
        loaded!(
            c"gdk_wayland_display_set_startup_notification_id"
                as unsafe extern "C" fn(*mut gdk::ffi::GdkDisplay, *const std::ffi::c_char)
        ),
    ) {
        // SAFETY: a Wayland display, as GTK has no other kind that runs with this function; GDK
        // copies the text.
        unsafe { set(display.to_glib_none().0, token.to_glib_none().0) };
    }
    window.present_with_time(now);
}

fn rect(r: &gdk::Rectangle) -> Rect {
    Rect::new(r.x(), r.y(), r.width(), r.height())
}

/// The display with this point, else the main one. In the logical pixels of GTK, like all places
/// here. On Wayland nobody knows where a window is.
pub(crate) fn display_at(point: Option<(i32, i32)>) -> Option<Display> {
    let display = gdk::Display::default()?;
    let all = (0..display.n_monitors()).filter_map(|n| display.monitor(n));
    let found = point.and_then(|at| all.clone().find(|m| rect(&m.geometry()).contains(at)));
    let monitor = found
        .or_else(|| display.primary_monitor())
        .or_else(|| display.monitor(0))?;
    Some(Display {
        bounds: rect(&monitor.geometry()),
        work_area: rect(&monitor.workarea()),
    })
}

/// How many pixels of the X server one logical pixel is.
pub(crate) fn scale() -> i32 {
    gdk::Display::default()
        .and_then(|d| d.monitor(0))
        .map_or(1, |m| m.scale_factor())
        .max(1)
}

/// True when the point is on the work area of some display.
pub(crate) fn on_some_display(point: (i32, i32)) -> bool {
    display_at(Some(point)).is_some_and(|d| d.work_area.contains(point))
}

/// How much bigger the user wants text, on top of `scale`: most desktops set fractions of a scale
/// this way. The pages grow as a whole, and their windows with them.
pub(crate) fn zoom() -> f64 {
    let dpi = gtk::Settings::default().map_or(-1, |s| s.gtk_xft_dpi());
    match f64::from(dpi) / (96.0 * 1024.0) {
        zoom if (0.5..=4.0).contains(&zoom) => zoom,
        _ => 1.0,
    }
}
