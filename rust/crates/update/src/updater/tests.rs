//! The cases of `test/shell/updater.test.ts`, with a fake backend and paused time. The real
//! backend against a local server is tested in `tests/updater.rs`.

use super::*;
use crate::github::{FeedOptions, measure};
use farscreen_core::AppInfo;
use farscreen_core::testing::{FakeClock, FakeStore, TempFolder, settle};
use farscreen_model::{Command, CommandOrigin, Settings};
use farscreen_net::Client;
use std::cell::Cell;
use std::fs;
use std::path::Path;

/// What the next check finds.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Next {
    None,
    Update,
    Fail,
}

struct FakeBackend {
    finds: Cell<u32>,
    next: Cell<Next>,
    folder: PathBuf,
    /// Holds the download until the test sends.
    gate: RefCell<Option<oneshot::Receiver<()>>>,
}

impl Backend for FakeBackend {
    fn find(&self, _current: Version) -> Task<Result<Option<Release>, UpdateError>> {
        self.finds.set(self.finds.get() + 1);
        let answer = match self.next.get() {
            Next::None => Ok(None),
            Next::Fail => Err(UpdateError::Status {
                what: "releases.atom",
                status: 503,
            }),
            Next::Update => Ok(Some(release())),
        };
        Box::pin(ready(answer))
    }

    fn download(
        &self,
        release: Release,
        progress: Rc<dyn Fn(u64, u64)>,
    ) -> Task<Result<Downloaded, UpdateError>> {
        let path = self.folder.join(&release.file);
        let gate = self.gate.borrow_mut().take();
        Box::pin(async move {
            progress(427, 1000);
            if let Some(gate) = gate {
                let _ = gate.await;
            }
            fs::write(&path, b"an installer").expect("the temp folder can be written");
            Ok(downloaded(&path, release.version))
        })
    }
}

fn release() -> Release {
    Release {
        version: Version::parse("0.1.0-alpha.2").expect("a version"),
        tag: "v0.1.0-alpha.2".into(),
        file: "Farscreen-Setup-0.1.0-alpha.2.exe".into(),
        url: "https://github.com/tomtomat0/farscreen/releases/download/v0.1.0-alpha.2/x.exe".into(),
        sha512: vec![0; 64],
        size: 12,
    }
}

fn downloaded(path: &Path, version: Version) -> Downloaded {
    let (size, sha512) = measure(fs::File::open(path).expect("written")).expect("readable");
    Downloaded {
        version,
        path: path.to_owned(),
        sha512,
        size,
    }
}

#[derive(Default)]
struct FakeLauncher {
    started: RefCell<Vec<(PathBuf, Vec<String>)>>,
}

impl Launcher for FakeLauncher {
    fn start(&self, program: &Path, args: &[&str]) -> std::io::Result<()> {
        let args = args.iter().map(|a| (*a).to_owned()).collect();
        self.started.borrow_mut().push((program.to_owned(), args));
        Ok(())
    }
}

impl FakeLauncher {
    fn arguments(&self) -> Vec<Vec<String>> {
        self.started.borrow().iter().map(|s| s.1.clone()).collect()
    }
}

struct Setup {
    updater: Rc<Updater>,
    backend: Rc<FakeBackend>,
    store: Rc<FakeStore>,
    base: BaseDeps,
    launcher: Rc<FakeLauncher>,
    quits: Rc<Cell<u32>>,
    _folder: TempFolder,
}

impl Setup {
    fn new(settings: impl FnOnce(&mut Settings), version: &str, installed: bool) -> Self {
        let folder = TempFolder::new();
        let store = FakeStore::new();
        store.change(settings);
        let app = AppInfo {
            version: version.into(),
            data_dir: folder.path().join("data"),
            dev: false,
            computer_name: "Study PC".into(),
        };
        let base = BaseDeps::new(app, store.clone(), FakeClock::new(1_800_000_000_000));
        let backend = Rc::new(FakeBackend {
            finds: Cell::new(0),
            next: Cell::new(Next::None),
            folder: folder.path().to_owned(),
            gate: RefCell::default(),
        });
        let launcher = Rc::new(FakeLauncher::default());
        let quits = Rc::new(Cell::new(0));
        let deps = UpdateDeps {
            base: base.clone(),
            install_dir: installed.then(|| folder.path().join("Programs").join("farscreen")),
            github: GitHub::new(
                Client::default(),
                FeedOptions::default(),
                folder.path().into(),
            ),
            launcher: launcher.clone(),
            quit: {
                let quits = quits.clone();
                Rc::new(move || quits.set(quits.get() + 1))
            },
            first_check: FIRST_CHECK,
            interval: CHECK_INTERVAL,
        };
        let updater = Updater::with_backend(deps, backend.clone());
        Self {
            updater,
            backend,
            store,
            base,
            launcher,
            quits,
            _folder: folder,
        }
    }

    fn standard() -> Self {
        Self::new(|_| {}, "0.1.0-alpha.1", true)
    }

    fn checks(&self) -> u32 {
        self.backend.finds.get()
    }

    fn status(&self) -> UpdateStatus {
        self.updater.info().status
    }

    fn notices(&self) -> Vec<NoticeLevel> {
        self.base.notices.list().iter().map(|n| n.level).collect()
    }

    async fn command(&self, kind: Command) {
        let result = self.base.bus.execute(kind, CommandOrigin::Tray).await;
        assert!(result.ok, "{result:?}");
    }
}

async fn wait(seconds: u64) {
    tokio::time::sleep(Duration::from_secs(seconds)).await;
    settle().await;
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_copy_without_a_backend_reports_unavailable_and_never_installs() {
    let s = Setup::new(|_| {}, "0.1.0-alpha.1", false);
    assert_eq!(s.status(), UpdateStatus::Unavailable);
    s.updater.check(true).await;
    s.command(Command::AppCheckForUpdates).await;
    assert_eq!(s.checks(), 0);
    assert!(!s.updater.finish_quit());
    let state = s.base.state.snapshot();
    let shown = state.update.as_ref().map(|u| u.status);
    assert_eq!(shown, Some(UpdateStatus::Unavailable));
    // A version that is no semver cannot compare either.
    let odd = Setup::new(|_| {}, "dev", true);
    assert_eq!(odd.status(), UpdateStatus::Unavailable);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn the_first_automatic_check_runs_after_the_delay_and_not_when_turned_off() {
    let on = Setup::new(|s| s.auto_update = true, "0.1.0-alpha.1", true);
    wait(29).await;
    assert_eq!(on.checks(), 0);
    wait(2).await;
    assert_eq!(on.checks(), 1);
    let off = Setup::new(|s| s.auto_update = false, "0.1.0-alpha.1", true);
    wait(40).await;
    assert_eq!(off.checks(), 0);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn automatic_checks_repeat_every_four_hours() {
    let s = Setup::new(|s| s.auto_update = true, "0.1.0-alpha.1", true);
    wait(31).await;
    assert_eq!(s.checks(), 1);
    wait(4 * 3600 - 40).await;
    assert_eq!(s.checks(), 1);
    wait(10).await;
    assert_eq!(s.checks(), 2);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn off_by_default_but_a_manual_check_still_downloads_and_installs_on_quit() {
    assert!(!Settings::default().auto_update);
    let s = Setup::standard();
    wait(40).await;
    assert_eq!(s.checks(), 0);
    s.backend.next.set(Next::Update);
    s.command(Command::AppCheckForUpdates).await;
    settle().await;
    assert_eq!(s.checks(), 1);
    assert_eq!(s.status(), UpdateStatus::Ready);
    assert!(s.updater.finish_quit());
    assert_eq!(s.launcher.arguments(), [["--updated", "/S"]]);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn turning_automatic_updates_on_checks_soon_not_at_the_next_interval() {
    let s = Setup::standard();
    wait(40).await;
    assert_eq!(s.checks(), 0);
    s.store.change(|s| s.show_notifications = false);
    wait(40).await;
    assert_eq!(s.checks(), 0, "other settings do not start a check");
    s.store.change(|s| s.auto_update = true);
    wait(29).await;
    assert_eq!(s.checks(), 0);
    wait(2).await;
    assert_eq!(s.checks(), 1);
    s.store.change(|s| s.auto_update = false);
    wait(40).await;
    assert_eq!(s.checks(), 1, "turning it off starts nothing");
    let Setup {
        updater,
        backend,
        store,
        ..
    } = s;
    drop(updater);
    store.change(|s| s.auto_update = true);
    wait(40).await;
    assert_eq!(backend.finds.get(), 1, "a dropped updater stops listening");
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_downloaded_update_is_ready_and_installs_silently_on_quit_without_reopening() {
    let s = Setup::standard();
    s.backend.next.set(Next::Update);
    s.updater.check(false).await;
    settle().await;
    let info = s.updater.info();
    assert_eq!(info.status, UpdateStatus::Ready);
    assert_eq!(info.version.as_deref(), Some("0.1.0-alpha.2"));
    assert!(s.updater.finish_quit());
    assert_eq!(s.launcher.arguments(), [["--updated", "/S"]]);
    let started = s.launcher.started.borrow()[0].0.clone();
    assert!(started.ends_with("Farscreen-Setup-0.1.0-alpha.2.exe"));
    assert!(!s.updater.finish_quit(), "only once");
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn restart_to_update_quits_then_installs_and_reopens() {
    let s = Setup::standard();
    s.backend.next.set(Next::Update);
    s.updater.check(false).await;
    settle().await;
    s.command(Command::AppInstallUpdate).await;
    assert_eq!(s.quits.get(), 1);
    assert!(s.updater.finish_quit());
    assert_eq!(s.launcher.arguments(), [["--updated", "/S", "--force-run"]]);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn restart_does_nothing_before_an_update_is_ready_and_quitting_without_one_installs_nothing()
{
    let s = Setup::standard();
    s.command(Command::AppInstallUpdate).await;
    assert_eq!(s.quits.get(), 0);
    assert!(s.updater.install_on_quit(true).is_err());
    assert!(!s.updater.finish_quit());
    assert!(s.launcher.arguments().is_empty());
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn manual_checks_tell_the_user_the_result_automatic_ones_stay_quiet() {
    let s = Setup::new(|s| s.auto_update = false, "0.1.0-alpha.1", true);
    s.updater.check(false).await;
    assert!(s.notices().is_empty());
    assert_eq!(s.status(), UpdateStatus::Idle);
    assert!(s.updater.info().checked_at.is_some());
    s.updater.check(true).await;
    assert_eq!(s.notices(), [NoticeLevel::Info]);
    let text = s.base.notices.list()[0].text.clone();
    assert_eq!(text, "Farscreen 0.1.0-alpha.1 is the newest version.");
    s.backend.next.set(Next::Fail);
    s.updater.check(false).await;
    assert_eq!(s.status(), UpdateStatus::Error);
    assert_eq!(s.updater.info().error.as_deref(), Some(CHECK_FAILED));
    assert_eq!(s.notices().len(), 1);
    s.updater.check(true).await;
    assert_eq!(s.notices(), [NoticeLevel::Info, NoticeLevel::Warning]);
}

/// TypeScript: "an error after the download keeps the update installable". Here a later check
/// cannot even start while an update waits, and a failing backend changes nothing.
#[tokio::test(flavor = "local", start_paused = true)]
async fn an_error_after_the_download_keeps_the_update_installable() {
    let s = Setup::standard();
    s.backend.next.set(Next::Update);
    s.updater.check(false).await;
    settle().await;
    s.backend.next.set(Next::Fail);
    s.updater.check(true).await;
    assert_eq!(s.checks(), 1);
    s.updater.failed(&UpdateError::Hash);
    assert_eq!(s.status(), UpdateStatus::Ready);
    assert!(s.notices().is_empty());
    assert!(s.updater.finish_quit());
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_check_answers_before_the_download_ends_and_shows_its_progress() {
    let s = Setup::standard();
    let (open, gate) = oneshot::channel();
    *s.backend.gate.borrow_mut() = Some(gate);
    s.backend.next.set(Next::Update);
    s.updater.check(true).await;
    settle().await;
    let info = s.updater.info();
    assert_eq!(info.status, UpdateStatus::Downloading);
    assert_eq!(info.version.as_deref(), Some("0.1.0-alpha.2"));
    assert_eq!(info.percent, Some(42));
    let shown = s.base.state.snapshot().update.clone();
    assert_eq!(shown, Some(info));
    s.updater.check(true).await;
    assert_eq!(s.checks(), 1, "no second check while downloading");
    let _ = open.send(());
    settle().await;
    assert_eq!(s.status(), UpdateStatus::Ready);
    assert!(s.notices().is_empty(), "a found update needs no notice");
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn an_installer_changed_after_the_download_is_not_started() {
    let s = Setup::standard();
    s.backend.next.set(Next::Update);
    s.updater.check(false).await;
    settle().await;
    let path = s.backend.folder.join(release().file);
    fs::write(&path, b"an installeR").expect("writable");
    assert!(!s.updater.finish_quit());
    assert!(s.launcher.arguments().is_empty());
}

/// TypeScript: "the backend is configured to download, follow pre-releases on alpha builds, and
/// not install on its own". There is no electron-updater to configure: downloading follows a
/// found update by itself, the channel rule replaces `allowPrerelease`, and only `finish_quit`
/// starts the installer.
#[tokio::test(flavor = "local", start_paused = true)]
async fn the_backend_downloads_follows_pre_releases_on_alpha_builds_and_does_not_install_on_its_own()
 {
    let alpha = Version::parse("0.1.0-alpha.1").expect("a version");
    let stable = Version::parse("1.0.0").expect("a version");
    let pre = Version::parse("1.0.1-alpha.1").expect("a version");
    assert!(crate::channel::takes(&alpha, &release().version));
    assert!(!crate::channel::takes(&stable, &pre));
    let s = Setup::standard();
    s.backend.next.set(Next::Update);
    s.updater.check(false).await;
    settle().await;
    assert_eq!(
        s.status(),
        UpdateStatus::Ready,
        "downloaded without being asked to"
    );
    assert!(
        s.launcher.arguments().is_empty(),
        "nothing starts before quitting"
    );
    assert!(s.updater.finish_quit());
    assert_eq!(s.launcher.arguments().len(), 1);
}

/// TypeScript's `dispose()`: no automatic or asked-for check after `close`, while the updater
/// still lives. Whether the settings subscription itself ended cannot be seen: `Events` has no
/// listener count.
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_closed_updater_checks_no_more() {
    let s = Setup::standard();
    s.updater.close();
    s.store.change(|s| s.auto_update = true);
    wait(40).await;
    wait(4 * 3600).await;
    assert_eq!(s.checks(), 0, "no automatic check after close");
    s.updater.check(true).await;
    s.command(Command::AppCheckForUpdates).await;
    settle().await;
    assert_eq!(s.checks(), 0, "nothing starts after close");
    assert_eq!(s.status(), UpdateStatus::Idle);
}
