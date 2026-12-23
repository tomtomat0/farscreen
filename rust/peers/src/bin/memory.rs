//! `memory <pid>`: the memory of a process and everything it started, as one JSON line. "private
//! working set" is what Task Manager shows, and what ARCHITECTURE.md, section 10 limits. On Linux it
//! is the memory in RAM that a process has written to and shares with no other, and `proportional`
//! (Pss) also counts its share of the rest, such as libraries.
//!
//! Fails when the process is not there or a part cannot be read: a sum without it would pass any
//! limit.

#[cfg_attr(windows, path = "memory/windows.rs")]
#[cfg_attr(target_os = "linux", path = "memory/linux.rs")]
mod system;

use std::error::Error;

use serde_json::json;
use system::Process;

/// One of the list of all processes.
pub struct Entry {
    pub pid: u32,
    pub parent: u32,
    pub name: String,
}

/// In bytes.
pub struct Memory {
    pub private_working_set: u64,
    /// With what is swapped out or was never touched.
    pub private_bytes: u64,
    pub shared_commit: u64,
    pub working_set: u64,
    /// Linux only, where memory that several processes share counts for each in part.
    pub proportional: Option<u64>,
}

fn main() -> Result<(), Box<dyn Error>> {
    let root: u32 = std::env::args().nth(1).ok_or("memory <pid>")?.parse()?;
    let all = system::processes()?;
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
    let mb = |bytes: u64| (bytes as f64 / 104_857.6).round() / 10.0;
    let total = |of: fn(&Memory) -> u64| mb(tree.iter().map(|(_, _, m, _)| of(m)).sum());
    let list: Vec<_> = (tree.iter())
        .map(|(pid, name, m, handles)| {
            json!({
                "pid": pid,
                "name": name,
                "privateWorkingSet": mb(m.private_working_set),
                "privateBytes": mb(m.private_bytes),
                "handles": handles,
            })
        })
        .collect();
    let mut line = json!({
        "privateWorkingSet": total(|m| m.private_working_set),
        "privateBytes": total(|m| m.private_bytes),
        "sharedCommit": total(|m| m.shared_commit),
        "workingSet": total(|m| m.working_set),
        "handles": tree.iter().map(|(.., handles)| handles).sum::<u32>(),
        "processes": list,
    });
    if tree.iter().all(|(_, _, m, _)| m.proportional.is_some()) {
        line["proportional"] = total(|m| m.proportional.unwrap_or(0)).into();
    }
    println!("{line}");
    Ok(())
}
