//! Files and folders that only their owner can read. Windows gives every user a data folder of
//! their own; on Linux the modes do it.

use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

pub(crate) const FILE_MODE: u32 = 0o600;
const FOLDER_MODE: u32 = 0o700;
/// Everything the group and others may do.
const FOR_OTHERS: u32 = 0o077;
/// Set on folders that everybody shares, like `/tmp`.
const STICKY: u32 = 0o1000;

/// Makes the folder and its missing parents for the owner only. One that exists is closed to
/// others.
pub(crate) fn make_folder(path: &Path) -> io::Result<()> {
    DirBuilder::new()
        .recursive(true)
        .mode(FOLDER_MODE)
        .create(path)?;
    close_to_others(path);
    Ok(())
}

/// Takes the rights of the group and of others away from something of ours that exists. What
/// belongs to somebody else or is shared by everybody stays as it is, and a failure (a file system
/// without modes) is only logged: the file is as usable as before.
pub(crate) fn close_to_others(path: &Path) {
    let Ok(meta) = fs::metadata(path) else {
        return;
    };
    let mode = meta.mode();
    if mode & FOR_OTHERS == 0 || mode & STICKY != 0 || !is_ours(&meta) {
        return;
    }
    let closed = Permissions::from_mode(mode & 0o7777 & !FOR_OTHERS);
    if let Err(error) = fs::set_permissions(path, closed) {
        tracing::warn!(
            "other users may be able to read {}: {error}",
            path.display()
        );
    }
}

/// Whether the file belongs to the user this program runs as.
fn is_ours(meta: &fs::Metadata) -> bool {
    fs::metadata("/proc/self").is_ok_and(|me| me.uid() == meta.uid())
}

/// An empty file for writing that only the owner can read, also when it was left behind with
/// other rights.
pub(crate) fn create_file(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(FILE_MODE)
        .open(path)?;
    if file.metadata()?.mode() & FOR_OTHERS != 0 {
        file.set_permissions(Permissions::from_mode(FILE_MODE))?;
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().mode() & 0o7777
    }

    #[test]
    fn folders_and_files_are_closed_to_others() {
        let root = std::env::temp_dir().join(format!("farscreen-private-{}", std::process::id()));
        let dir = root.join("a").join("b");
        make_folder(&dir).unwrap();
        assert_eq!((mode(&root), mode(&dir)), (0o700, 0o700));

        fs::set_permissions(&dir, Permissions::from_mode(0o755)).unwrap();
        make_folder(&dir).unwrap();
        assert_eq!(mode(&dir), 0o700, "an open one is closed");
        fs::set_permissions(&dir, Permissions::from_mode(0o1777)).unwrap();
        make_folder(&dir).unwrap();
        assert_eq!(mode(&dir), 0o1777, "a folder like /tmp is left alone");

        let file = dir.join("left.tmp");
        fs::write(&file, "old").unwrap();
        fs::set_permissions(&file, Permissions::from_mode(0o644)).unwrap();
        drop(create_file(&file).unwrap());
        assert_eq!((mode(&file), fs::read(&file).unwrap().len()), (0o600, 0));
        fs::remove_dir_all(&root).unwrap();
    }
}
