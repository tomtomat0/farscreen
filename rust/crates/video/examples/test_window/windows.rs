//! The window of test_window.rs on Windows.

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, GetDC, ReleaseDC, SRCCOPY, StretchDIBits,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, HWND_BOTTOM, MSG, PM_REMOVE,
    PeekMessageW, RegisterClassW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_SHOWWINDOW, SetWindowPos,
    WNDCLASSW, WS_EX_NOACTIVATE, WS_POPUP,
};
use windows::core::w;

pub type Window = HWND;

pub fn id(window: &Window) -> isize {
    window.0 as isize
}

pub fn open(size: (usize, usize)) -> anyhow::Result<Window> {
    let window = unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)?;
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            lpszClassName: w!("FarscreenTestWindow"),
            ..Default::default()
        };
        RegisterClassW(&class);
        CreateWindowExW(
            WS_EX_NOACTIVATE,
            class.lpszClassName,
            w!("Farscreen test window"),
            WS_POPUP,
            100,
            100,
            size.0 as i32,
            size.1 as i32,
            None,
            None,
            Some(instance.into()),
            None,
        )?
    };
    place(&window, size)?;
    Ok(window)
}

pub fn answer(_: &Window) -> anyhow::Result<()> {
    let mut message = MSG::default();
    while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
        unsafe { DispatchMessageW(&message) };
    }
    Ok(())
}

pub fn wait_for_refresh() -> anyhow::Result<()> {
    unsafe { DwmFlush() }?;
    Ok(())
}

pub fn close(window: Window) -> anyhow::Result<()> {
    unsafe { DestroyWindow(window) }?;
    Ok(())
}

pub fn place(window: &Window, size: (usize, usize)) -> anyhow::Result<()> {
    let flags = SWP_NOACTIVATE | SWP_NOMOVE | SWP_SHOWWINDOW;
    unsafe {
        SetWindowPos(
            *window,
            Some(HWND_BOTTOM),
            0,
            0,
            size.0 as i32,
            size.1 as i32,
            flags,
        )?;
    }
    Ok(())
}

extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

pub fn show(
    window: &Window,
    (width, height): (usize, usize),
    pixels: &[u32],
) -> anyhow::Result<()> {
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width as i32,
            biHeight: -(height as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let (w, h) = (width as i32, height as i32);
    unsafe {
        let dc = GetDC(Some(*window));
        let source = Some(pixels.as_ptr().cast());
        StretchDIBits(
            dc,
            0,
            0,
            w,
            h,
            0,
            0,
            w,
            h,
            source,
            &info,
            DIB_RGB_COLORS,
            SRCCOPY,
        );
        ReleaseDC(Some(*window), dc);
    }
    Ok(())
}
