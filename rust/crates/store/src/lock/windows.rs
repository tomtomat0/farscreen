//! Windows: a share mode of 0 keeps everybody else out, delete-on-close removes the file.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;

const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
/// Needed for delete-on-close.
const DELETE: u32 = 0x0001_0000;
const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;

/// The open file; closing it lets go and deletes it.
#[derive(Debug)]
pub(super) struct Held {
    _file: File,
}

pub(super) fn make_folder(data_dir: &Path) -> io::Result<()> {
    fs::create_dir_all(data_dir)
}

pub(super) fn hold(path: &Path) -> io::Result<Held> {
    let file = OpenOptions::new()
        .access_mode(GENERIC_READ | GENERIC_WRITE | DELETE)
        .create(true)
        .write(true)
        .share_mode(0)
        .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
        .open(path)?;
    Ok(Held { _file: file })
}
