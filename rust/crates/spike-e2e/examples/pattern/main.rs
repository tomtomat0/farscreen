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
//!
//! For Windows only. On Linux, `test_window` of farscreen-video is a moving window.

#[cfg(windows)]
mod windows;

#[cfg(windows)]
fn main() -> anyhow::Result<()> {
    windows::main()
}

#[cfg(target_os = "linux")]
fn main() {
    eprintln!("pattern is for Windows only");
}
