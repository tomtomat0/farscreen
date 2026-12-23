//! Linux: a found version is told, and "install" opens its release page. Whoever installed the
//! `.deb`, the `.rpm` or the `.tar.gz` installs the next one the same way. That replaces the file of
//! the running program and nothing else, so the user is then offered the start of the new one.

use super::{Backend, Updater, info};
use crate::github::Release;
use farscreen_core::{Result, Task, spawn_scoped};
use farscreen_model::{UpdateInfo, UpdateStatus};
use std::future::ready;
use std::rc::Rc;
use std::time::Duration;
use tokio::sync::oneshot;

/// Nothing is under way when a version was found, and Farscreen may run for weeks: later checks
/// find newer versions.
pub(super) const READY_IS_FINAL: bool = false;
/// Ends "Farscreen 1.2.3 is the newest version": a newer release may have files for Windows only.
pub(super) const NEWEST_FOR: &str = " for Linux";

/// Time between two looks at the program file.
const LOOK: Duration = Duration::from_secs(3);

impl Updater {
    /// Starts the new program after "Restart Farscreen". True when it did. Nothing installs here.
    pub fn finish_quit(&self) -> bool {
        let state = self.state.borrow();
        let Some(file) = state.replaced.as_deref().filter(|_| state.relaunch) else {
            return false;
        };
        let started = self.program.start(file);
        if let Err(error) = &started {
            tracing::error!("{} did not start: {error}", file.display());
        }
        started.is_ok()
    }

    /// Looks whether the file of this program was replaced, and goes on while `visible`.
    pub fn watch_program(&self, visible: bool) {
        self.look();
        let me = self.me.clone();
        let watch = visible.then(|| {
            spawn_scoped("program file", async move {
                loop {
                    tokio::time::sleep(LOOK).await;
                    let Some(me) = me.upgrade() else {
                        return Ok(());
                    };
                    me.look();
                }
            })
        });
        *self.watch.borrow_mut() = watch.filter(|_| !self.closed.get());
    }

    fn look(&self) {
        let replaced = self.program.replaced();
        if self.state.borrow().replaced != replaced {
            if replaced.is_some() {
                tracing::info!("another version of Farscreen was installed");
            }
            self.set(|state| state.replaced = replaced);
        }
    }

    /// Ends this copy and starts the new one when somebody has installed it. Otherwise opens the page
    /// of the version that was found, and Farscreen goes on running; without one it does nothing.
    pub(super) fn install_now(&self) -> Task<Result<()>> {
        if self.state.borrow().replaced.is_some() {
            self.state.borrow_mut().relaunch = true;
            (self.quit)();
            return Box::pin(ready(Ok(())));
        }
        let page = {
            let state = self.state.borrow();
            let found = state.info.status == UpdateStatus::Ready;
            state.page.clone().filter(|_| found)
        };
        match page {
            Some(page) => (self.open_page)(page),
            None => Box::pin(ready(Ok(()))),
        }
    }

    fn available(&self, release: Release) {
        let version = release.version.to_string();
        let checked_at = self.now();
        let mut news = false;
        self.set(|state| {
            state.manual = false;
            news = state.info.version.as_ref() != Some(&version);
            state.info = UpdateInfo {
                version: Some(version.clone()),
                checked_at,
                ..info(UpdateStatus::Ready)
            };
            state.page = Some(release.page);
        });
        if news {
            tracing::info!("Farscreen {version} is available");
        }
    }
}

/// Tells what a check found.
pub(super) async fn take(
    updater: Rc<Updater>,
    _backend: Rc<dyn Backend>,
    release: Release,
    _answered: oneshot::Sender<()>,
) {
    updater.available(release);
}
