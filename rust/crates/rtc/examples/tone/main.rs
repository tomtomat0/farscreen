//! Plays a barely audible tone on the default device, to test the loopback.
//! `tone [hz] [seconds] [left|right|both] [amplitude, at most 0.001] [raw]`
//!
//! On Windows, `raw` skips the effects of the sound driver for this tone, which may amplify quiet sounds.

#[cfg_attr(windows, path = "windows.rs")]
#[cfg_attr(target_os = "linux", path = "linux.rs")]
mod system;

use anyhow::Result;

struct Tone {
    hz: f64,
    seconds: f64,
    side: String,
    amplitude: f32,
    #[cfg_attr(
        target_os = "linux",
        expect(dead_code, reason = "Linux has no such effects")
    )]
    raw: bool,
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let number = |i: usize, default: f64| args.get(i).map_or(Ok(default), |a| a.parse());
    system::play(&Tone {
        hz: number(0, 1000.0)?,
        seconds: number(1, 5.0)?,
        side: args.get(2).map_or("both", String::as_str).to_owned(),
        // Never louder: this may run while somebody is wearing headphones.
        amplitude: number(3, 0.001)?.clamp(0.0, 0.001) as f32,
        raw: args.get(4).is_some_and(|a| a == "raw"),
    })
}
