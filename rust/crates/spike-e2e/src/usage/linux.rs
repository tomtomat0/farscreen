//! As `/proc` counts it.

use std::fs::{read_dir, read_to_string};
use std::time::Instant;

use anyhow::{Context, Result};

use super::Usage;

/// Steps per second of the times in `/proc`, the same on every x86_64 computer.
const STEPS: f64 = 100.0;

#[derive(Default)]
pub struct Meter {
    /// Processor time in seconds, and when that was.
    last: Option<(f64, Instant)>,
}

impl Meter {
    pub fn read(&mut self) -> Result<Usage> {
        let stat = read_to_string("/proc/self/stat")?;
        // The name in brackets may contain anything. Of what follows, 11 and 12 are the times.
        let (_, rest) = stat.rsplit_once(')').context("no name in stat")?;
        let times = rest.split_whitespace().skip(11).take(2);
        let steps: f64 = times.filter_map(|n| n.parse::<f64>().ok()).sum();
        let cpu_seconds = steps / STEPS;
        let now = Instant::now();
        let last = self.last.replace((cpu_seconds, now));
        let cpu = last.map_or(0.0, |(used, at)| {
            (cpu_seconds - used) * 100.0 / now.duration_since(at).as_secs_f64().max(0.001)
        });
        let memory = read_to_string("/proc/self/smaps_rollup")?;
        let mb = |name: &str| -> f64 {
            let lines = memory.lines().filter(|line| line.starts_with(name));
            let sizes =
                lines.filter_map(|line| line.split_whitespace().nth(1)?.parse::<f64>().ok());
            sizes.sum::<f64>() / 1024.0
        };
        let private = mb("Private_");
        Ok(Usage {
            cpu,
            cpu_seconds,
            private_working_set_mb: private,
            commit_mb: private + mb("Swap:"),
            handles: read_dir("/proc/self/fd")?.count() as u32,
        })
    }
}
