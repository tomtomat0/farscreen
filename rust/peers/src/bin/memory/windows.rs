//! The processes and their memory on Windows.

use std::error::Error;
use std::mem::size_of;

use super::{Entry, Memory};
use windows::Win32::Foundation::{CloseHandle, ERROR_INVALID_PARAMETER, FILETIME, HANDLE};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::ProcessStatus::{
    GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX2,
};
use windows::Win32::System::Threading::{
    GetProcessHandleCount, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};

pub fn processes() -> Result<Vec<Entry>, Box<dyn Error>> {
    let mut found = Vec::new();
    // SAFETY: the entry has its size set and outlives the calls; the snapshot is closed once.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)?;
        let mut entry = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut more = Process32FirstW(snapshot, &mut entry);
        while more.is_ok() {
            let end = entry.szExeFile.iter().position(|c| *c == 0);
            let name = &entry.szExeFile[..end.unwrap_or(entry.szExeFile.len())];
            found.push(Entry {
                pid: entry.th32ProcessID,
                parent: entry.th32ParentProcessID,
                name: String::from_utf16_lossy(name),
            });
            more = Process32NextW(snapshot, &mut entry);
        }
        CloseHandle(snapshot)?;
    }
    Ok(found)
}

/// A process that can be asked; closed on drop.
pub struct Process(HANDLE);

impl Process {
    /// `None` when it has ended since the list was made.
    pub fn open(pid: u32) -> windows::core::Result<Option<Self>> {
        // SAFETY: plain call; the handle is closed in drop.
        match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
            Ok(handle) => Ok(Some(Self(handle))),
            Err(error) if error.code() == ERROR_INVALID_PARAMETER.to_hresult() => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub fn started(&self) -> u64 {
        let mut times = [FILETIME::default(); 4];
        let [created, exited, kernel, user] = &mut times;
        // SAFETY: all four outlive the call.
        let _ = unsafe { GetProcessTimes(self.0, created, exited, kernel, user) };
        u64::from(times[0].dwHighDateTime) << 32 | u64::from(times[0].dwLowDateTime)
    }

    pub fn handles(&self) -> windows::core::Result<u32> {
        let mut count = 0;
        // SAFETY: the count outlives the call.
        unsafe { GetProcessHandleCount(self.0, &mut count) }?;
        Ok(count)
    }

    pub fn memory(&self) -> windows::core::Result<Memory> {
        let mut counters = PROCESS_MEMORY_COUNTERS_EX2::default();
        let size = size_of::<PROCESS_MEMORY_COUNTERS_EX2>() as u32;
        let into = (&raw mut counters).cast::<PROCESS_MEMORY_COUNTERS>();
        // SAFETY: the size tells which of the structs is meant.
        unsafe { GetProcessMemoryInfo(self.0, into, size) }?;
        Ok(Memory {
            private_working_set: counters.PrivateWorkingSetSize as u64,
            private_bytes: counters.PrivateUsage as u64,
            shared_commit: counters.SharedCommitUsage,
            working_set: counters.WorkingSetSize as u64,
            proportional: None,
        })
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        // SAFETY: opened by us and closed once.
        let _ = unsafe { CloseHandle(self.0) };
    }
}
