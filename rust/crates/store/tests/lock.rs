//! The lock file between copies of this program. Against Electron: `tests/electron.rs`.

use farscreen_core::testing::TempFolder;
use farscreen_store::LockFile;
use std::fs;
use std::thread;
use std::time::{Duration, Instant};

#[test]
fn a_second_copy_does_not_get_the_lock_file() {
    let temp = TempFolder::new();
    let lock = LockFile::try_acquire(temp.path()).unwrap();
    assert!(lock.path().exists());
    assert!(LockFile::try_acquire(temp.path()).is_err());
    assert!(fs::read(lock.path()).is_err(), "not even for reading");
    lock.release();
    assert!(!temp.path().join("lockfile").exists(), "deleted on close");
    assert!(LockFile::try_acquire(temp.path()).is_ok());
}

#[test]
fn the_data_folder_is_made_when_missing() {
    let temp = TempFolder::new();
    let dir = temp.path().join("new").join("data");
    let lock = LockFile::try_acquire(&dir).unwrap();
    assert!(lock.path().starts_with(&dir));
}

#[test]
fn acquire_waits_for_the_other_copy() {
    let temp = TempFolder::new();
    let held = LockFile::try_acquire(temp.path()).unwrap();
    let releaser = thread::spawn(move || {
        thread::sleep(Duration::from_millis(300));
        drop(held);
    });
    let lock = LockFile::acquire(temp.path(), Duration::from_secs(3));
    releaser.join().unwrap();
    assert!(lock.is_ok());
}

#[test]
fn acquire_gives_up_after_the_wait() {
    let temp = TempFolder::new();
    let _held = LockFile::try_acquire(temp.path()).unwrap();
    let start = Instant::now();
    assert!(LockFile::acquire(temp.path(), Duration::from_millis(350)).is_err());
    let waited = start.elapsed();
    assert!(waited >= Duration::from_millis(200), "{waited:?}");
    assert!(waited < Duration::from_secs(2), "{waited:?}");
}
