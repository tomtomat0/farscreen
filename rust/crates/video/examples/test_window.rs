//! A window with a known picture, for measuring capture without looking at anyone's screen. It
//! opens behind all others, does not take the focus, and prints its HWND or XID.
//!
//! Top row: a 32-bit picture counter as black and white blocks (most significant first). Below:
//! eight colour bars, then moving noise and text-like lines.
//!
//! test_window [--size 1620x1080] [--seconds 10] [--fps 60] [--still-after S]
//!             [--resize-after S --resize WxH]

use std::time::{Duration, Instant};

use anyhow::{Context, bail};
#[cfg(target_os = "linux")]
#[path = "test_window/linux.rs"]
mod system;
#[cfg(windows)]
#[path = "test_window/windows.rs"]
mod system;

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

    let window = system::open(size)?;
    println!("{}", system::id(&window));

    let start = Instant::now();
    let interval = Duration::from_secs_f64(1.0 / fps);
    let mut next = start;
    let mut count = 0u32;
    let mut pixels = Vec::new();
    while start.elapsed().as_secs_f64() < seconds {
        system::answer(&window)?;
        let elapsed = start.elapsed().as_secs_f64();
        if elapsed >= resize_after {
            resize_after = f64::INFINITY;
            size = resize;
            system::place(&window, size)?;
            paint(&window, size, count, &mut pixels)?;
        }
        if elapsed < still_after && Instant::now() >= next {
            next += interval;
            count += 1;
            paint(&window, size, count, &mut pixels)?;
        }
        system::wait_for_refresh()?;
    }
    eprintln!("painted {count} pictures");
    system::close(window)
}

fn parse_size(text: &str) -> anyhow::Result<(usize, usize)> {
    let (width, height) = text
        .split_once('x')
        .context("a size looks like 1620x1080")?;
    Ok((width.parse()?, height.parse()?))
}

fn paint(
    window: &system::Window,
    (width, height): (usize, usize),
    count: u32,
    pixels: &mut Vec<u32>,
) -> anyhow::Result<()> {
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
    system::show(window, (width, height), pixels)
}
