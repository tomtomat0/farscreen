use std::io;

/// What a call of the system says when it fails.
#[cfg(windows)]
pub(crate) type SystemError = windows::core::Error;

/// What a call of the system says when it fails.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, thiserror::Error)]
#[error("{what}: {detail}")]
pub(crate) struct SystemError {
    /// The step.
    pub what: &'static str,
    /// What the system said.
    pub detail: String,
}

pub(crate) type SystemResult<T> = Result<T, SystemError>;

#[cfg(target_os = "linux")]
impl SystemError {
    pub fn new(what: &'static str, detail: impl ToString) -> Self {
        Self {
            what,
            detail: detail.to_string(),
        }
    }

    /// The error of the call that failed just now.
    pub fn last(what: &'static str) -> Self {
        Self::new(what, io::Error::last_os_error())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RtcError {
    #[error("no network address is available for the connection")]
    NoAddress,
    #[error("the connection needs a picture, sound or both")]
    NoMedia,
    #[error("the connection could not be set up: {0}")]
    Io(#[from] io::Error),
    #[cfg(windows)]
    #[error("Windows refused a resource for the connection: {0}")]
    Windows(#[from] windows::core::Error),
    #[cfg(target_os = "linux")]
    #[error("the system refused a resource for the connection: {what}: {detail}")]
    System { what: &'static str, detail: String },
}

#[cfg(target_os = "linux")]
impl From<SystemError> for RtcError {
    fn from(err: SystemError) -> Self {
        Self::System {
            what: err.what,
            detail: err.detail,
        }
    }
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum AudioError {
    #[cfg(windows)]
    #[error("computer sound is not available: {0}")]
    Device(#[from] windows::core::Error),
    #[cfg(target_os = "linux")]
    #[error("computer sound is not available: {0}")]
    Device(String),
    #[error("the sound device uses an unsupported format ({0})")]
    Format(String),
    #[error("the sound capture did not start in time")]
    Timeout,
    #[error("the sound capture thread could not be started: {0}")]
    Thread(String),
    #[error("invalid sound parameters: {0}")]
    Parameters(&'static str),
    #[error("the Opus encoder failed: {0}")]
    Opus(&'static str),
}

#[cfg(target_os = "linux")]
impl From<SystemError> for AudioError {
    fn from(err: SystemError) -> Self {
        Self::Device(err.to_string())
    }
}

impl From<opus::Error> for AudioError {
    fn from(err: opus::Error) -> Self {
        Self::Opus(err.description())
    }
}
