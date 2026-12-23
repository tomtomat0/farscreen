//! Linux: `flock` on the open file. The kernel lets go of it when the file is closed, so also when
//! the program crashes or is killed.
//!
//! The holder removes the file before it lets go. Whoever opened the same file meanwhile then gets
//! a lock on a file without a name, which would not keep a third copy out. So a new holder checks
//! that the name still leads to its file, and otherwise starts again.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// How often the file may vanish between opening and locking it before this gives up.
const TRIES: u32 = 100;

/// The locked file. Dropping it removes the file and then lets go.
#[derive(Debug)]
pub(super) struct Held {
    file: File,
    path: PathBuf,
}

pub(super) fn make_folder(data_dir: &Path) -> io::Result<()> {
    crate::private::make_folder(data_dir)
}

/// `WouldBlock` when another copy holds the file; any other error comes from the file system.
pub(super) fn hold(path: &Path) -> io::Result<Held> {
    for _ in 0..TRIES {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(crate::private::FILE_MODE)
            .open(path)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(busy()),
            Err(TryLockError::Error(error)) => return Err(error),
        }
        if is_at(&file, path)? {
            return Ok(Held {
                file,
                path: path.to_owned(),
            });
        }
    }
    Err(busy())
}

fn busy() -> io::Error {
    io::Error::new(
        io::ErrorKind::WouldBlock,
        "another copy holds the lock file",
    )
}

/// Whether `path` leads to this open file.
fn is_at(file: &File, path: &Path) -> io::Result<bool> {
    let ours = file.metadata()?;
    match fs::symlink_metadata(path) {
        Ok(found) => Ok((found.dev(), found.ino()) == (ours.dev(), ours.ino())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        // While the lock is held nobody else removes the file or puts another one there. A file
        // that was replaced by hand is not ours to delete.
        if matches!(is_at(&self.file, &self.path), Ok(true)) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The race the check in [`hold`] is for: the file was opened, then its holder removed it.
    #[test]
    fn a_lock_on_a_removed_file_does_not_count() {
        let dir = std::env::temp_dir().join(format!("farscreen-lock-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("lockfile");
        let first = hold(&path).unwrap();
        let late = File::open(&path).unwrap();
        assert!(is_at(&late, &path).unwrap());
        drop(first);
        late.try_lock().unwrap();
        assert!(!is_at(&late, &path).unwrap(), "the name is gone");
        let next = hold(&path).unwrap();
        assert!(!is_at(&late, &path).unwrap(), "another file has the name");

        // Replaced by hand: the holder leaves the other file alone.
        fs::remove_file(&path).unwrap();
        fs::write(&path, "somebody else's").unwrap();
        drop(next);
        assert_eq!(fs::read_to_string(&path).unwrap(), "somebody else's");
        fs::remove_dir_all(&dir).unwrap();
    }
}
