//! What record.rs asks of Windows.

use std::time::Duration;

use farscreen_video::CaptureTarget;
use windows::Win32::Foundation::{FILETIME, POINT};
use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTOPRIMARY, MonitorFromPoint};
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX2};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetProcessHandleCount, GetProcessTimes,
};

pub fn main_screen() -> anyhow::Result<CaptureTarget> {
    let monitor = unsafe { MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY) };
    Ok(CaptureTarget::Monitor(monitor.0 as isize))
}

pub fn cpu_time() -> anyhow::Result<Duration> {
    let mut times = [FILETIME::default(); 4];
    let [created, exited, kernel, user] = &mut times;
    unsafe { GetProcessTimes(GetCurrentProcess(), created, exited, kernel, user) }?;
    let ticks =
        |time: &FILETIME| u64::from(time.dwHighDateTime) << 32 | u64::from(time.dwLowDateTime);
    Ok(Duration::from_nanos(
        (ticks(&times[2]) + ticks(&times[3])) * 100,
    ))
}

pub fn usage() -> anyhow::Result<String> {
    let mut memory = PROCESS_MEMORY_COUNTERS_EX2::default();
    let size = size_of_val(&memory) as u32;
    let mut handles = 0;
    unsafe {
        GetProcessMemoryInfo(GetCurrentProcess(), (&raw mut memory).cast(), size)?;
        GetProcessHandleCount(GetCurrentProcess(), &mut handles)?;
    }
    let mb = |bytes: usize| bytes as f64 / 1048576.0;
    Ok(format!(
        "private working set {:.1} MB, private bytes {:.1} MB, {handles} handles",
        mb(memory.PrivateWorkingSetSize),
        mb(memory.PrivateUsage)
    ))
}
