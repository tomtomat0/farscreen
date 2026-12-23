//! Linux: `secret.key`, the 32 bytes themselves in a file that only its owner can read.
//!
//! There is no keyring behind it: whoever can read the user's files can read the key. It keeps
//! passwords out of a settings file that is copied or shown to somebody.

use super::{KEY_LEN, SealError};
use crate::private;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// Name of the file inside the data folder.
pub(super) const FILE: &str = crate::KEY_FILE;
pub(super) const NO_FILE: &str = "no secret.key";
pub(super) const NO_USABLE_KEY: &str = "secret.key has no usable key";

/// `Ok(None)` when there is no file. A file without a usable key is an error.
pub(super) fn read(path: &Path) -> Result<Option<Vec<u8>>, SealError> {
    let file = match File::open(path) {
        Ok(file) => file,
        // A link to nowhere is something of the user's, not a missing file.
        Err(error) if error.kind() == io::ErrorKind::NotFound && !path.is_symlink() => {
            return Ok(None);
        }
        Err(error) => return Err(error.into()),
    };
    let mut raw = Vec::with_capacity(KEY_LEN + 1);
    file.take(KEY_LEN as u64 + 1).read_to_end(&mut raw)?;
    if raw.len() != KEY_LEN {
        return Err(SealError::KeyFile("the key has the wrong length".into()));
    }
    private::close_to_others(path);
    Ok(Some(raw))
}

/// Puts a new file with the key in place, complete or not at all. `false` when somebody else made
/// one in the meantime, which is left as it is.
pub(super) fn create(path: &Path, raw: &[u8; KEY_LEN]) -> Result<bool, SealError> {
    let folder = path.parent().ok_or(SealError::NoKey("no folder"))?;
    private::make_folder(folder)?;
    let temp = temp_name(path)?;
    let linked = write_new(&temp, raw).and_then(|()| {
        // Unlike a rename, a link never replaces a file.
        fs::hard_link(&temp, path)
    });
    let _ = fs::remove_file(&temp);
    match linked {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => return Ok(false),
        // Some file systems have no links. Written in place, the file is still never replaced.
        Err(error) => {
            tracing::debug!("the key file could not be linked: {error}");
            match write_new(path, raw) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => return Ok(false),
                Err(error) => return Err(error.into()),
            }
        }
    }
    // The name must last as long as the secrets that are sealed with the key.
    if let Err(error) = File::open(folder).and_then(|folder| folder.sync_all()) {
        tracing::debug!("the data folder could not be synced: {error}");
    }
    Ok(true)
}

/// Writes a file that must not exist yet. Half written it would block secrets for good, so it is
/// removed again when writing fails.
fn write_new(path: &Path, raw: &[u8]) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(private::FILE_MODE)
        .open(path)?;
    let written = file.write_all(raw).and_then(|()| file.sync_all());
    drop(file);
    if written.is_err() {
        let _ = fs::remove_file(path);
    }
    written
}

/// A name of its own for every try, so that two never write the same file.
fn temp_name(path: &Path) -> Result<PathBuf, SealError> {
    let mut random = [0u8; 8];
    aws_lc_rs::rand::fill(&mut random).map_err(|_| SealError::NoKey("no random numbers"))?;
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".{:016x}.tmp", u64::from_ne_bytes(random)));
    Ok(PathBuf::from(name))
}

/// A secret without the `v10` prefix. No Linux version ever wrote one.
pub(super) fn open_unprefixed(_sealed: &[u8]) -> Result<Vec<u8>, SealError> {
    Err(SealError::Damaged)
}
