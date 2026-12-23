//! The control window, the window procedure and the message loop.

use std::rc::Rc;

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

use super::{CURRENT, Shell, ShellHandler, ShellOptions, current};
use crate::{
    error::{Result, ShellError},
    inner::{Inner, System},
    instance::control_class,
    win::{instance, wide},
};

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
        let system = System::new(control, page_class, com);
        let inner = Rc::new(Inner::new(options, Box::new(handler), system));
        CURRENT.set(Some(inner.clone()));
        Ok(Self(inner))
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
