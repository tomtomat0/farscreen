//! What this process costs.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
pub use linux::Meter;
#[cfg(windows)]
pub use windows::Meter;

#[derive(Debug, Clone, Copy)]
pub struct Usage {
    /// Percent of one logical processor since the last call.
    pub cpu: f64,
    /// Processor time since the start. Windows counts it in steps of 16 ms and Linux in steps of
    /// 10 ms, so it is only good for long spans, but Task Manager shows the same.
    pub cpu_seconds: f64,
    pub private_working_set_mb: f64,
    /// Private memory including what is paged out.
    pub commit_mb: f64,
    pub handles: u32,
}
