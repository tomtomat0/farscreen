//! The update service: states and texts of `shell/updater.ts`, its commands and its slice of the
//! state.
//!
//! Automatic checks run only while `autoUpdate` is on, which it is not by default: the first 30 s
//! after the start, then every 4 hours, and 30 s after the user turns it on. "Check now" always
//! checks and downloads. A downloaded update installs when Farscreen quits, or at once with
//! "Restart to update"; app calls [`Updater::finish_quit`] after its orderly shutdown.

use crate::CHECK_FAILED;
use crate::error::UpdateError;
use crate::github::{Downloaded, GitHub, Release};
use crate::install::{Launcher, install};
use farscreen_core::{BaseDeps, Lease, Result, Task, spawn_scoped};
use farscreen_model::{
    CommandType, ErrorCode, FarscreenError, NoticeLevel, SettingsKey, UpdateInfo, UpdateStatus,
};
use semver::Version;
use std::cell::{Cell, RefCell};
use std::future::{pending, ready};
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::time::{Instant, MissedTickBehavior};

#[cfg(test)]
mod tests;

/// Delay of the first automatic check, and of the check after turning automatic updates on.
pub const FIRST_CHECK: Duration = Duration::from_secs(30);
/// Time between automatic checks.
pub const CHECK_INTERVAL: Duration = Duration::from_secs(4 * 60 * 60);

/// What the updater is made with.
pub struct UpdateDeps {
    /// Store, state, bus, notices and clock.
    pub base: BaseDeps,
    /// The folder of the installed copy, which app finds (7.2). `None`: this copy cannot update
    /// itself and shows `unavailable`, as a development build should.
    pub install_dir: Option<PathBuf>,
    /// Reads the feed and downloads.
    pub github: GitHub,
    /// [`crate::SystemLauncher`] in the program, a recorder in tests.
    pub launcher: Rc<dyn Launcher>,
    /// Asks app to quit, as `app.quit` does; app then calls [`Updater::finish_quit`].
    pub quit: Rc<dyn Fn()>,
    /// [`FIRST_CHECK`].
    pub first_check: Duration,
    /// [`CHECK_INTERVAL`].
    pub interval: Duration,
}

/// The part of the update work that tests replace.
pub(crate) trait Backend {
    fn find(&self, current: Version) -> Task<Result<Option<Release>, UpdateError>>;
    fn download(
        &self,
        release: Release,
        progress: Rc<dyn Fn(u64, u64)>,
    ) -> Task<Result<Downloaded, UpdateError>>;
}

impl Backend for GitHub {
    fn find(&self, current: Version) -> Task<Result<Option<Release>, UpdateError>> {
        let me = self.clone();
        Box::pin(async move { me.find(&current).await })
    }

    fn download(
        &self,
        release: Release,
        progress: Rc<dyn Fn(u64, u64)>,
    ) -> Task<Result<Downloaded, UpdateError>> {
        let me = self.clone();
        Box::pin(async move { me.download(&release, &*progress).await })
    }
}

/// Checks, downloads and hands over to the installer. Owns `app.checkForUpdates`,
/// `app.installUpdate` and the slice `update` of the state.
pub struct Updater {
    me: Weak<Self>,
    base: BaseDeps,
    /// Both `None` when this copy cannot update itself.
    current: Option<Version>,
    backend: Option<Rc<dyn Backend>>,
    launcher: Rc<dyn Launcher>,
    quit: Rc<dyn Fn()>,
    state: RefCell<Inner>,
    /// The running check and download; dropping the updater ends them.
    work: RefCell<Option<Lease>>,
    schedule: RefCell<Option<Lease>>,
    /// Set by [`Updater::close`]: no check starts any more.
    closed: Cell<bool>,
}

struct Inner {
    info: UpdateInfo,
    /// A manual check is running: its outcome is told to the user.
    manual: bool,
    /// Open Farscreen again after installing.
    relaunch: bool,
    ready: Option<Downloaded>,
}

impl Updater {
    /// Registers the commands and the state slice and, for an installed copy, starts the
    /// schedule. Must run inside the core runtime.
    pub fn new(deps: UpdateDeps) -> Rc<Self> {
        let backend: Rc<dyn Backend> = Rc::new(deps.github.clone());
        Self::with_backend(deps, backend)
    }

    pub(crate) fn with_backend(deps: UpdateDeps, backend: Rc<dyn Backend>) -> Rc<Self> {
        let current = Version::parse(&deps.base.app.version);
        if let Err(error) = &current {
            tracing::warn!(
                "updates are off: {:?} is no version ({error})",
                deps.base.app.version
            );
        }
        let current = current.ok().filter(|_| deps.install_dir.is_some());
        let backend = current.as_ref().map(|_| backend);
        let status = if backend.is_some() {
            UpdateStatus::Idle
        } else {
            UpdateStatus::Unavailable
        };
        let updater = Rc::new_cyclic(|me| Self {
            me: me.clone(),
            base: deps.base.clone(),
            current,
            backend,
            launcher: deps.launcher,
            quit: deps.quit,
            state: RefCell::new(Inner {
                info: info(status),
                manual: false,
                relaunch: false,
                ready: None,
            }),
            work: RefCell::default(),
            schedule: RefCell::default(),
            closed: Cell::new(false),
        });
        updater.register();
        if updater.backend.is_some() {
            let schedule = updater.schedule(deps.first_check, deps.interval);
            *updater.schedule.borrow_mut() = Some(schedule);
        }
        updater
    }

    /// The current state, as the panel and the tray show it.
    pub fn info(&self) -> UpdateInfo {
        self.state.borrow().info.clone()
    }

    /// Checks now and downloads what it finds. A manual check also tells the user "no update" and
    /// failures. Ends when the check has an answer; a download goes on alone. Does nothing while
    /// a check or download runs or an update is ready.
    pub fn check(&self, manual: bool) -> Task<()> {
        let me = self.me.clone();
        Box::pin(async move {
            let started = me.upgrade().and_then(|me| me.start(manual));
            if let Some(answered) = started {
                let _ = answered.await;
            }
        })
    }

    /// Installs the downloaded update when Farscreen quits, and opens Farscreen again afterwards
    /// when `relaunch` is set. Fails when no update is ready.
    pub fn install_on_quit(&self, relaunch: bool) -> Result<()> {
        let mut state = self.state.borrow_mut();
        if state.info.status != UpdateStatus::Ready {
            let text = "No update is ready to install.";
            return Err(FarscreenError::new(ErrorCode::Invalid, text));
        }
        state.relaunch = relaunch;
        Ok(())
    }

    /// Called by app once Farscreen has shut down: checks the downloaded installer again and
    /// starts it. Returns whether it did; the caller ends the process either way.
    pub fn finish_quit(&self) -> bool {
        let (update, relaunch) = {
            let mut state = self.state.borrow_mut();
            if state.info.status != UpdateStatus::Ready {
                return false;
            }
            (state.ready.take(), state.relaunch)
        };
        let Some(update) = update else { return false };
        match install(&update, &*self.launcher, relaunch) {
            Ok(()) => {
                let again = if relaunch {
                    ", then opening it again"
                } else {
                    ""
                };
                tracing::info!("installing Farscreen {}{again}", update.version);
                true
            }
            Err(error) => {
                tracing::warn!("could not start the installer: {}", causes(&error));
                false
            }
        }
    }

    /// Ends the schedule and any running check or download; later checks do nothing. Dropping
    /// the updater does the same.
    pub fn close(&self) {
        self.closed.set(true);
        drop(self.schedule.borrow_mut().take());
        drop(self.work.borrow_mut().take());
    }

    fn register(&self) {
        let bus = &self.base.bus;
        let me = self.me.clone();
        bus.register(&[CommandType::AppCheckForUpdates], move |_, _| {
            let check = me.upgrade().map(|me| me.check(true));
            Box::pin(async move {
                if let Some(check) = check {
                    check.await;
                }
                Ok(())
            })
        });
        let me = self.me.clone();
        bus.register(&[CommandType::AppInstallUpdate], move |_, _| {
            // "Restart to update": without a ready update it does nothing, as before.
            if let Some(me) = me.upgrade()
                && me.install_on_quit(true).is_ok()
            {
                (me.quit)();
            }
            Box::pin(ready(Ok(())))
        });
        let me = self.me.clone();
        self.base.state.provide("update", move |state| {
            state.update = me.upgrade().map(|me| me.info());
        });
    }

    fn schedule(&self, first: Duration, interval: Duration) -> Lease {
        let me = self.me.clone();
        let mut settings = self.base.store.events().subscribe();
        spawn_scoped("update schedule", async move {
            let start = Instant::now();
            let mut soon = Some(start + first);
            let mut ticks = tokio::time::interval_at(start + interval, interval);
            ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    () = until(soon) => {
                        soon = None;
                        automatic(&me);
                    }
                    _ = ticks.tick() => automatic(&me),
                    changed = settings.recv() => {
                        let Some(changed) = changed else { return Ok(()) };
                        let on = changed.settings.auto_update;
                        // Turning automatic updates on checks soon, not at the next interval.
                        if on && changed.changed.contains(&SettingsKey::AutoUpdate) {
                            let at = Instant::now() + first;
                            soon = Some(soon.map_or(at, |s| s.min(at)));
                        }
                    }
                }
            }
        })
    }

    /// Starts a check unless one runs or an update waits. The receiver ends when the check has
    /// its answer.
    fn start(&self, manual: bool) -> Option<oneshot::Receiver<()>> {
        if self.closed.get() {
            return None;
        }
        let backend = self.backend.clone()?;
        let current = self.current.clone()?;
        {
            let mut state = self.state.borrow_mut();
            use UpdateStatus::{Checking, Downloading, Ready};
            if matches!(state.info.status, Checking | Downloading | Ready) {
                return None;
            }
            state.manual |= manual;
            state.info.status = Checking;
            state.info.error = None;
        }
        self.base.state.invalidate();
        let (answered, answer) = oneshot::channel();
        let me = self.me.clone();
        let work = spawn_scoped("update check", async move {
            run(me, backend, current, answered).await;
            Ok(())
        });
        *self.work.borrow_mut() = Some(work);
        Some(answer)
    }

    fn set(&self, change: impl FnOnce(&mut Inner)) {
        change(&mut self.state.borrow_mut());
        self.base.state.invalidate();
    }

    fn now(&self) -> Option<u64> {
        Some(self.base.clock.now_ms())
    }

    fn up_to_date(&self) {
        let checked_at = self.now();
        let mut manual = false;
        self.set(|state| {
            manual = std::mem::take(&mut state.manual);
            state.info = UpdateInfo {
                checked_at,
                ..info(UpdateStatus::Idle)
            };
        });
        if manual {
            let text = format!("Farscreen {} is the newest version.", self.base.app.version);
            self.base.notices.add(NoticeLevel::Info, text, None);
        }
    }

    fn downloading(&self, version: &Version) {
        tracing::info!("downloading Farscreen {version}");
        let checked_at = self.now();
        self.set(|state| {
            state.info = UpdateInfo {
                version: Some(version.to_string()),
                percent: Some(0),
                checked_at,
                ..info(UpdateStatus::Downloading)
            };
        });
    }

    fn progress(&self, received: u64, total: u64) {
        let share = (received.min(total).saturating_mul(100)).checked_div(total);
        let percent = share.and_then(|p| u32::try_from(p).ok()).unwrap_or(100);
        let changed = {
            let state = self.state.borrow();
            state.info.status == UpdateStatus::Downloading && state.info.percent != Some(percent)
        };
        if changed {
            self.set(|state| state.info.percent = Some(percent));
        }
    }

    fn downloaded(&self, update: Downloaded) {
        tracing::info!("Farscreen {} is ready to install", update.version);
        let checked_at = self.now();
        self.set(|state| {
            state.manual = false;
            state.info = UpdateInfo {
                version: Some(update.version.to_string()),
                checked_at,
                ..info(UpdateStatus::Ready)
            };
            state.ready = Some(update);
        });
    }

    fn failed(&self, error: &UpdateError) {
        tracing::warn!("update: {}", causes(error));
        // An update that is already downloaded stays installable.
        if self.state.borrow().info.status == UpdateStatus::Ready {
            return;
        }
        let checked_at = self.now();
        let mut manual = false;
        self.set(|state| {
            manual = std::mem::take(&mut state.manual);
            state.info = UpdateInfo {
                error: Some(CHECK_FAILED.to_owned()),
                checked_at,
                ..info(UpdateStatus::Error)
            };
        });
        if manual {
            self.base
                .notices
                .add(NoticeLevel::Warning, CHECK_FAILED, None);
        }
    }
}

impl Drop for Updater {
    fn drop(&mut self) {
        self.close();
    }
}

/// The check and, when it finds something, the download. Holds the updater only between steps.
async fn run(
    me: Weak<Updater>,
    backend: Rc<dyn Backend>,
    current: Version,
    answered: oneshot::Sender<()>,
) {
    let found = backend.find(current).await;
    let Some(updater) = me.upgrade() else { return };
    let release = match found {
        Ok(Some(release)) => release,
        Ok(None) => return updater.up_to_date(),
        Err(error) => return updater.failed(&error),
    };
    updater.downloading(&release.version);
    drop(updater);
    let _ = answered.send(());
    let progress: Rc<dyn Fn(u64, u64)> = {
        let me = me.clone();
        Rc::new(move |received, total| {
            if let Some(updater) = me.upgrade() {
                updater.progress(received, total);
            }
        })
    };
    let result = backend.download(release, progress).await;
    let Some(updater) = me.upgrade() else { return };
    match result {
        Ok(update) => updater.downloaded(update),
        Err(error) => updater.failed(&error),
    }
}

fn automatic(me: &Weak<Updater>) {
    let Some(updater) = me.upgrade() else { return };
    if updater.base.store.settings().auto_update {
        updater.start(false);
    }
}

/// Waits until `at`, or for ever without one.
async fn until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => pending().await,
    }
}

fn info(status: UpdateStatus) -> UpdateInfo {
    UpdateInfo {
        status,
        version: None,
        percent: None,
        checked_at: None,
        error: None,
    }
}

/// An error with its causes, for the log.
fn causes(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}
