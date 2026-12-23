//! Why a check, a download or the hand-over failed. The user always sees one sentence
//! ([`crate::CHECK_FAILED`]); the details go to the log.

use crate::manifest::{MANIFEST, ManifestError};
use farscreen_model::{ErrorCode, FarscreenError};
use farscreen_net::HttpError;
#[cfg(windows)]
use std::io;

/// Everything that can go wrong on the way from the feed to the installer.
#[derive(Debug, thiserror::Error)]
pub enum UpdateError {
    /// No connection, no answer in time, a refused redirect and the like.
    #[error("{what}")]
    Http {
        /// Which file was asked for.
        what: &'static str,
        /// What net reported.
        source: HttpError,
    },
    /// An answer other than 200 (404 for [`MANIFEST`] is not an error: that release is passed
    /// over).
    #[error("{what}: HTTP {status}")]
    Status {
        /// Which file was asked for.
        what: &'static str,
        /// The status code.
        status: u16,
    },
    /// [`MANIFEST`] cannot be used.
    #[error(transparent)]
    Manifest(#[from] ManifestError),
    /// [`MANIFEST`] names another version than its release.
    #[error("{} of {tag} names version {found}", MANIFEST)]
    WrongVersion {
        /// The tag of the release.
        tag: String,
        /// The version in its [`MANIFEST`].
        found: String,
    },
    /// The installer is larger or smaller than `latest.yml` says.
    #[cfg(windows)]
    #[error("the installer has {found} bytes instead of {expected}")]
    Size {
        /// From `latest.yml`.
        expected: u64,
        /// What came or what is on disk.
        found: u64,
    },
    /// The SHA-512 of the installer is not the one in `latest.yml`.
    #[cfg(windows)]
    #[error("the SHA-512 of the installer does not match")]
    Hash,
    /// No answer, or no byte of the installer, for a minute.
    #[cfg(windows)]
    #[error("the download stalled")]
    Stalled,
    /// Writing, reading or starting the installer.
    #[cfg(windows)]
    #[error("{what}")]
    Io {
        /// What was being done.
        what: &'static str,
        /// What Windows reported.
        source: io::Error,
    },
}

impl UpdateError {
    #[cfg(windows)]
    pub(crate) fn io(what: &'static str) -> impl FnOnce(io::Error) -> Self {
        move |source| Self::Io { what, source }
    }

    pub(crate) fn http(what: &'static str) -> impl FnOnce(HttpError) -> Self {
        move |source| Self::Http { what, source }
    }
}

impl From<UpdateError> for FarscreenError {
    fn from(error: UpdateError) -> Self {
        let code = match &error {
            UpdateError::Http { source, .. } if source.is_unreachable() => ErrorCode::Unreachable,
            #[cfg(windows)]
            UpdateError::Io { .. } => ErrorCode::Internal,
            _ => ErrorCode::Rejected,
        };
        FarscreenError::new(code, crate::CHECK_FAILED).with_source(error)
    }
}
