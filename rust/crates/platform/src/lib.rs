//! Virtual display, firewall check, remote input and other services of the system: keep-awake, the
//! sign-in entry, URLs, the file dialog and, on Windows, helper programs in a job object.
//!
//! Everything that changes the computer sits behind a seam (`seams.rs`); tests use fakes and
//! never run it.

#![deny(clippy::await_holding_refcell_ref)]

#[cfg(windows)]
mod classify;
#[cfg(windows)]
mod firewall;
mod input;
#[cfg(windows)]
mod job;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod scripts;
mod seams;
mod service;
#[cfg(windows)]
mod vdd;
#[cfg(windows)]
mod windows_calls;

#[cfg(test)]
mod tests;

pub use service::{Platform, PlatformDeps};

#[cfg(target_os = "linux")]
pub use linux::login::config_home;
#[cfg(target_os = "linux")]
use linux::real_seams;
#[cfg(windows)]
use windows_calls::real_seams;

use farscreen_core::Task;
use std::io;

/// Runs `work` on a thread of its own and waits for it without blocking the core thread. For
/// calls that may wait on the user or hang, which the blocking pool must not hold.
pub(crate) fn on_thread<T: Send + 'static>(
    name: &str,
    work: impl FnOnce() -> T + Send + 'static,
) -> Task<io::Result<T>> {
    let (done, result) = tokio::sync::oneshot::channel();
    let spawned = std::thread::Builder::new()
        .name(format!("farscreen-{name}"))
        .spawn(move || {
            let _ = done.send(work());
        });
    Box::pin(async move {
        spawned?;
        result
            .await
            .map_err(|_| io::Error::other("the helper thread broke"))
    })
}
