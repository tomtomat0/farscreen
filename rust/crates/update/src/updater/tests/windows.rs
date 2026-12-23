//! Downloading and installing.

use super::*;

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
