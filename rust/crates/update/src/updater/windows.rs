//! Windows: a found update is downloaded and installs when Farscreen quits.

use super::{Backend, Updater, causes, info};
use crate::github::{Downloaded, Release};
use crate::install::install;
use farscreen_core::{Result, Task};
use farscreen_model::{ErrorCode, FarscreenError, UpdateInfo, UpdateStatus};
use semver::Version;
use std::future::ready;
use std::rc::Rc;
use tokio::sync::oneshot;

/// A downloaded update waits for the end of Farscreen: nothing newer is looked for.
pub(super) const READY_IS_FINAL: bool = true;
/// Ends "Farscreen 1.2.3 is the newest version".
pub(super) const NEWEST_FOR: &str = "";

impl Updater {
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

    /// "Restart to update": without a ready update it does nothing, as before.
    pub(super) fn install_now(&self) -> Task<Result<()>> {
        if self.install_on_quit(true).is_ok() {
            (self.quit)();
        }
        Box::pin(ready(Ok(())))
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
}

/// Downloads what a check found. Holds the updater only between steps.
pub(super) async fn take(
    updater: Rc<Updater>,
    backend: Rc<dyn Backend>,
    release: Release,
    answered: oneshot::Sender<()>,
) {
    let me = updater.me.clone();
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
