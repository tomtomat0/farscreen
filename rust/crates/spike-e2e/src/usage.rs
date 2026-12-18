//! What this process costs, as Windows counts it.

use std::arch::x86_64::_rdtsc;

use windows::Win32::Foundation::FILETIME;
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX2};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetProcessHandleCount, GetProcessTimes,
};
use windows::Win32::System::WindowsProgramming::QueryProcessCycleTime;

#[derive(Debug, Clone, Copy)]
pub struct Usage {
    /// Percent of one logical processor since the last call.
    pub cpu: f64,
    /// Processor time since the start. Windows counts it in steps of 16 ms, so it is only good
    /// for long spans, but Task Manager shows the same.
    pub cpu_seconds: f64,
    pub private_working_set_mb: f64,
    /// Private memory including what is paged out.
    pub commit_mb: f64,
    pub handles: u32,
}

#[derive(Default)]
pub struct Meter {
    /// Cycles this process used, and the processor's clock at that moment.
    last: Option<(u64, u64)>,
}

impl Meter {
    pub fn read(&mut self) -> windows::core::Result<Usage> {
        let mut times = [FILETIME::default(); 4];
        let [created, exited, kernel, user] = &mut times;
        let mut memory = PROCESS_MEMORY_COUNTERS_EX2::default();
        let size = size_of_val(&memory) as u32;
        let (mut cycles, mut handles) = (0, 0);
        let clock = unsafe {
            let process = GetCurrentProcess();
            GetProcessTimes(process, created, exited, kernel, user)?;
            GetProcessMemoryInfo(process, (&raw mut memory).cast(), size)?;
            GetProcessHandleCount(process, &mut handles)?;
            QueryProcessCycleTime(process, &mut cycles)?;
            _rdtsc()
        };
        let last = self.last.replace((cycles, clock));
        let cpu = last.map_or(0.0, |(used, at)| {
            (cycles - used) as f64 * 100.0 / (clock - at).max(1) as f64
        });
        let ticks = |t: &FILETIME| u64::from(t.dwHighDateTime) << 32 | u64::from(t.dwLowDateTime);
        let mb = |bytes: usize| bytes as f64 / 1_048_576.0;
        Ok(Usage {
            cpu,
            cpu_seconds: (ticks(&times[2]) + ticks(&times[3])) as f64 / 1e7,
            private_working_set_mb: mb(memory.PrivateWorkingSetSize),
            commit_mb: mb(memory.PrivateUsage),
            handles,
        })
    }
}
