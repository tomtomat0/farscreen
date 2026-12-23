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
//! `{"window": <HWND, or XID on Linux>}` when it is there and `{"pictures": n, "fps": n, "hadFocus": bool}` at the
//! end, which comes when stdin closes or the seconds are over, so it cannot outlive its test.

#[cfg_attr(windows, path = "window/windows.rs")]
#[cfg_attr(target_os = "linux", path = "window/linux.rs")]
mod system;
#[cfg_attr(windows, path = "../tone/windows.rs")]
#[cfg_attr(target_os = "linux", path = "../tone/linux.rs")]
mod tone;

use std::error::Error;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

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

    let mut window = system::Window::open(options.width, options.height)?;
    let rows = Rows::new(options.width);
    let start = Instant::now();
    let interval = Duration::from_secs_f64(1.0 / options.fps);
    let (mut next, mut count, mut had_focus) = (start, 0u32, false);
    while start.elapsed().as_secs_f64() < options.seconds && !ended.load(Ordering::Relaxed) {
        window.answer();
        if Instant::now() >= next {
            next = (next + interval).max(Instant::now() - interval);
            count += 1;
            paint(window.pixels(), &options, &rows, count as u16);
            window.show()?;
            if count == 1 {
                println!("{}", serde_json::json!({ "window": window.id() }));
            }
        }
        had_focus |= window.has_focus();
        window.wait();
    }
    let fps = f64::from(count) / start.elapsed().as_secs_f64();
    window.close()?;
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
