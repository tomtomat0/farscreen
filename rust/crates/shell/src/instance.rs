//! One running copy per name: a second start asks the first one to show its panel.

use std::{
    thread::sleep,
    time::{Duration, Instant},
};

use windows::{
    Win32::{
        Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HWND},
        System::Threading::CreateMutexW,
        UI::WindowsAndMessaging::{
            AllowSetForegroundWindow, FindWindowW, GetWindowThreadProcessId, WM_APP,
        },
    },
    core::PCWSTR,
};

use crate::{
    error::Result,
    win::{post, wide},
};

/// Posted to the control window of the running copy.
pub(crate) const WM_SHOW_REQUEST: u32 = WM_APP + 3;

/// How long the first copy may take from its mutex to its window.
const FIRST_COPY_START: Duration = Duration::from_secs(5);

pub enum Instance {
    /// This is the only copy for as long as the guard lives.
    First(InstanceGuard),
    /// Another copy runs; `asked` tells whether it was asked to show its panel.
    Second { asked: bool },
}

pub struct InstanceGuard(HANDLE);

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        // SAFETY: the handle came from CreateMutexW and is closed once.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// `name` must match `ShellOptions::instance_name`. Use another one for development builds.
pub fn acquire_instance(name: &str) -> Result<Instance> {
    let mutex = wide(&format!(r"Local\{name}.instance"));
    // SAFETY: the name outlives the call, and GetLastError is read right after it.
    let (handle, exists) = unsafe {
        let handle = CreateMutexW(None, false, PCWSTR(mutex.as_ptr()))?;
        (handle, GetLastError() == ERROR_ALREADY_EXISTS)
    };
    let guard = InstanceGuard(handle);
    if !exists {
        return Ok(Instance::First(guard));
    }
    let deadline = Instant::now() + FIRST_COPY_START;
    let window = loop {
        match find_control_window(name) {
            None if Instant::now() < deadline => sleep(Duration::from_millis(50)),
            found => break found,
        }
    };
    if let Some(hwnd) = window {
        let mut pid = 0;
        // SAFETY: `pid` outlives the call. This copy was started by the user and may pass the right
        // to take the foreground on; without it the panel would open behind the active window.
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            let _ = AllowSetForegroundWindow(pid);
        }
        post(hwnd, WM_SHOW_REQUEST, 0, 0);
    }
    Ok(Instance::Second {
        asked: window.is_some(),
    })
}

pub(crate) fn control_class(name: &str) -> String {
    format!("{name}.control")
}

fn find_control_window(name: &str) -> Option<HWND> {
    let class = wide(&control_class(name));
    // SAFETY: the class name outlives the call.
    unsafe { FindWindowW(PCWSTR(class.as_ptr()), None) }.ok()
}
