//! What a release means on Linux: a page to open. Nothing is downloaded.

use super::{GitHub, Release};
use crate::error::UpdateError;
use crate::manifest::Manifest;
use semver::Version;
use std::path::PathBuf;

/// The page of the release, if it has packages for Linux. `releases` is the releases page.
pub(super) fn release(
    manifest: &Manifest,
    releases: &str,
    version: Version,
    tag: String,
) -> Result<Release, UpdateError> {
    manifest.check_packages()?;
    let page = format!("{releases}/tag/{tag}");
    Ok(Release { version, tag, page })
}

impl GitHub {
    /// `None`: there is no such folder on Linux.
    pub fn default_pending_dir() -> Option<PathBuf> {
        None
    }
}
