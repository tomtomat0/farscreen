//! `memory <pid>`: the memory of a process and everything it started, as one JSON line. "private
//! working set" is what Task Manager shows, and what ARCHITECTURE.md, section 10 limits.
//!
//! Fails when the process is not there or a part cannot be read: a sum without it would pass any
//! limit.

use std::error::Error;
use std::mem::size_of;

use serde_json::json;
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

struct Entry {
    pid: u32,
    parent: u32,
    name: String,
}

fn processes() -> Result<Vec<Entry>, Box<dyn Error>> {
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
struct Process(HANDLE);

impl Process {
    /// `None` when it has ended since the list was made.
    fn open(pid: u32) -> windows::core::Result<Option<Self>> {
        // SAFETY: plain call; the handle is closed in drop.
        match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
            Ok(handle) => Ok(Some(Self(handle))),
            Err(error) if error.code() == ERROR_INVALID_PARAMETER.to_hresult() => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn started(&self) -> u64 {
        let mut times = [FILETIME::default(); 4];
        let [created, exited, kernel, user] = &mut times;
        // SAFETY: all four outlive the call.
        let _ = unsafe { GetProcessTimes(self.0, created, exited, kernel, user) };
        u64::from(times[0].dwHighDateTime) << 32 | u64::from(times[0].dwLowDateTime)
    }

    fn handles(&self) -> windows::core::Result<u32> {
        let mut count = 0;
        // SAFETY: the count outlives the call.
        unsafe { GetProcessHandleCount(self.0, &mut count) }?;
        Ok(count)
    }

    fn memory(&self) -> windows::core::Result<PROCESS_MEMORY_COUNTERS_EX2> {
        let mut counters = PROCESS_MEMORY_COUNTERS_EX2::default();
        let size = size_of::<PROCESS_MEMORY_COUNTERS_EX2>() as u32;
        let into = (&raw mut counters).cast::<PROCESS_MEMORY_COUNTERS>();
        // SAFETY: the size tells which of the structs is meant.
        unsafe { GetProcessMemoryInfo(self.0, into, size) }?;
        Ok(counters)
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        // SAFETY: opened by us and closed once.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    let root: u32 = std::env::args().nth(1).ok_or("memory <pid>")?.parse()?;
    let all = processes()?;
    let mut tree = Vec::new();
    let mut waiting = vec![(root, 0)];
    while let Some((pid, parent_started)) = waiting.pop() {
        let children = || all.iter().filter(move |p| p.parent == pid && p.pid != pid);
        let Some(process) = Process::open(pid).map_err(|e| format!("process {pid}: {e}"))? else {
            waiting.extend(children().map(|p| (p.pid, parent_started)));
            continue;
        };
        let started = process.started();
        // Process ids are reused: a child is younger than its parent.
        if started < parent_started {
            continue;
        }
        let name = all.iter().find(|p| p.pid == pid).map(|p| p.name.clone());
        let memory = process.memory()?;
        tree.push((pid, name.unwrap_or_default(), memory, process.handles()?));
        waiting.extend(children().map(|p| (p.pid, started)));
    }
    if tree.first().is_none_or(|(pid, ..)| *pid != root) {
        return Err(format!("there is no process {root}").into());
    }
    let mb = |bytes: usize| (bytes as f64 / 104_857.6).round() / 10.0;
    let total = |of: fn(&PROCESS_MEMORY_COUNTERS_EX2) -> usize| {
        mb(tree.iter().map(|(_, _, m, _)| of(m)).sum::<usize>())
    };
    let list: Vec<_> = (tree.iter())
        .map(|(pid, name, m, handles)| {
            json!({
                "pid": pid,
                "name": name,
                "privateWorkingSet": mb(m.PrivateWorkingSetSize),
                "privateBytes": mb(m.PrivateUsage),
                "handles": handles,
            })
        })
        .collect();
    let line = json!({
        "privateWorkingSet": total(|m| m.PrivateWorkingSetSize),
        "privateBytes": total(|m| m.PrivateUsage),
        "sharedCommit": total(|m| m.SharedCommitUsage as usize),
        "workingSet": total(|m| m.WorkingSetSize),
        "handles": tree.iter().map(|(.., handles)| handles).sum::<u32>(),
        "processes": list,
    });
    println!("{line}");
    Ok(())
}
