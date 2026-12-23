//! The window of window.rs on Windows.

use std::error::Error;
use std::time::Duration;

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS,
    HDC, SelectObject,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetForegroundWindow,
    HWND_BOTTOM, MSG, PM_REMOVE, PeekMessageW, RegisterClassW, SWP_NOACTIVATE, SWP_SHOWWINDOW,
    SetWindowPos, ULW_OPAQUE, UpdateLayeredWindow, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::w;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

pub struct Window {
    window: HWND,
    picture: Picture,
}

impl Window {
    pub fn open(width: usize, height: usize) -> Result<Self> {
        let window = open(width as i32, height as i32)?;
        let picture = Picture::new(width, height)?;
        Ok(Self { window, picture })
    }

    pub fn id(&self) -> isize {
        self.window.0 as isize
    }

    pub fn answer(&self) {
        let mut message = MSG::default();
        // SAFETY: plain message loop of the thread that owns the window.
        while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
            unsafe { DispatchMessageW(&message) };
        }
    }

    pub fn pixels(&mut self) -> &mut [u32] {
        self.picture.pixels()
    }

    pub fn show(&self) -> Result<()> {
        self.picture.show(self.window)
    }

    pub fn has_focus(&self) -> bool {
        // SAFETY: only asks.
        unsafe { GetForegroundWindow() == self.window }
    }

    /// For the next refresh of the screen.
    pub fn wait(&self) {
        // SAFETY: no arguments; an error (no composition) only means that we do not wait.
        if unsafe { DwmFlush() }.is_err() {
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    pub fn close(self) -> Result<()> {
        // SAFETY: our own window, on its thread.
        unsafe { DestroyWindow(self.window) }?;
        Ok(())
    }
}

fn open(width: i32, height: i32) -> Result<HWND> {
    // SAFETY: the class and its procedure live as long as the program.
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)?;
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            lpszClassName: w!("FarscreenTestWindow"),
            ..Default::default()
        };
        RegisterClassW(&class);
        let window = CreateWindowExW(
            // TRANSPARENT: a click on it goes to whatever is below.
            WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT,
            class.lpszClassName,
            w!("Farscreen test picture"),
            WS_POPUP,
            0,
            0,
            width,
            height,
            None,
            None,
            Some(instance.into()),
            None,
        )?;
        let flags = SWP_NOACTIVATE | SWP_SHOWWINDOW;
        SetWindowPos(window, Some(HWND_BOTTOM), 0, 0, width, height, flags)?;
        Ok(window)
    }
}

extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: passes on what Windows gave us.
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

/// Pixels that appear in the window all at once: a capture never sees half of a picture.
struct Picture {
    dc: HDC,
    size: SIZE,
    pixels: *mut u32,
}

impl Picture {
    fn new(width: usize, height: usize) -> Result<Self> {
        let size = SIZE {
            cx: width as i32,
            cy: height as i32,
        };
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size.cx,
                biHeight: -size.cy, // top row first
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut pixels = std::ptr::null_mut();
        // SAFETY: both objects live until the program ends.
        let dc = unsafe {
            let dc = CreateCompatibleDC(None);
            let bitmap = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut pixels, None, 0)?;
            SelectObject(dc, bitmap.into());
            dc
        };
        if pixels.is_null() {
            return Err("no memory for the picture".into());
        }
        let pixels = pixels.cast();
        Ok(Self { dc, size, pixels })
    }

    fn pixels(&mut self) -> &mut [u32] {
        let length = self.size.cx as usize * self.size.cy as usize;
        // SAFETY: the bitmap has exactly this many pixels and lives as long as the program.
        unsafe { std::slice::from_raw_parts_mut(self.pixels, length) }
    }

    fn show(&self, window: HWND) -> Result<()> {
        let (size, start) = (Some(&raw const self.size), POINT::default());
        let (dc, start) = (Some(self.dc), Some(&raw const start));
        // SAFETY: the pointers outlive the call.
        unsafe {
            UpdateLayeredWindow(
                window,
                None,
                None,
                size,
                dc,
                start,
                COLORREF(0),
                None,
                ULW_OPAQUE,
            )?;
        }
        Ok(())
    }
}
