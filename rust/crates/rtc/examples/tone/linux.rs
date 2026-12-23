//! Through the sound server.

use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};
use libpulse_binding::context::{Context, FlagSet, State};
use libpulse_binding::mainloop::standard::Mainloop;
use libpulse_binding::sample::{Format, Spec};
use libpulse_binding::stream::{self, SeekMode, Stream};
use libpulse_binding::time::MicroSeconds;

use crate::Tone;

const RATE: u32 = 48_000;

pub fn play(tone: &Tone) -> Result<()> {
    let mut mainloop = Mainloop::new().context("no main loop")?;
    let mut context = Context::new(&mainloop, "Farscreen test tone").context("no context")?;
    context.connect(None, FlagSet::NOAUTOSPAWN, None)?;
    while context.get_state() != State::Ready {
        turn(&mut mainloop)?;
        if !context.get_state().is_good() {
            bail!("no sound server: {}", context.errno());
        }
    }
    let spec = Spec {
        format: Format::FLOAT32NE,
        channels: 2,
        rate: RATE,
    };
    let mut stream = Stream::new(&mut context, "Tone", &spec, None).context("no stream")?;
    stream.connect_playback(None, None, stream::FlagSet::NOFLAGS, None, None)?;
    while stream.get_state() != stream::State::Ready {
        turn(&mut mainloop)?;
        if !stream.get_state().is_good() {
            bail!("no output: {}", context.errno());
        }
    }
    let Tone {
        hz,
        side,
        amplitude,
        ..
    } = tone;
    let device = stream.get_device_name().unwrap_or_default();
    println!("{hz} Hz, {side}, amplitude {amplitude}, {RATE} Hz on {device}");
    let end = Instant::now() + Duration::from_secs_f64(tone.seconds);
    let mut n = 0u64;
    while Instant::now() < end {
        turn(&mut mainloop)?;
        if !stream.get_state().is_good() {
            bail!("the output went away: {}", context.errno());
        }
        let frames = stream.writable_size().unwrap_or(0) / 8;
        let data: Vec<u8> = (n..n + frames as u64)
            .flat_map(|n| {
                let value = (std::f64::consts::TAU * hz * n as f64 / f64::from(RATE)).sin() as f32;
                let value = |on: bool| if on { value * amplitude } else { 0.0 };
                [value(side != "right"), value(side != "left")]
            })
            .flat_map(f32::to_ne_bytes)
            .collect();
        n += frames as u64;
        if !data.is_empty() {
            stream.write_copy(&data, 0, SeekMode::Relative)?;
        }
    }
    Ok(())
}

/// Handles what comes from the server within 5 ms.
fn turn(mainloop: &mut Mainloop) -> Result<()> {
    (mainloop.prepare(Some(MicroSeconds(5000))))
        .and_then(|()| mainloop.poll())
        .and_then(|_| mainloop.dispatch())
        .map_err(|err| anyhow!("the sound server: {err}"))?;
    Ok(())
}
