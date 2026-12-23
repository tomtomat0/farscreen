//! What record.rs asks of Linux.

use std::time::Duration;

use anyhow::Context;
use farscreen_video::CaptureTarget;

pub fn main_screen() -> anyhow::Result<CaptureTarget> {
    let mut all = farscreen_video::sources::sources().into_iter();
    let screen = all.find(|source| source.display.is_some());
    Ok(screen.context("there is no screen")?.target)
}

pub fn cpu_time() -> anyhow::Result<Duration> {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: writes one timespec.
    unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut now) };
    Ok(Duration::new(now.tv_sec as u64, now.tv_nsec as u32))
}

pub fn usage() -> anyhow::Result<String> {
    let status = std::fs::read_to_string("/proc/self/status")?;
    let field = |name: &str| {
        let line = status.lines().find_map(|line| line.strip_prefix(name));
        line.and_then(|line| line.split_whitespace().next()?.parse::<f64>().ok())
            .unwrap_or_default()
    };
    let descriptors = std::fs::read_dir("/proc/self/fd")?.count();
    Ok(format!(
        "resident {:.1} MB, of that private {:.1} MB, {descriptors} descriptors, {} threads",
        field("VmRSS:") / 1024.0,
        field("RssAnon:") / 1024.0,
        field("Threads:")
    ))
}
