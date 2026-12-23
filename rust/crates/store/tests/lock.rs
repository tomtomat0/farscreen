//! The lock file between copies of this program. Against Electron: `tests/electron.rs`.

use farscreen_core::testing::TempFolder;
use farscreen_store::LockFile;
#[cfg(windows)]
use std::fs;
use std::thread;
use std::time::{Duration, Instant};

#[test]
fn a_second_copy_does_not_get_the_lock_file() {
    let temp = TempFolder::new();
    let lock = LockFile::try_acquire(temp.path()).unwrap();
    assert!(lock.path().exists());
    assert!(LockFile::try_acquire(temp.path()).is_err());
    #[cfg(windows)]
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

/// A copy that is killed lets go, and the file it leaves behind stops nobody. The test runs
/// itself again as that copy.
#[cfg(target_os = "linux")]
#[test]
fn a_killed_copy_lets_go() {
    use std::io::BufRead;
    use std::process::{Command, Stdio};
    const FOLDER: &str = "FARSCREEN_STORE_LOCK_CHILD";
    if let Some(dir) = std::env::var_os(FOLDER) {
        let _lock = LockFile::try_acquire(dir.as_ref()).unwrap();
        println!("\nLOCKED");
        thread::sleep(Duration::from_secs(60));
        return;
    }
    let temp = TempFolder::new();
    let mut copy = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "a_killed_copy_lets_go", "--nocapture"])
        .env(FOLDER, temp.path())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = std::io::BufReader::new(copy.stdout.take().unwrap()).lines();
    assert!(lines.any(|line| line.unwrap() == "LOCKED"));
    let held = LockFile::try_acquire(temp.path()).unwrap_err();
    assert_eq!(held.kind(), std::io::ErrorKind::WouldBlock);
    copy.kill().unwrap();
    copy.wait().unwrap();
    assert!(temp.path().join("lockfile").exists(), "left behind");
    let lock = LockFile::try_acquire(temp.path()).unwrap();
    lock.release();
    assert!(!temp.path().join("lockfile").exists());
}

/// Taking, removing and letting go at the same time on several threads: never two holders.
#[cfg(target_os = "linux")]
#[test]
fn there_is_never_a_second_holder() {
    use std::sync::atomic::{AtomicU32, Ordering};
    let temp = TempFolder::new();
    let (holders, turns) = (AtomicU32::new(0), AtomicU32::new(0));
    let end = Instant::now() + Duration::from_millis(500);
    thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                while Instant::now() < end {
                    let Ok(lock) = LockFile::try_acquire(temp.path()) else {
                        continue;
                    };
                    assert_eq!(holders.fetch_add(1, Ordering::SeqCst), 0, "two holders");
                    turns.fetch_add(1, Ordering::SeqCst);
                    thread::yield_now();
                    holders.fetch_sub(1, Ordering::SeqCst);
                    lock.release();
                }
            });
        }
    });
    assert!(turns.into_inner() > 10);
}
