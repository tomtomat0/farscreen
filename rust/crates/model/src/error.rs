use std::error::Error;

string_enum! {
    /// Why something failed. `FarscreenErrorCode` in TypeScript.
    pub enum ErrorCode {
        /// Could not connect, or timed out.
        Unreachable = "unreachable",
        /// A password or PIN is needed, see `Receiver::auth`.
        AuthRequired = "auth-required",
        /// Wrong password or PIN.
        AuthFailed = "auth-failed",
        /// The receiver or format is not supported.
        Unsupported = "unsupported",
        /// The receiver is in use and refused us.
        Busy = "busy",
        /// The receiver refused the request (bad format, HTTP 4xx or 5xx, SOAP fault).
        Rejected = "rejected",
        /// The receiver closed the connection.
        Closed = "closed",
        Cancelled = "cancelled",
        /// Bad input from the user or caller.
        Invalid = "invalid",
        Internal = "internal",
        /// The window or screen to capture disappeared while starting. Also: the desktop's dialog
        /// did not give one, or the desktop stopped sharing it.
        SourceGone = "source-gone",
    }
}

/// An error whose message is shown to the user as it is.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct FarscreenError {
    pub code: ErrorCode,
    pub message: String,
    pub source: Option<Box<dyn Error + Send + Sync>>,
}

impl FarscreenError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            source: None,
        }
    }

    pub fn with_source(mut self, source: impl Into<Box<dyn Error + Send + Sync>>) -> Self {
        self.source = Some(source.into());
        self
    }
}

/// `Internal` for every error that is not a [`FarscreenError`].
pub fn error_code(error: &(dyn Error + 'static)) -> ErrorCode {
    error
        .downcast_ref::<FarscreenError>()
        .map_or(ErrorCode::Internal, |e| e.code)
}
