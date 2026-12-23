use farscreen_model::{ErrorCode, FarscreenError};
#[cfg(windows)]
use windows::Win32::Foundation::E_POINTER;

pub(crate) type Result<T, E = CodecError> = std::result::Result<T, E>;

/// Everything that can go wrong here. Turns into a sentence for the user with `FarscreenError::from`.
#[derive(Debug, Clone, thiserror::Error)]
pub enum CodecError {
    /// A Windows call failed; `what` names the step, for the log.
    #[cfg(windows)]
    #[error("{what}: {source}")]
    Windows {
        /// The step.
        what: &'static str,
        /// What Windows said.
        source: windows::core::Error,
    },
    /// A part of the system failed; `what` names the step, for the log.
    #[cfg(target_os = "linux")]
    #[error("{what}: {detail}")]
    System {
        /// The step.
        what: &'static str,
        /// What the system said.
        detail: String,
    },
    /// The file is not there or not readable.
    #[error("the file cannot be read: {0}")]
    File(String),
    /// Media Foundation is not there: Windows N without the Media Feature Pack. AIFF still
    /// opens, and media turns to ffmpeg for other files.
    #[cfg(windows)]
    #[error("Media Foundation is missing: {0}")]
    NoMediaFoundation(windows::core::Error),
    /// Nothing in the file can be decoded by this Windows, or it is not one of the few files that
    /// Linux reads without ffmpeg. ffmpeg may be able to.
    #[error("no decoder for this file: {0}")]
    Unsupported(String),
    /// The system gave no answer in time. The reader is of no use any more.
    #[error("no answer while reading the file")]
    NoAnswer,
    /// A bug of the caller.
    #[error("bad parameters: {0}")]
    Parameters(&'static str),
    /// Out of resources.
    #[error("a thread could not be started: {0}")]
    Thread(String),
    /// A bug in this crate.
    #[error("the file reader crashed")]
    Crashed,
}

impl CodecError {
    #[cfg(target_os = "linux")]
    pub(crate) fn system(what: &'static str, detail: impl ToString) -> Self {
        let detail = detail.to_string();
        Self::System { what, detail }
    }

    fn user_text(&self) -> (ErrorCode, &'static str) {
        match self {
            Self::File(_) => (ErrorCode::Invalid, "The file could not be opened."),
            #[cfg(windows)]
            Self::NoMediaFoundation(_) => (ErrorCode::Unsupported, NO_MEDIA_FOUNDATION),
            Self::Unsupported(_) => (
                ErrorCode::Unsupported,
                "This file format cannot be played here.",
            ),
            Self::NoAnswer => (
                ErrorCode::Internal,
                "Reading the file took too long. It may be damaged, or its drive does not answer.",
            ),
            #[cfg(windows)]
            Self::Windows { source, .. } if is_disk_error(source) => {
                (ErrorCode::Internal, "Reading the file was interrupted.")
            }
            #[cfg(windows)]
            Self::Windows { .. } => (
                ErrorCode::Internal,
                "The file is damaged or uses a format that cannot be played.",
            ),
            // Files do not get this far: ffmpeg plays them.
            #[cfg(target_os = "linux")]
            Self::System { .. } => (
                ErrorCode::Unsupported,
                "A part of GStreamer for sound or pictures is missing or does not work.",
            ),
            Self::Parameters(_) | Self::Thread(_) | Self::Crashed => {
                (ErrorCode::Internal, "The file could not be played.")
            }
        }
    }
}

/// For Windows N, whose media features are an optional download.
#[cfg(windows)]
pub(crate) const NO_MEDIA_FOUNDATION: &str = "This Windows has no media features. Install the Media Feature Pack in the Windows settings under Optional features, then restart the computer.";

/// Errors of the file system, unlike those of Media Foundation, are plain Windows errors.
#[cfg(windows)]
fn is_disk_error(error: &windows::core::Error) -> bool {
    const FACILITY_WIN32: u32 = 7;
    (error.code().0 as u32 >> 16) & 0x1fff == FACILITY_WIN32
}

impl From<CodecError> for FarscreenError {
    fn from(error: CodecError) -> Self {
        let (code, text) = error.user_text();
        FarscreenError::new(code, text).with_source(error)
    }
}

/// Names the step that failed, so that a bare HRESULT in a user's log means something.
#[cfg(windows)]
pub(crate) trait Context<T> {
    fn context(self, what: &'static str) -> Result<T>;
}

#[cfg(windows)]
impl<T> Context<T> for windows::core::Result<T> {
    fn context(self, what: &'static str) -> Result<T> {
        self.map_err(|source| CodecError::Windows { what, source })
    }
}

/// For out parameters that stay empty although the call reported success.
#[cfg(windows)]
impl<T> Context<T> for Option<T> {
    fn context(self, what: &'static str) -> Result<T> {
        self.ok_or_else(|| CodecError::Windows {
            what,
            source: E_POINTER.into(),
        })
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn a_missing_encoder_is_named() {
        let missing = CodecError::system("open the AAC encoder", "not there");
        assert_eq!(missing.to_string(), "open the AAC encoder: not there");
        let error = FarscreenError::from(missing);
        assert_eq!(error.code, ErrorCode::Unsupported);
        assert!(error.message.contains("GStreamer"), "{error}");
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use windows::Win32::Foundation::{ERROR_MOD_NOT_FOUND, ERROR_NETNAME_DELETED};
    use windows::Win32::Media::MediaFoundation::MF_E_INVALID_FILE_FORMAT;

    #[test]
    fn the_user_hears_whether_the_drive_or_the_file_failed() {
        let text = |source| {
            let error = CodecError::Windows {
                what: "read",
                source,
            };
            FarscreenError::from(error).to_string()
        };
        let drive = text(ERROR_NETNAME_DELETED.to_hresult().into());
        assert!(drive.contains("interrupted"), "{drive}");
        let file = text(MF_E_INVALID_FILE_FORMAT.into());
        assert!(file.contains("damaged"), "{file}");
    }

    #[test]
    fn windows_n_without_media_features_is_named() {
        let missing = CodecError::NoMediaFoundation(ERROR_MOD_NOT_FOUND.into());
        let error = FarscreenError::from(missing);
        assert_eq!(error.code, ErrorCode::Unsupported);
        assert!(error.message.contains("Media Feature Pack"), "{error}");
    }
}
