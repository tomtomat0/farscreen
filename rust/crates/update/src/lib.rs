//! Update check, download and hand-over to the installer (`ARCHITECTURE.md`, section 7).
//!
//! - [`Updater`]: the service of app. Checks by itself only while `autoUpdate` is on (off by
//!   default); "Check now" always works. On Windows a downloaded update installs when Farscreen
//!   quits.
//! - [`GitHub`]: the feed walk and the download alone, with only net and a folder, for the check
//!   that app runs first after starts that did not last.
//! - `install` (Windows): checks the downloaded file once more and starts it through a `Launcher`.
//! - [`channel`], [`feed`], [`manifest`]: the rules and the small readers behind them.
//!
//! On Linux nothing is downloaded or installed (`LINUX.md`, "Updates"): the updater tells that a
//! version is there and opens its release page, and the package manager or the user does the rest.
//! Once that has replaced the file of the running program, the updater offers to start the new one.

#![forbid(unsafe_code)]
#![deny(clippy::await_holding_refcell_ref)]

pub mod channel;
mod error;
pub mod feed;
mod github;
#[cfg(windows)]
mod install;
pub mod manifest;
#[cfg(target_os = "linux")]
mod program;
mod updater;

pub use error::UpdateError;
#[cfg(windows)]
pub use github::Downloaded;
pub use github::{FeedOptions, GitHub, Release};
#[cfg(windows)]
pub use install::{Launcher, SystemLauncher, install, installer_arguments};
#[cfg(target_os = "linux")]
pub use program::{OwnProgram, Program};
pub use updater::{CHECK_INTERVAL, FIRST_CHECK, UpdateDeps, Updater};

/// Shown in the state and as a warning after a manual check that failed.
pub const CHECK_FAILED: &str =
    "Farscreen could not check for updates. Check the internet connection and try again.";
