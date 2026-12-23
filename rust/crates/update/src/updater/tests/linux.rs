//! Telling about a new version, and its release page.

use super::*;
use farscreen_model::{ErrorCode, FarscreenError};

/// A browser that only notes what it was asked for.
#[derive(Default)]
pub(super) struct Pages {
    opened: RefCell<Vec<String>>,
    broken: Cell<bool>,
}

impl Pages {
    pub(super) fn opener(self: &Rc<Self>) -> OpenPage {
        let me = self.clone();
        Rc::new(move |page| {
            me.opened.borrow_mut().push(page);
            let text = "The link could not be opened.";
            Box::pin(ready(if me.broken.get() {
                Err(FarscreenError::new(ErrorCode::Internal, text))
            } else {
                Ok(())
            }))
        })
    }
}

/// A program file that somebody replaces.
#[derive(Default)]
pub(super) struct FakeProgram {
    newer: RefCell<Option<PathBuf>>,
    started: RefCell<Vec<PathBuf>>,
}

impl crate::Program for FakeProgram {
    fn replaced(&self) -> Option<PathBuf> {
        self.newer.borrow().clone()
    }

    fn start(&self, file: &std::path::Path) -> std::io::Result<()> {
        self.started.borrow_mut().push(file.to_owned());
        Ok(())
    }
}

const PAGE: &str = "https://github.com/tomtomat0/farscreen/releases/tag/v0.1.0-alpha.2";

#[tokio::test(flavor = "local", start_paused = true)]
async fn off_by_default_but_a_manual_check_tells_of_a_new_version_and_nothing_installs() {
    assert!(!Settings::default().auto_update);
    let s = Setup::standard();
    wait(40).await;
    assert_eq!(s.checks(), 0);
    s.backend.next.set(Next::Update);
    s.command(Command::AppCheckForUpdates).await;
    assert_eq!(s.checks(), 1);
    let info = s.updater.info();
    assert_eq!(info.status, UpdateStatus::Ready);
    assert_eq!(info.version.as_deref(), Some("0.1.0-alpha.2"));
    assert_eq!(info.percent, None);
    assert!(info.checked_at.is_some());
    assert_eq!(s.base.state.snapshot().update, Some(info));
    assert!(s.notices().is_empty(), "a found version needs no notice");
    assert!(s.pages.opened.borrow().is_empty(), "no page by itself");
    assert!(!s.updater.finish_quit());
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn install_opens_the_release_page_every_time_it_is_asked() {
    let s = Setup::standard();
    s.command(Command::AppInstallUpdate).await;
    assert!(s.pages.opened.borrow().is_empty(), "nothing was found yet");
    s.backend.next.set(Next::Update);
    s.updater.check(false).await;
    s.command(Command::AppInstallUpdate).await;
    s.command(Command::AppInstallUpdate).await;
    assert_eq!(*s.pages.opened.borrow(), [PAGE, PAGE]);
    assert_eq!(s.status(), UpdateStatus::Ready, "the notice stays");
    // The user learns when no browser opens.
    s.pages.broken.set(true);
    let install = Command::AppInstallUpdate;
    let result = s.base.bus.execute(install, CommandOrigin::Panel).await;
    assert!(!result.ok);
}

/// Farscreen runs for weeks in the tray, so a found version must not end the looking.
#[tokio::test(flavor = "local", start_paused = true)]
async fn later_checks_go_on_behind_a_found_version() {
    let s = Setup::new(|s| s.auto_update = true, "0.1.0-alpha.1", true);
    s.backend.next.set(Next::Update);
    wait(31).await;
    assert_eq!((s.checks(), s.status()), (1, UpdateStatus::Ready));

    s.backend.next.set(Next::Fail);
    wait(4 * 3600).await;
    assert_eq!((s.checks(), s.status()), (2, UpdateStatus::Ready));
    assert_eq!(s.updater.info().error, None);
    assert!(s.notices().is_empty());
    // Who asks learns that it failed; the version stays.
    s.updater.check(true).await;
    assert_eq!(s.notices(), [NoticeLevel::Warning]);
    assert_eq!(s.status(), UpdateStatus::Ready);

    // The release was taken back.
    s.backend.next.set(Next::None);
    s.updater.check(false).await;
    assert_eq!(s.status(), UpdateStatus::Idle);
    s.command(Command::AppInstallUpdate).await;
    assert!(s.pages.opened.borrow().is_empty());
}

/// apt or the user replaces the file of the running copy, which then still said "install it".
#[tokio::test(flavor = "local", start_paused = true)]
async fn once_the_program_file_was_replaced_install_starts_the_new_one() {
    let s = Setup::standard();
    s.backend.next.set(Next::Update);
    s.updater.check(false).await;
    s.updater.watch_program(true);
    wait(10).await;
    assert_eq!(s.updater.info().restart, None);
    assert!(!s.updater.finish_quit());

    let file = PathBuf::from("/usr/bin/farscreen");
    *s.program.newer.borrow_mut() = Some(file.clone());
    wait(4).await;
    let shown = s.base.state.snapshot().update.clone().unwrap();
    assert_eq!(shown.restart, Some(true));
    assert!(!s.updater.finish_quit(), "an ordinary quit starts nothing");
    s.command(Command::AppInstallUpdate).await;
    assert!(s.pages.opened.borrow().is_empty(), "nothing to download");
    assert_eq!(s.quits.get(), 1);
    s.updater.close();
    assert!(s.updater.finish_quit());
    assert_eq!(*s.program.started.borrow(), [file]);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn nobody_looks_at_the_program_file_while_no_window_shows_it() {
    let s = Setup::standard();
    s.updater.watch_program(true);
    s.updater.watch_program(false);
    *s.program.newer.borrow_mut() = Some("/usr/bin/farscreen".into());
    wait(3600).await;
    assert_eq!(s.updater.info().restart, None);
    s.updater.watch_program(false);
    assert_eq!(s.updater.info().restart, Some(true));
}
