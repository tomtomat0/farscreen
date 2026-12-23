//! Sends the screen and the sound of this computer to the receiver page in a browser on this
//! computer, and prints one line of numbers per second.
//!
//! `farscreen-spike-e2e <dist/web> [--port 4821] [--window HWND] [--fps 30] [--kbps 8000]
//!  [--max 1920x1080] [--encoder software|NAME] [--seconds N] [--no-sound] [--lip-sync]
//!  [--slow-link]`
//!
//! `--slow-link` sends through a relay whose speed is set with GET /test/limit?kbps=3000.

#[cfg(windows)]
mod awake;
mod cast;
mod rate;
mod server;
mod slow_link;
mod usage;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use farscreen_video::{CaptureTarget, EncoderChoice, Stats, VideoParams};
use serde_json::json;

use crate::cast::{Cast, CastOptions, print};
use crate::server::Server;
use crate::usage::Meter;

struct Options {
    web: PathBuf,
    port: u16,
    seconds: Option<u64>,
    cast: CastOptions,
}

#[cfg(windows)]
fn primary() -> Result<CaptureTarget> {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTOPRIMARY, MonitorFromPoint};
    let monitor = unsafe { MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY) };
    Ok(CaptureTarget::Monitor(monitor.0 as isize))
}

/// On Wayland what the desktop's dialog gives.
#[cfg(target_os = "linux")]
fn primary() -> Result<CaptureTarget> {
    let sources = farscreen_video::sources::sources();
    let primary = (sources.iter()).find(|s| s.display.as_ref().is_some_and(|d| d.primary));
    let source = primary.or(sources.first());
    Ok(source.context("no screen to capture")?.target)
}

fn options() -> Result<Options> {
    let mut args = std::env::args().skip(1);
    let web = args.next().context("where is dist/web? see main.rs")?;
    let mut options = Options {
        web: web.into(),
        port: 4821,
        seconds: None,
        cast: CastOptions {
            source: primary()?,
            video: VideoParams {
                max_width: 1920,
                max_height: 1080,
                fps: 30,
                bitrate_kbps: 8000,
                underscan_percent: 0.0,
            },
            encoder: EncoderChoice::Auto,
            sound: true,
            lip_sync: false,
            slow_link: false,
        },
    };
    let cast = &mut options.cast;
    while let Some(name) = args.next() {
        let mut value = || args.next().with_context(|| format!("{name} takes a value"));
        match name.as_str() {
            "--port" => options.port = value()?.parse()?,
            "--window" => cast.source = CaptureTarget::Window(value()?.trim().parse()?),
            "--fps" => cast.video.fps = value()?.parse()?,
            "--kbps" => cast.video.bitrate_kbps = value()?.parse()?,
            "--max" => {
                let value = value()?;
                let (width, height) = value.split_once('x').context("looks like 1920x1080")?;
                cast.video.max_width = width.parse()?;
                cast.video.max_height = height.parse()?;
            }
            "--encoder" => {
                cast.encoder = match value()? {
                    name if name == "software" => EncoderChoice::Software,
                    name => EncoderChoice::Named(name),
                }
            }
            "--seconds" => options.seconds = Some(value()?.parse()?),
            "--no-sound" => cast.sound = false,
            "--lip-sync" => cast.lip_sync = true,
            "--slow-link" => cast.slow_link = true,
            _ => bail!("unknown option {name}"),
        }
    }
    Ok(options)
}

/// Prints the numbers of every second, for ever.
async fn watch(cast: Arc<Cast>) -> Result<()> {
    let mut meter = Meter::default();
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let mut last = Stats::default();
    for second in 0u64.. {
        tick.tick().await;
        let usage = meter.read()?;
        // A new pipeline counts from zero again.
        let now = cast.video_stats().unwrap_or_default();
        let since = |now: u64, last: u64| now.checked_sub(last).unwrap_or(now);
        let round = |value: f64| (value * 10.0).round() / 10.0;
        print(json!({
            "s": second,
            "cpu": round(usage.cpu),
            "cpuSeconds": usage.cpu_seconds,
            "privateMb": round(usage.private_working_set_mb),
            "commitMb": round(usage.commit_mb),
            "handles": usage.handles,
            "frames": since(now.frames, last.frames),
            "repeated": since(now.repeated, last.repeated),
            "keys": since(now.key_frames, last.key_frames),
            "delayed": since(now.delayed, last.delayed),
            "kbps": since(now.bytes, last.bytes) * 8 / 1000,
            "rtc": cast.report(),
        }));
        last = now;
    }
    Ok(())
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> Result<()> {
    let filter = std::env::var("RUST_LOG").unwrap_or_else(|_| "info".into());
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();
    let options = options()?;
    let cast = Cast::new(options.cast)?;
    let server = Arc::new(Server {
        web: options.web,
        cast: cast.clone(),
    });
    let end = async {
        match options.seconds {
            Some(seconds) => tokio::time::sleep(Duration::from_secs(seconds)).await,
            None => std::future::pending().await,
        }
    };
    let result = tokio::select! {
        result = server.run(options.port) => result,
        result = watch(cast.clone()) => result,
        () = end => Ok(()),
    };
    // Closing the encoder blocks for a moment.
    tokio::task::spawn_blocking(move || cast.close()).await?;
    result
}
