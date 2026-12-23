//! The updater with the real backend against a release server on 127.0.0.1, and the hand-over
//! to the installer. No installer is ever started: launchers here record, or run a copy of this
//! test program with `--list`.

#![cfg(windows)]

mod support;

use aws_lc_rs::digest::{SHA512, digest};
use farscreen_core::testing::{TempFolder, fake_deps};
use farscreen_model::{CommandOrigin, UpdateStatus};
use farscreen_net::Client;
use farscreen_update::{
    CHECK_INTERVAL, Downloaded, FIRST_CHECK, FeedOptions, GitHub, Launcher, UpdateDeps,
    UpdateError, Updater, install,
};
use semver::Version;
use std::cell::RefCell;
use std::fs::{self, OpenOptions};
use std::io;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::time::Duration;
use support::Server;

const ERROR_SHARING_VIOLATION: i32 = 32;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Records the start, and while it is asked to start checks that the file cannot be changed.
#[derive(Default)]
struct Recorder {
    started: RefCell<Vec<(PathBuf, Vec<String>)>>,
    locked: RefCell<Vec<bool>>,
}

impl Launcher for Recorder {
    fn start(&self, program: &Path, args: &[&str]) -> io::Result<()> {
        let write = OpenOptions::new().write(true).open(program);
        let refused = write.is_err_and(|e| e.raw_os_error() == Some(ERROR_SHARING_VIOLATION));
        let readable = fs::read(program).is_ok();
        let renamed = fs::rename(program, program.with_extension("moved")).is_err();
        self.locked
            .borrow_mut()
            .push(refused && readable && renamed);
        let args = args.iter().map(|a| (*a).to_owned()).collect();
        self.started.borrow_mut().push((program.to_owned(), args));
        Ok(())
    }
}

#[tokio::test(flavor = "local")]
async fn check_now_downloads_and_quitting_hands_the_checked_file_over() {
    let server = Server::start().await;
    server.feed_text(&format!(
        "<feed><entry><link rel=\"alternate\" href=\"{}/tag/v1.2.4\"/></entry></feed>",
        server.releases()
    ));
    let installer = vec![7u8; 3 * 1024 * 1024 + 5];
    let file = server.publish("v1.2.4", &installer);
    let folder = TempFolder::new();
    let pending = folder.path().join("farscreen-updater").join("pending");
    let (base, _store, _clock) = fake_deps(); // version 1.2.3, autoUpdate off
    let launcher = Rc::new(Recorder::default());
    let options = FeedOptions {
        releases: server.releases(),
        https_only: false,
        ..FeedOptions::default()
    };
    let updater = Updater::new(UpdateDeps {
        base: base.clone(),
        install_dir: Some(folder.path().join("Programs").join("farscreen")),
        github: GitHub::new(Client::new("Farscreen-test"), options, pending.clone()),
        launcher: launcher.clone(),
        quit: Rc::new(|| {}),
        first_check: FIRST_CHECK,
        interval: CHECK_INTERVAL,
    });
    assert_eq!(updater.info().status, UpdateStatus::Idle);
    let command = farscreen_model::Command::AppCheckForUpdates;
    let result = base.bus.execute(command, CommandOrigin::Panel).await;
    assert!(result.ok, "{result:?}");
    for _ in 0..500 {
        if updater.info().status != UpdateStatus::Downloading {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let info = updater.info();
    assert_eq!(info.status, UpdateStatus::Ready, "{info:?}");
    assert_eq!(info.version.as_deref(), Some("1.2.4"));

    updater.install_on_quit(true).expect("ready");
    assert!(updater.finish_quit());
    let started = launcher.started.borrow().clone();
    assert_eq!(started.len(), 1);
    assert_eq!(started[0].0, pending.join(&file));
    assert_eq!(started[0].1, ["--updated", "/S", "--force-run"]);
    assert_eq!(
        *launcher.locked.borrow(),
        [true],
        "nobody could change the file meanwhile"
    );
    // The lock ends once the installer was started.
    fs::OpenOptions::new()
        .append(true)
        .open(pending.join(&file))
        .expect("writable again");
}

fn downloaded(path: &Path) -> Downloaded {
    let bytes = fs::read(path).expect("readable");
    Downloaded {
        version: Version::new(9, 9, 9),
        path: path.to_owned(),
        sha512: digest(&SHA512, &bytes).as_ref().to_vec(),
        size: bytes.len() as u64,
    }
}

#[test]
fn a_changed_installer_is_not_started() {
    let folder = TempFolder::new();
    let path = folder.path().join("installer.exe");
    fs::write(&path, b"the checked installer").expect("writable");
    let update = downloaded(&path);
    let launcher = Recorder::default();
    fs::write(&path, b"the checked installeR").expect("writable");
    let result = install(&update, &launcher, false);
    assert!(matches!(result, Err(UpdateError::Hash)), "{result:?}");
    fs::write(&path, b"longer than the checked installer").expect("writable");
    let result = install(&update, &launcher, false);
    assert!(
        matches!(result, Err(UpdateError::Size { .. })),
        "{result:?}"
    );
    fs::remove_file(&path).expect("removable");
    let result = install(&update, &launcher, false);
    assert!(matches!(result, Err(UpdateError::Io { .. })), "{result:?}");
    assert!(launcher.started.borrow().is_empty());
}

/// Runs the program and waits, without a window. Proves that the lock still lets Windows start
/// the file.
struct RunAndWait;

impl Launcher for RunAndWait {
    fn start(&self, program: &Path, args: &[&str]) -> io::Result<()> {
        assert_eq!(args, ["--updated", "/S"]);
        let output = Command::new(program)
            .arg("--list")
            .creation_flags(CREATE_NO_WINDOW)
            .output()?;
        if output.status.success() {
            Ok(())
        } else {
            Err(io::Error::other(format!("{:?}", output.status)))
        }
    }
}

#[test]
fn the_locked_file_can_still_be_started() {
    let folder = TempFolder::new();
    // A copy of this test program stands in for the installer; `--list` only lists the tests.
    let path = folder.path().join("stand-in.exe");
    fs::copy(std::env::current_exe().expect("known"), &path).expect("copied");
    let update = downloaded(&path);
    install(&update, &RunAndWait, false).expect("started while locked");
}
