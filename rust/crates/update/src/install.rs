//! The hand-over to the installer, after Farscreen's own orderly shutdown.

use crate::error::UpdateError;
use crate::github::{Downloaded, measure};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};

/// `FILE_SHARE_READ`: others may read and run the file, nobody may write, rename or delete it.
const SHARE_READ: u32 = 0x1;
const DETACHED_PROCESS: u32 = 0x8;
const CREATE_NEW_PROCESS_GROUP: u32 = 0x200;
const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;

/// Starts a program and does not wait for it. A fake records the arguments in tests, so no test
/// ever starts an installer.
pub trait Launcher {
    /// Starts `program` with `args`; returns once it runs.
    fn start(&self, program: &Path, args: &[&str]) -> io::Result<()>;
}

/// Starts the installer detached, without a console and with no handle of ours, so it outlives
/// Farscreen (it ends Farscreen's processes about 1.3 s after it starts, 7.1).
pub struct SystemLauncher;

impl Launcher for SystemLauncher {
    fn start(&self, program: &Path, args: &[&str]) -> io::Result<()> {
        let spawn = |flags: u32| {
            Command::new(program)
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(flags)
                .spawn()
        };
        let flags = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
        // Out of any job of ours, so ending us does not end it. A job that forbids that refuses
        // the flag, and then the installer starts inside it.
        match spawn(flags | CREATE_BREAKAWAY_FROM_JOB) {
            Ok(_) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => spawn(flags).map(drop),
            Err(e) => Err(e),
        }
    }
}

/// What the NSIS installer of electron-builder is started with: `--updated /S`, and
/// `--force-run` to open Farscreen again afterwards (as electron-updater's `NsisUpdater`).
pub fn installer_arguments(relaunch: bool) -> Vec<&'static str> {
    let mut args = vec!["--updated", "/S"];
    if relaunch {
        args.push("--force-run");
    }
    args
}

/// Opens the downloaded installer so that nobody can change it, checks its size and SHA-512
/// once more and starts it, holding the file until it runs. Blocks while it reads the file.
pub fn install(
    update: &Downloaded,
    launcher: &dyn Launcher,
    relaunch: bool,
) -> Result<(), UpdateError> {
    let file = open_locked(&update.path).map_err(UpdateError::io("opening the installer"))?;
    let (size, hash) = measure(&file).map_err(UpdateError::io("reading the installer"))?;
    if size != update.size {
        let expected = update.size;
        return Err(UpdateError::Size {
            expected,
            found: size,
        });
    }
    if hash != update.sha512 {
        return Err(UpdateError::Hash);
    }
    let args = installer_arguments(relaunch);
    launcher
        .start(&update.path, &args)
        .map_err(UpdateError::io("starting the installer"))?;
    drop(file);
    Ok(())
}

/// Read access that denies writing, renaming and deleting to everybody else until dropped.
pub(crate) fn open_locked(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .share_mode(SHARE_READ)
        .open(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_as_electron_updater_gives_them() {
        assert_eq!(installer_arguments(false), ["--updated", "/S"]);
        assert_eq!(
            installer_arguments(true),
            ["--updated", "/S", "--force-run"]
        );
    }
}
