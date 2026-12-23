//! Linux: a found version is told, and "install" opens its release page. Whoever installed the
//! `.deb`, the `.rpm` or the `.tar.gz` installs the next one the same way.

use super::{Backend, Updater, info};
use crate::github::Release;
use farscreen_core::{Result, Task};
use farscreen_model::{UpdateInfo, UpdateStatus};
use std::future::ready;
use std::rc::Rc;
use tokio::sync::oneshot;

/// Nothing is under way when a version was found, and Farscreen may run for weeks: later checks
/// find newer versions.
pub(super) const READY_IS_FINAL: bool = false;
/// Ends "Farscreen 1.2.3 is the newest version": a newer release may have files for Windows only.
pub(super) const NEWEST_FOR: &str = " for Linux";

impl Updater {
    /// Nothing installs at the end of Farscreen on Linux: always false.
    pub fn finish_quit(&self) -> bool {
        false
    }

    /// Opens the page of the version that was found; without one it does nothing. Farscreen goes
    /// on running.
    pub(super) fn install_now(&self) -> Task<Result<()>> {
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
