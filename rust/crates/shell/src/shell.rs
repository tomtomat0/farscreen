//! The public side of the shell thread: options, the app's callbacks and the message loop.

use std::{cell::RefCell, path::PathBuf, rc::Rc, sync::Arc, time::Duration};

use serde_json::Value;
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize},
        UI::{
            HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext},
            WindowsAndMessaging::{
                CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, IDC_ARROW,
                LoadCursorW, MSG, PM_REMOVE, PeekMessageW, RegisterClassExW, TranslateMessage,
                WM_QUIT, WNDCLASSEXW, WS_EX_TOOLWINDOW, WS_POPUP,
            },
        },
    },
    core::{PCWSTR, w},
};

use crate::{
    assets::Assets,
    error::{Result, ShellError},
    handle::{Reply, ShellHandle},
    inner::Inner,
    instance::control_class,
    state::TrayState,
    win::{instance, wide},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WindowKind {
    Panel = 0,
    Settings = 1,
}

/// Who issued a command, see `CommandOrigin` in src/shared/commands.ts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Origin {
    Panel,
    Settings,
    Tray,
}

impl From<WindowKind> for Origin {
    fn from(window: WindowKind) -> Self {
        match window {
            WindowKind::Panel => Self::Panel,
            WindowKind::Settings => Self::Settings,
        }
    }
}

#[derive(Debug)]
pub enum ShellEvent {
    /// Only comes when it changed. [`ShellHandle::panel_visible`] has the state.
    PanelVisible(bool),
    /// `remember` is false when the pin is for this run only.
    Pinned { pinned: bool, remember: bool },
    /// A window that was asked for shows its content. `cold` when its page had to be loaded first.
    Painted {
        window: WindowKind,
        after: Duration,
        cold: bool,
    },
    /// The last browser process ended, this long after its last page was closed.
    BrowserGone { after: Duration },
    /// The computer goes to sleep when this returns, at the latest after about two seconds. Captures
    /// and encoders must have stopped by then, or they spin when it wakes up.
    Suspend,
    /// It is awake again; always after a `Suspend`.
    Resume,
    /// The display went off or on. It can be off for hours without the computer going to sleep.
    DisplayOn(bool),
    /// A global hotkey was pressed, see [`ShellHandle::set_hotkeys`].
    Hotkey(u16),
    /// Mostly because another program uses the same keys.
    HotkeyRefused { id: u16, error: ShellError },
    /// Something did not work; the shell goes on.
    Problem(ShellError),
}

/// The app behind the shell. Every method runs on the shell thread and must not block. A panic in
/// one ends the program, as it cannot unwind through Windows.
pub trait ShellHandler: 'static {
    /// The whole `AppState` as JSON, for the pages.
    fn snapshot(&self) -> Arc<str>;

    /// The part the tray needs. Called after every change, also while no page is open: override it
    /// when building the whole snapshot is expensive.
    fn tray_state(&self) -> Result<TrayState> {
        Ok(TrayState::from_json(&self.snapshot())?)
    }

    /// `command` is a `Command` of src/shared/commands.ts, not yet checked.
    fn command(&self, origin: Origin, command: Value, reply: Reply);

    fn event(&self, event: ShellEvent);

    /// The program is about to be ended: by Windows, when the user signs out or shuts down, or by an
    /// installer that replaces it. Save everything before returning, within about three seconds. In
    /// the first case Windows ends the process as soon as this returns, or after five seconds, so
    /// code behind [`Shell::run`] may never run. In the second it does. Called at most once.
    fn end_session(&self);
}

pub struct ShellOptions {
    /// Names the window classes; the same name as in [`crate::acquire_instance`].
    pub instance_name: String,
    /// `assets/*.ico` and `ui/*`.
    pub assets: Box<dyn Assets>,
    /// Browser profile. Must not be shared with another program.
    pub data_folder: PathBuf,
    /// DevTools, context menu and reload keys in the pages.
    pub dev: bool,
    pub pinned: bool,
    /// How long a hidden panel keeps its page for a quick second look.
    pub linger: Duration,
    /// Switches for the browser processes.
    pub browser_switches: String,
    /// False for unattended runs, so that windows do not take the focus from the user.
    pub take_focus: bool,
}

impl ShellOptions {
    /// Drawing without the GPU takes about 40 MB less, and scrolling a small page costs no more
    /// processor time. The rest stops background traffic and features for foreign pages. Local
    /// network checks, not enforced for our thumbnails from 127.0.0.1 in runtime 159, would show a
    /// permission prompt.
    pub const BROWSER_SWITCHES: &str = "--disable-gpu \
        --disable-features=msSmartScreenProtection,msWebOOUI,msPdfOOUI,LocalNetworkAccessChecks \
        --disable-background-networking --disable-component-update --disable-sync --no-first-run";

    pub fn new(
        instance_name: impl Into<String>,
        assets: impl Assets,
        data_folder: impl Into<PathBuf>,
    ) -> Self {
        Self {
            instance_name: instance_name.into(),
            assets: Box::new(assets),
            data_folder: data_folder.into(),
            dev: false,
            pinned: false,
            linger: Duration::from_secs(60),
            browser_switches: Self::BROWSER_SWITCHES.into(),
            take_focus: true,
        }
    }
}

thread_local! {
    static CURRENT: RefCell<Option<Rc<Inner>>> = const { RefCell::new(None) };
}

/// The shell of this thread, for callbacks that Windows and WebView2 call without any context.
pub(crate) fn current() -> Option<Rc<Inner>> {
    // try_with: a window may get its last messages while the thread is already ending.
    CURRENT.try_with(|c| c.borrow().clone()).ok().flatten()
}

/// Lives on the thread that created it.
pub struct Shell(Rc<Inner>);

impl Shell {
    pub fn new(options: ShellOptions, handler: impl ShellHandler) -> Result<Self> {
        if current().is_some() {
            return Err(ShellError::AlreadyRunning);
        }
        let com = Apartment::enter()?;
        // SAFETY: a process-wide switch. It fails when a manifest already decided, which is fine.
        let _ =
            unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        let control_class = wide(&control_class(&options.instance_name));
        let page_class = wide(&format!("{}.window", options.instance_name));
        register_class(&control_class)?;
        register_class(&page_class)?;
        // A hidden top-level window: message-only windows get no broadcasts such as theme changes.
        // SAFETY: the class name outlives the call.
        let control = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW,
                PCWSTR(control_class.as_ptr()),
                w!("Farscreen"),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(instance()?),
                None,
            )?
        };
        let inner = Rc::new(Inner::new(
            options,
            Box::new(handler),
            control,
            page_class,
            com,
        ));
        CURRENT.set(Some(inner.clone()));
        Ok(Self(inner))
    }

    pub fn handle(&self) -> ShellHandle {
        self.0.handle.clone()
    }

    /// Shows the tray icon and handles messages until [`ShellHandle::quit`] or until another program
    /// closes the control window.
    pub fn run(self) -> Result<()> {
        self.0.start();
        let mut msg = MSG::default();
        // SAFETY: the usual message loop; `msg` outlives every call.
        unsafe {
            loop {
                match GetMessageW(&mut msg, None, 0, 0).0 {
                    0 => return Ok(()),
                    -1 => return Err(windows::core::Error::from_thread().into()),
                    _ => {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                        self.0.run_missed_requests();
                        if self.0.ending.get() {
                            // Left behind, it would end the next loop of this thread.
                            let _ = PeekMessageW(&mut msg, None, WM_QUIT, WM_QUIT, PM_REMOVE);
                            return Ok(());
                        }
                    }
                }
            }
        }
    }
}

impl Drop for Shell {
    fn drop(&mut self) {
        self.0.shut_down();
        let last = CURRENT.take();
        drop(last);
    }
}

/// COM on this thread, which WebView2 requires to be a single-threaded apartment.
pub(crate) struct Apartment;

impl Apartment {
    fn enter() -> Result<Self> {
        // SAFETY: paired with CoUninitialize in Drop on the same thread.
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.ok()?;
        Ok(Self)
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: see `enter`.
        unsafe { CoUninitialize() };
    }
}

fn register_class(name: &[u16]) -> Result<()> {
    // SAFETY: the name outlives the call. Registering twice (a second shell in one process) fails
    // harmlessly, and creating the window reports a real problem.
    unsafe {
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(window_proc),
            hInstance: instance()?,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: PCWSTR(name.as_ptr()),
            ..Default::default()
        };
        RegisterClassExW(&class);
    }
    Ok(())
}

extern "system" fn window_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let handled = current().and_then(|shell| shell.window_message(hwnd, msg, wparam, lparam));
    // SAFETY: passes the arguments of this call on.
    handled.unwrap_or_else(|| unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) })
}
