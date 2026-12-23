//! The processes and their memory on Linux, from `/proc`.

use std::fs;
use std::io::{self, ErrorKind};

use super::{Entry, Memory};

pub fn processes() -> io::Result<Vec<Entry>> {
    let mut found = Vec::new();
    for folder in fs::read_dir("/proc")? {
        let Some(pid) = folder?.file_name().to_str().and_then(|n| n.parse().ok()) else {
            continue;
        };
        // It may have ended meanwhile.
        if let Some(stat) = if_there(Stat::read(pid))? {
            found.push(Entry {
                pid,
                parent: stat.parent,
                name: stat.name,
            });
        }
    }
    Ok(found)
}

/// `None` when the process has ended since the list was made.
fn if_there<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(e) if e.kind() == ErrorKind::NotFound || e.raw_os_error() == Some(libc::ESRCH) => {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// The parts of `/proc/<pid>/stat` that count here.
struct Stat {
    name: String,
    state: char,
    parent: u32,
    started: u64,
}

impl Stat {
    fn read(pid: u32) -> io::Result<Self> {
        let text = fs::read_to_string(format!("/proc/{pid}/stat"))?;
        // `pid (name) state parent ...`; the name may hold anything, brackets too.
        let parts = || {
            let (_, rest) = text.split_once('(')?;
            let (name, rest) = rest.rsplit_once(')')?;
            let fields: Vec<&str> = rest.split_whitespace().collect();
            Some(Self {
                name: name.to_owned(),
                state: fields.first()?.chars().next()?,
                parent: fields.get(1)?.parse().ok()?,
                started: fields.get(19)?.parse().ok()?,
            })
        };
        parts().ok_or_else(|| ErrorKind::InvalidData.into())
    }
}

pub struct Process {
    pid: u32,
    started: u64,
}

impl Process {
    pub fn open(pid: u32) -> io::Result<Option<Self>> {
        let stat = if_there(Stat::read(pid))?;
        // Of a process that ended and was not asked for its end yet only the name is left.
        let alive = stat.filter(|stat| !matches!(stat.state, 'Z' | 'X'));
        Ok(alive.map(|stat| Self {
            pid,
            started: stat.started,
        }))
    }

    pub fn started(&self) -> u64 {
        self.started
    }

    /// Open files, sockets and the like.
    pub fn handles(&self) -> io::Result<u32> {
        Ok(fs::read_dir(format!("/proc/{}/fd", self.pid))?.count() as u32)
    }

    pub fn memory(&self) -> io::Result<Memory> {
        let text = fs::read_to_string(format!("/proc/{}/smaps_rollup", self.pid))?;
        let of = |name: &str| {
            let line = text.lines().find_map(|line| line.strip_prefix(name));
            let kb = line.and_then(|rest| rest.trim_start_matches(':').split_whitespace().next());
            let kb = kb.and_then(|kb| kb.parse::<u64>().ok());
            kb.map(|kb| kb * 1024)
                .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, format!("no {name}")))
        };
        // Clean pages are those of the program and its libraries. Nobody else may have them mapped
        // now, but they are on the disk and cost nothing when memory runs short.
        let dirty = of("Private_Dirty")?;
        Ok(Memory {
            private_working_set: dirty,
            private_bytes: dirty + of("Private_Clean")? + of("Swap")?,
            shared_commit: 0,
            working_set: of("Rss")?,
            proportional: Some(of("Pss")?),
        })
    }
}
