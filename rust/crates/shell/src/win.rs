//! Small Win32 helpers shared by the other modules.

use std::{iter::once, mem::size_of};

use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, RECT, WPARAM},
        Graphics::Gdi::{
            GetMonitorInfoW, HMONITOR, MONITOR_DEFAULTTONULL, MONITOR_DEFAULTTOPRIMARY,
            MONITORINFO, MonitorFromPoint, MonitorFromRect,
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
            WindowsAndMessaging::{GetWindowRect, PostMessageW, WM_APP},
        },
    },
    core::PCWSTR,
};

use crate::placement::{Display, Rect};

/// Wakes the control window up when requests wait.
pub const WM_WAKE: u32 = WM_APP + 1;

pub fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(once(0)).collect()
}

pub fn instance() -> windows::core::Result<windows::Win32::Foundation::HINSTANCE> {
    // SAFETY: a null name asks for the running program itself.
    Ok(unsafe { GetModuleHandleW(PCWSTR::null())? }.into())
}

pub fn loword(v: usize) -> u32 {
    (v & 0xffff) as u32
}

pub fn from_win(r: RECT) -> Rect {
    Rect::new(r.left, r.top, r.right - r.left, r.bottom - r.top)
}

pub fn to_win(r: Rect) -> RECT {
    RECT {
        left: r.x,
        top: r.y,
        right: r.right(),
        bottom: r.bottom(),
    }
}

pub fn window_rect(hwnd: HWND) -> Option<Rect> {
    let mut r = RECT::default();
    // SAFETY: `r` outlives the call.
    unsafe { GetWindowRect(hwnd, &mut r) }
        .ok()
        .map(|()| from_win(r))
}

/// A display and its scale factor.
pub fn display_of(rect: Option<Rect>) -> Option<(Display, f64)> {
    // SAFETY: plain queries with valid pointers.
    unsafe {
        let monitor = match rect {
            Some(r) => MonitorFromRect(&to_win(r), MONITOR_DEFAULTTOPRIMARY),
            None => MonitorFromPoint(Default::default(), MONITOR_DEFAULTTOPRIMARY),
        };
        describe(monitor)
    }
}

/// True when the point is on the work area of some display.
pub fn on_some_display(point: (i32, i32)) -> bool {
    let r = RECT {
        left: point.0,
        top: point.1,
        right: point.0 + 1,
        bottom: point.1 + 1,
    };
    // SAFETY: as above; the result is null when no display contains the point.
    let monitor = unsafe { MonitorFromRect(&r, MONITOR_DEFAULTTONULL) };
    !monitor.is_invalid() && describe(monitor).is_some_and(|(d, _)| d.work_area.contains(point))
}

fn describe(monitor: HMONITOR) -> Option<(Display, f64)> {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let (mut dpi, mut dpi_y) = (96, 96);
    // SAFETY: cbSize is set and every pointer outlives its call.
    unsafe {
        GetMonitorInfoW(monitor, &mut info).ok().ok()?;
        GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y).ok()?;
    }
    let display = Display {
        bounds: from_win(info.rcMonitor),
        work_area: from_win(info.rcWork),
    };
    Some((display, f64::from(dpi) / 96.0))
}

/// False when the window is gone or its queue is full.
pub fn post(hwnd: HWND, message: u32, wparam: usize, lparam: isize) -> bool {
    // SAFETY: no pointers are passed.
    unsafe { PostMessageW(Some(hwnd), message, WPARAM(wparam), LPARAM(lparam)) }.is_ok()
}
