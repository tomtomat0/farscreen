//! Measures the sound capture. Nothing is stored or played.
//! `loopback [programs|device] [seconds] [sample rate] [block frames] [tone hz] [reopen every n seconds]`

use std::f64::consts::TAU;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use farscreen_rtc::audio::{PcmBlock, PcmSource, PcmSpec, SoundSource, SystemAudio};
use parking_lot::Mutex;

struct Measured {
    blocks: u64,
    frames: u64,
    silent_blocks: u64,
    wrong_index: u64,
    /// Delivered sound minus elapsed time, in seconds.
    lowest: f64,
    highest: f64,
    last: f64,
    peak: [f32; 2],
    /// The last second, one list per side.
    recent: [Vec<f32>; 2],
}

/// Amplitude of one frequency, with a Hann window.
fn amplitude(samples: &[f32], rate: f64, hz: f64) -> f64 {
    let n = samples.len() as f64;
    let (mut s, mut c) = (0.0, 0.0);
    for (i, x) in samples.iter().enumerate() {
        let window = 0.5 - 0.5 * (TAU * i as f64 / n).cos();
        let (sin, cos) = (TAU * hz * i as f64 / rate).sin_cos();
        s += f64::from(*x) * window * sin;
        c += f64::from(*x) * window * cos;
    }
    s.hypot(c) * 4.0 / n
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter("farscreen_rtc=debug")
        .init();
    let source = match std::env::args().nth(1).as_deref() {
        None | Some("programs") => SoundSource::Programs,
        Some("device") => SoundSource::Device,
        Some(other) => bail!("{other} is neither programs nor device"),
    };
    let args: Vec<f64> = std::env::args()
        .skip(2)
        .map(|a| a.parse())
        .collect::<Result<_, _>>()?;
    let arg = |i: usize, default: f64| args.get(i).copied().unwrap_or(default);
    let (seconds, rate, block) = (arg(0, 10.0), arg(1, 48000.0), arg(2, 960.0));
    let (tone, reopen) = (arg(3, 1000.0), arg(4, 0.0));
    let measured = Arc::new(Mutex::new(Measured {
        blocks: 0,
        frames: 0,
        silent_blocks: 0,
        wrong_index: 0,
        lowest: f64::MAX,
        highest: f64::MIN,
        last: 0.0,
        peak: [0.0; 2],
        recent: Default::default(),
    }));
    let audio = SystemAudio::new(source, None)?;
    let spec = PcmSpec {
        sample_rate: rate as u32,
        block_frames: block as usize,
        mute_local: false,
    };
    let shared = measured.clone();
    let start = Instant::now();
    let sink = move |b: PcmBlock<'_>| {
        let elapsed = start.elapsed().as_secs_f64();
        let mut m = shared.lock();
        m.wrong_index += u64::from(b.frame_index != m.frames);
        m.blocks += 1;
        m.frames += b.frames as u64;
        m.silent_blocks += u64::from(b.silent);
        m.last = m.frames as f64 / rate - elapsed;
        m.lowest = m.lowest.min(m.last);
        m.highest = m.highest.max(m.last);
        for side in 0..2 {
            let samples = b.samples.iter().skip(side).step_by(2).copied();
            m.peak[side] = samples
                .clone()
                .fold(m.peak[side], |peak, s| peak.max(s.abs()));
            m.recent[side].extend(samples);
            let surplus = m.recent[side].len().saturating_sub(rate as usize);
            m.recent[side].drain(..surplus);
        }
    };
    let subscription = audio.subscribe(spec, Box::new(sink))?;
    println!("format: {:?}", audio.wait_ready(Duration::from_secs(3)));
    let end = start + Duration::from_secs_f64(seconds);
    while Instant::now() < end {
        let step = if reopen > 0.0 { reopen } else { seconds };
        std::thread::sleep(
            Duration::from_secs_f64(step).min(end.saturating_duration_since(Instant::now())),
        );
        if reopen > 0.0 && Instant::now() < end {
            audio.reopen();
        }
    }
    let health = subscription.health();
    drop(subscription);
    drop(audio);
    let m = measured.lock();
    let ms = |s: f64| s * 1000.0;
    println!(
        "{} blocks, {} frames = {:.3} s in {seconds} s",
        m.blocks,
        m.frames,
        m.frames as f64 / rate
    );
    println!(
        "delivered minus elapsed: {:.2} to {:.2} ms, at the end {:.2} ms",
        ms(m.lowest),
        ms(m.highest),
        ms(m.last)
    );
    println!(
        "wrong frame indexes: {}, silent blocks: {}",
        m.wrong_index, m.silent_blocks
    );
    println!("{health:?}");
    for (side, recent) in ["left", "right"].iter().zip(&m.recent) {
        let rms = (recent.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>() / recent.len() as f64)
            .sqrt();
        let peak = recent.iter().fold(0f32, |peak, s| peak.max(s.abs()));
        println!(
            "{side}, last second: peak {peak:.1e}, rms {rms:.1e}, {tone} Hz at {:.1e}",
            amplitude(recent, rate, tone)
        );
        let mut all: Vec<_> = (2..1500)
            .map(|i| f64::from(i) * 10.0)
            .map(|hz| (hz, amplitude(recent, rate, hz)))
            .collect();
        all.sort_by(|a, b| b.1.total_cmp(&a.1));
        let all: Vec<_> = all
            .iter()
            .take(8)
            .map(|(hz, a)| format!("{hz} Hz {a:.1e}"))
            .collect();
        println!("  loudest from 20 to 15000 Hz: {}", all.join(", "));
    }
    Ok(())
}
