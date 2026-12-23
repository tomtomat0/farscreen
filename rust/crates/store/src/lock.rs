//! `<data>\lockfile`, the same file Electron holds open while it runs.
//!
//! Chromium opens it with write access, read sharing only and delete-on-close. This opens it
//! without any sharing, so neither program gets it while the other holds it (section 6). On Linux,
//! where no Electron version was released, the same file is locked with `flock`.

#[cfg(target_os = "linux")]
#[path = "lock/linux.rs"]
mod system;
#[cfg(windows)]
#[path = "lock/windows.rs"]
mod system;

use std::io;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

/// Name of the file inside the data folder.
pub const LOCK_FILE: &str = "lockfile";

const RETRY: Duration = Duration::from_millis(100);

/// Held for the whole life of the program; dropping it closes and deletes the file.
#[derive(Debug)]
pub struct LockFile {
    path: PathBuf,
    _held: system::Held,
}

impl LockFile {
    /// One try. Fails while another program (Electron or another copy) holds the file.
    pub fn try_acquire(data_dir: &Path) -> io::Result<Self> {
        system::make_folder(data_dir)?;
        let path = data_dir.join(LOCK_FILE);
        let held = system::hold(&path)?;
        Ok(Self { path, _held: held })
    }

    /// Tries again every 100 ms for up to `wait`, blocking the calling thread. Meant for the
    /// start, before the core runtime runs. Gives the last error when the time is up.
    pub fn acquire(data_dir: &Path, wait: Duration) -> io::Result<Self> {
        let end = Instant::now() + wait;
        loop {
            match Self::try_acquire(data_dir) {
                Ok(lock) => return Ok(lock),
                Err(error) if Instant::now() + RETRY > end => return Err(error),
                Err(error) => {
                    tracing::debug!("lock file is held: {error}");
                    thread::sleep(RETRY);
                }
            }
        }
    }

    /// The file that is held.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Lets go of the file, as the last step of the shutdown.
    pub fn release(self) {
        drop(self);
    }
}
