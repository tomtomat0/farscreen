//! A moving test picture that says which picture it is, for measuring latency.
//!
//! The top strip holds 32 black or white blocks, most significant bit first: a 16-bit counter
//! and then its complement, so that a reader can tell a damaged strip from a good one. The rest
//! is a moving gradient, noise and text-like lines, to give the encoder real work. Prints the
//! HWND, and logs "counter drawn composed" for every picture, in milliseconds of the performance
//! counter: just before drawing, and after Windows put it on the screen.
//!
//! pattern <log.txt> [--size 1920x1080] [--strip 60] [--fps 60] [--seconds 10] [--top X,Y]
//!         [--calm yes]
//!
//! The window opens behind all others and never takes the focus. With --top it stays in front.
//! --calm leaves out the noise and the scrolling, which no encoder can press below a few Mbit/s.

use std::fmt::Write;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use farscreen_video::Timestamp;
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
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, HWND_BOTTOM, HWND_TOPMOST,
    MSG, PM_REMOVE, PeekMessageW, RegisterClassW, SWP_NOACTIVATE, SWP_SHOWWINDOW, SetWindowPos,
    ULW_OPAQUE, UpdateLayeredWindow, WINDOW_EX_STYLE, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::w;

struct Options {
    log: String,
    width: usize,
    height: usize,
    strip: usize,
    fps: f64,
    seconds: f64,
    top: Option<(i32, i32)>,
    calm: bool,
}

fn options() -> Result<Options> {
    let mut args = std::env::args().skip(1);
    let log = args.next().context("where to log? see pattern.rs")?;
    // A mistyped option must not become a file in the current folder.
    ensure!(log.ends_with(".txt"), "the log file must end in .txt");
    let mut options = Options {
        log,
        width: 1920,
        height: 1080,
        strip: 60,
        fps: 60.0,
        seconds: 10.0,
        top: None,
        calm: false,
    };
    while let Some(name) = args.next() {
        let value = args.next().context("every option takes a value")?;
        match name.as_str() {
            "--size" => {
                let (width, height) = value.split_once('x').context("looks like 1920x1080")?;
                options.width = width.parse()?;
                options.height = height.parse()?;
            }
            "--strip" => options.strip = value.parse()?,
            "--calm" => options.calm = value == "yes",
            "--fps" => options.fps = value.parse()?,
            "--seconds" => options.seconds = value.parse()?,
            "--top" => {
                let (x, y) = value.split_once(',').context("looks like 100,100")?;
                options.top = Some((x.parse()?, y.parse()?));
            }
            _ => bail!("unknown option {name}"),
        }
    }
    Ok(options)
}

fn main() -> Result<()> {
    let options = options()?;
    let window = open(&options)?;
    println!("{}", window.0 as isize);

    let start = Instant::now();
    let interval = Duration::from_secs_f64(1.0 / options.fps);
    let mut next = start;
    let mut count = 0u16;
    let mut picture = Picture::new(options.width, options.height)?;
    let mut log = String::new();
    while start.elapsed().as_secs_f64() < options.seconds {
        let mut message = MSG::default();
        while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
            unsafe { DispatchMessageW(&message) };
        }
        let mut drawn = None;
        if Instant::now() >= next {
            next += interval;
            count = count.wrapping_add(1);
            paint(picture.pixels(), &options, count);
            drawn = Some(Timestamp::now());
            picture.show(window)?;
        }
        unsafe { DwmFlush() }?;
        if let Some(drawn) = drawn {
            let ms = |time: Timestamp| time.0 as f64 / 10_000.0;
            let composed = ms(Timestamp::now());
            writeln!(log, "{count} {:.3} {composed:.3}", ms(drawn))?;
        }
    }
    unsafe { DestroyWindow(window) }?;
    std::fs::write(&options.log, log)?;
    Ok(())
}

fn open(options: &Options) -> Result<HWND> {
    let (x, y) = options.top.unwrap_or((100, 100));
    let (order, style) = match options.top {
        // Clicks go through to whatever is below.
        Some(_) => (HWND_TOPMOST, WS_EX_TOPMOST | WS_EX_TRANSPARENT),
        None => (HWND_BOTTOM, WINDOW_EX_STYLE::default()),
    };
    let (width, height) = (options.width as i32, options.height as i32);
    let flags = SWP_NOACTIVATE | SWP_SHOWWINDOW;
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)?;
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            lpszClassName: w!("FarscreenPattern"),
            ..Default::default()
        };
        RegisterClassW(&class);
        let window = CreateWindowExW(
            style | WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
            class.lpszClassName,
            w!("Farscreen test picture"),
            WS_POPUP,
            x,
            y,
            width,
            height,
            None,
            None,
            Some(instance.into()),
            None,
        )?;
        SetWindowPos(window, Some(order), x, y, width, height, flags)?;
        Ok(window)
    }
}

extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

fn paint(pixels: &mut [u32], options: &Options, count: u16) {
    let (width, height) = (options.width, options.height);
    let code = u32::from(count) << 16 | u32::from(!count);
    let mut noise = u32::from(count).wrapping_mul(0x9e37_79b9) | 1;
    let shift = usize::from(count);
    for (y, row) in pixels.chunks_exact_mut(width).enumerate() {
        if y < options.strip {
            for (x, pixel) in row.iter_mut().enumerate() {
                let lit = code >> (31 - x * 32 / width) & 1 == 1;
                *pixel = if lit { 0xffffff } else { 0 };
            }
        } else if y < height / 2 {
            // A noisy square that moves over a gradient.
            let left = shift * 8 % width;
            for (x, pixel) in row.iter_mut().enumerate() {
                *pixel = if x >= left && x < left + 200 {
                    if options.calm {
                        *pixel = 0x3060c0;
                        continue;
                    }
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
            let line = if options.calm { y } else { y + shift * 2 };
            for (x, pixel) in row.iter_mut().enumerate() {
                let ink = line % 20 < 12 && (x / 3 * 7 + line / 20 * 13 + line % 12 * x) % 11 < 4;
                *pixel = if ink { 0x202020 } else { 0xf0f0f0 };
            }
        }
    }
}

/// Pixels that appear in the window all at once. Drawing into it normally takes so long that
/// capture often sees half of a picture, which then counts as a picture of its own.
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
        // Both live until the program ends.
        let dc = unsafe {
            let dc = CreateCompatibleDC(None);
            let bitmap = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut pixels, None, 0)?;
            SelectObject(dc, bitmap.into());
            dc
        };
        ensure!(!pixels.is_null(), "no memory for the picture");
        let pixels = pixels.cast();
        Ok(Self { dc, size, pixels })
    }

    fn pixels(&mut self) -> &mut [u32] {
        let length = self.size.cx as usize * self.size.cy as usize;
        unsafe { std::slice::from_raw_parts_mut(self.pixels, length) }
    }

    fn show(&self, window: HWND) -> Result<()> {
        let (size, start) = (Some(&raw const self.size), POINT::default());
        let (dc, start) = (Some(self.dc), Some(&raw const start));
        let black = COLORREF(0);
        unsafe {
            UpdateLayeredWindow(window, None, None, size, dc, start, black, None, ULW_OPAQUE)?;
        }
        Ok(())
    }
}
