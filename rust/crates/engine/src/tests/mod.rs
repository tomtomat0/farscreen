//! Tests of the whole engine. Those that need a screen, an encoder or a sound device are ignored
//! and run with `--ignored`.

mod client;
mod ffmpeg;
mod geometry;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
mod pause;
mod player;
#[cfg(target_os = "linux")]
mod portal;
mod real;
mod sources;
