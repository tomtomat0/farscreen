//! The screen test window: a moving picture that says which picture it is.
//!
//! The top strip (1/18 of the height) holds 32 black or white blocks, most significant bit first:
//! a 16-bit counter and then its complement, so a reader can tell a damaged strip from a good one
//! (`inspect.ts` reads it). Below are a gradient with a noisy square that moves over it and lines
//! that scroll like text, to give the encoder real work.
//!
//! `window [--size 1920x1080] [--fps 60] [--seconds 60] [--calm] [--tone]`
//!
//! `--tone` adds a 20 Hz tone that no ear notices (`tone.rs`).
//!
//! It never takes the focus, has no taskbar button and opens behind all other windows. Prints
//! `{"window": <HWND>}` when it is there and `{"pictures": n, "fps": n, "hadFocus": bool}` at the
//! end, which comes when stdin closes or the seconds are over, so it cannot outlive its test.

#[path = "../tone.rs"]
mod tone;

use std::error::Error;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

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

struct Options {
    width: usize,
    height: usize,
    fps: f64,
    seconds: f64,
    calm: bool,
    tone: bool,
}

fn options() -> Result<Options> {
    let mut options = Options {
        width: 1920,
        height: 1080,
        fps: 60.0,
        seconds: 60.0,
        calm: false,
        tone: false,
    };
    let mut args = std::env::args().skip(1);
    while let Some(name) = args.next() {
        let mut value = || args.next().ok_or(format!("{name} takes a value"));
        match name.as_str() {
            "--size" => {
                let value = value()?;
                let (width, height) = value.split_once('x').ok_or("looks like 1920x1080")?;
                options.width = width.parse()?;
                options.height = height.parse()?;
            }
            "--fps" => options.fps = value()?.parse()?,
            "--seconds" => options.seconds = value()?.parse()?,
            "--calm" => options.calm = true,
            "--tone" => options.tone = true,
            _ => return Err(format!("unknown option {name}").into()),
        }
    }
    Ok(options)
}

fn main() -> Result<()> {
    let options = options()?;
    let ended = Arc::new(AtomicBool::new(false));
    std::thread::spawn({
        let ended = ended.clone();
        move || {
            let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
            ended.store(true, Ordering::Relaxed);
        }
    });

    let sound = options.tone.then(|| {
        let ended = ended.clone();
        std::thread::spawn(move || {
            if let Err(error) = tone::play(&ended) {
                eprintln!("no tone: {error}");
            }
        })
    });

    let window = open(&options)?;
    let rows = Rows::new(options.width);
    let mut picture = Picture::new(options.width, options.height)?;
    let start = Instant::now();
    let interval = Duration::from_secs_f64(1.0 / options.fps);
    let (mut next, mut count, mut had_focus) = (start, 0u32, false);
    while start.elapsed().as_secs_f64() < options.seconds && !ended.load(Ordering::Relaxed) {
        let mut message = MSG::default();
        // SAFETY: plain message loop of the thread that owns the window.
        while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
            unsafe { DispatchMessageW(&message) };
        }
        if Instant::now() >= next {
            next = (next + interval).max(Instant::now() - interval);
            count += 1;
            paint(picture.pixels(), &options, &rows, count as u16);
            picture.show(window)?;
            if count == 1 {
                println!("{}", serde_json::json!({ "window": window.0 as isize }));
            }
        }
        // SAFETY: no arguments; an error (no composition) only means that we do not wait.
        unsafe {
            had_focus |= GetForegroundWindow() == window;
            if DwmFlush().is_err() {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
    let fps = f64::from(count) / start.elapsed().as_secs_f64();
    // SAFETY: our own window, on its thread.
    unsafe { DestroyWindow(window) }?;
    ended.store(true, Ordering::Relaxed);
    if let Some(sound) = sound {
        let _ = sound.join();
    }
    println!(
        "{}",
        serde_json::json!({ "pictures": count, "fps": fps.round(), "hadFocus": had_focus })
    );
    Ok(())
}

fn open(options: &Options) -> Result<HWND> {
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
        let (width, height) = (options.width as i32, options.height as i32);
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

/// Lines after which the text repeats.
const TEXT_LINES: usize = 660;

/// Rows made once: working them out for every picture takes too long for 60 a second.
struct Rows {
    gradient: Vec<u32>,
    text: Vec<u32>,
}

impl Rows {
    fn new(width: usize) -> Self {
        let ink = |line: usize, x: usize| {
            line % 20 < 12 && (x / 3 * 7 + line / 20 * 13 + line % 12 * x) % 11 < 4
        };
        let text = (0..TEXT_LINES * width)
            .map(|at| {
                if ink(at / width, at % width) {
                    0x202020
                } else {
                    0xf0f0f0
                }
            })
            .collect();
        let gradient = (0..width).map(|x| (x * 255 / width * 0x010101) as u32);
        Self {
            gradient: gradient.collect(),
            text,
        }
    }
}

fn paint(pixels: &mut [u32], options: &Options, rows: &Rows, count: u16) {
    let (width, height) = (options.width, options.height);
    let code = u32::from(count) << 16 | u32::from(!count);
    let mut noise = u32::from(count).wrapping_mul(0x9e37_79b9) | 1;
    let shift = usize::from(count);
    let left = shift * 8 % width;
    let square = left..(left + 200).min(width);
    for (y, row) in pixels.chunks_exact_mut(width).enumerate() {
        if y < height / 18 {
            for (x, pixel) in row.iter_mut().enumerate() {
                let lit = code >> (31 - x * 32 / width) & 1 == 1;
                *pixel = if lit { 0xffffff } else { 0 };
            }
        } else if y < height / 2 {
            row.copy_from_slice(&rows.gradient);
            for pixel in &mut row[square.clone()] {
                *pixel = if options.calm {
                    0x3060c0
                } else {
                    noise ^= noise << 13;
                    noise ^= noise >> 17;
                    noise ^= noise << 5;
                    noise & 0xffffff
                }
            }
        } else {
            let line = if options.calm { y } else { y + shift * 2 } % TEXT_LINES;
            row.copy_from_slice(&rows.text[line * width..][..width]);
        }
    }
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
