//! A window with a known picture, for measuring capture without looking at anyone's screen. It
//! opens behind all others, does not take the focus, and prints its HWND.
//!
//! Top row: a 32-bit picture counter as black and white blocks (most significant first). Below:
//! eight colour bars, then moving noise and text-like lines.
//!
//! test_window [--size 1620x1080] [--seconds 10] [--fps 60] [--still-after S]
//!             [--resize-after S --resize WxH]

use std::time::{Duration, Instant};

use anyhow::{Context, bail};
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

/// White, yellow, cyan, green, magenta, red, blue, grey as 0xRRGGBB.
const BARS: [u32; 8] = [
    0xffffff, 0xffff00, 0x00ffff, 0x00ff00, 0xff00ff, 0xff0000, 0x0000ff, 0x808080,
];
const BLOCK: usize = 32;

fn main() -> anyhow::Result<()> {
    let mut size = (1620, 1080);
    let mut seconds = 10.0;
    let mut fps = 60.0;
    let mut still_after = f64::INFINITY;
    let mut resize_after = f64::INFINITY;
    let mut resize = size;
    let mut args = std::env::args().skip(1);
    while let Some(name) = args.next() {
        let value = args.next().context("every option takes a value")?;
        match name.as_str() {
            "--size" => size = parse_size(&value)?,
            "--seconds" => seconds = value.parse()?,
            "--fps" => fps = value.parse()?,
            "--still-after" => still_after = value.parse()?,
            "--resize-after" => resize_after = value.parse()?,
            "--resize" => resize = parse_size(&value)?,
            _ => bail!("unknown option {name}"),
        }
    }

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
    place(window, size)?;
    println!("{}", window.0 as isize);

    let start = Instant::now();
    let interval = Duration::from_secs_f64(1.0 / fps);
    let mut next = start;
    let mut count = 0u32;
    let mut pixels = Vec::new();
    while start.elapsed().as_secs_f64() < seconds {
        let mut message = MSG::default();
        while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
            unsafe { DispatchMessageW(&message) };
        }
        let elapsed = start.elapsed().as_secs_f64();
        if elapsed >= resize_after {
            resize_after = f64::INFINITY;
            size = resize;
            place(window, size)?;
            paint(window, size, count, &mut pixels);
        }
        if elapsed < still_after && Instant::now() >= next {
            next += interval;
            count += 1;
            paint(window, size, count, &mut pixels);
        }
        unsafe { DwmFlush() }?;
    }
    eprintln!("painted {count} pictures");
    unsafe { DestroyWindow(window) }?;
    Ok(())
}

fn parse_size(text: &str) -> anyhow::Result<(usize, usize)> {
    let (width, height) = text
        .split_once('x')
        .context("a size looks like 1620x1080")?;
    Ok((width.parse()?, height.parse()?))
}

fn place(window: HWND, size: (usize, usize)) -> anyhow::Result<()> {
    let flags = SWP_NOACTIVATE | SWP_NOMOVE | SWP_SHOWWINDOW;
    unsafe {
        SetWindowPos(
            window,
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

fn paint(window: HWND, (width, height): (usize, usize), count: u32, pixels: &mut Vec<u32>) {
    pixels.resize(width * height, 0);
    let mut noise = count.wrapping_mul(0x9e37_79b9) | 1;
    for (y, row) in pixels.chunks_exact_mut(width).enumerate() {
        if y < BLOCK {
            for (x, pixel) in row.iter_mut().enumerate() {
                let bit = x / BLOCK;
                let lit = bit < 32 && count >> (31 - bit) & 1 == 1;
                *pixel = if lit { 0xffffff } else { 0 };
            }
        } else if y < height / 3 {
            for (x, pixel) in row.iter_mut().enumerate() {
                *pixel = BARS[x * BARS.len() / width];
            }
        } else if y < height * 2 / 3 {
            // A noisy square that moves over a gradient.
            let left = count as usize * 8 % width;
            for (x, pixel) in row.iter_mut().enumerate() {
                *pixel = if x >= left && x < left + 200 {
                    noise ^= noise << 13;
                    noise ^= noise >> 17;
                    noise ^= noise << 5;
                    noise & 0xffffff
                } else {
                    (x * 255 / width * 0x010101) as u32
                };
            }
        } else {
            // Scrolling one-pixel detail, like text.
            let line = y + count as usize * 2;
            for (x, pixel) in row.iter_mut().enumerate() {
                let ink = line % 20 < 12 && (x / 3 * 7 + line / 20 * 13 + line % 12 * x) % 11 < 4;
                *pixel = if ink { 0x202020 } else { 0xf0f0f0 };
            }
        }
    }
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
        let dc = GetDC(Some(window));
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
        ReleaseDC(Some(window), dc);
    }
}
