//! The tone of `window --tone` on Linux: 20 Hz at -60 dB, as on Windows, through `pacat` of
//! pulseaudio-utils.

use std::io::{ErrorKind, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};

const HZ: f64 = 20.0;
/// The most a test may play (ARCHITECTURE.md, section 9).
const AMPLITUDE: f64 = 0.001;
const RATE: u32 = 48_000;

/// Plays on the default device until `ended`. Changes no volume.
pub fn play(ended: &AtomicBool) -> Result<(), Box<dyn std::error::Error>> {
    let mut player = Command::new("pacat")
        .args(["--playback", "--raw", "--format=float32le", "--channels=2"])
        .arg(format!("--rate={RATE}"))
        .args(["--latency-msec=100", "--stream-name=Farscreen test tone"])
        .stdin(Stdio::piped())
        .spawn()?;
    let mut sound = player.stdin.take().ok_or("no pipe")?;
    let step = std::f64::consts::TAU * HZ / f64::from(RATE);
    let mut n = 0u64;
    let result = loop {
        if ended.load(Ordering::Relaxed) {
            break Ok(());
        }
        let block: Vec<u8> = (n..n + 960)
            .map(|n| ((step * n as f64).sin() * AMPLITUDE) as f32)
            .flat_map(|value| [value, value])
            .flat_map(f32::to_le_bytes)
            .collect();
        n += 960;
        // Waits while the player has enough.
        match sound.write_all(&block) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::BrokenPipe => break Err("pacat ended".into()),
            Err(error) => break Err(error.into()),
        }
    };
    let _ = player.kill();
    let _ = player.wait();
    result
}
