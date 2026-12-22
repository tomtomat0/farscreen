use farscreen_model::{ErrorCode, FarscreenError};
use windows::Win32::Foundation::E_POINTER;

pub(crate) type Result<T, E = CodecError> = std::result::Result<T, E>;

/// Everything that can go wrong here. Turns into a sentence for the user with `FarscreenError::from`.
#[derive(Debug, Clone, thiserror::Error)]
pub enum CodecError {
    /// A Windows call failed; `what` names the step, for the log.
    #[error("{what}: {source}")]
    Windows {
        /// The step.
        what: &'static str,
        /// What Windows said.
        source: windows::core::Error,
    },
    /// The file is not there or not readable.
    #[error("the file cannot be read: {0}")]
    File(String),
    /// Media Foundation is not there: Windows N without the Media Feature Pack. AIFF still
    /// opens, and media turns to ffmpeg for other files.
    #[error("Media Foundation is missing: {0}")]
    NoMediaFoundation(windows::core::Error),
    /// Nothing in the file can be decoded by this Windows. ffmpeg may be able to.
    #[error("no decoder for this file: {0}")]
    Unsupported(String),
    /// Windows gave no answer in time. The reader is of no use any more.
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
    fn user_text(&self) -> (ErrorCode, &'static str) {
        match self {
            Self::File(_) => (ErrorCode::Invalid, "The file could not be opened."),
            Self::NoMediaFoundation(_) => (ErrorCode::Unsupported, NO_MEDIA_FOUNDATION),
            Self::Unsupported(_) => (
                ErrorCode::Unsupported,
                "This file format cannot be played here.",
            ),
            Self::NoAnswer => (
                ErrorCode::Internal,
                "Reading the file took too long. It may be damaged, or its drive does not answer.",
            ),
            Self::Windows { source, .. } if is_disk_error(source) => {
                (ErrorCode::Internal, "Reading the file was interrupted.")
            }
            Self::Windows { .. } => (
                ErrorCode::Internal,
                "The file is damaged or uses a format that cannot be played.",
            ),
            Self::Parameters(_) | Self::Thread(_) | Self::Crashed => {
                (ErrorCode::Internal, "The file could not be played.")
            }
        }
    }
}

/// For Windows N, whose media features are an optional download.
pub(crate) const NO_MEDIA_FOUNDATION: &str = "This Windows has no media features. Install the Media Feature Pack in the Windows settings under Optional features, then restart the computer.";

/// Errors of the file system, unlike those of Media Foundation, are plain Windows errors.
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
pub(crate) trait Context<T> {
    fn context(self, what: &'static str) -> Result<T>;
}

impl<T> Context<T> for windows::core::Result<T> {
    fn context(self, what: &'static str) -> Result<T> {
        self.map_err(|source| CodecError::Windows { what, source })
    }
}

/// For out parameters that stay empty although the call reported success.
impl<T> Context<T> for Option<T> {
    fn context(self, what: &'static str) -> Result<T> {
        self.ok_or_else(|| CodecError::Windows {
            what,
            source: E_POINTER.into(),
        })
    }
}

#[cfg(test)]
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
