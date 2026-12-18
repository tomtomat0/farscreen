use std::io;

#[derive(Debug, thiserror::Error)]
pub enum RtcError {
    #[error("no network address is available for the connection")]
    NoAddress,
    #[error("the connection needs a picture, sound or both")]
    NoMedia,
    #[error("the connection could not be set up: {0}")]
    Io(#[from] io::Error),
    #[error("Windows refused a resource for the connection: {0}")]
    Windows(#[from] windows::core::Error),
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum AudioError {
    #[error("computer sound is not available: {0}")]
    Device(#[from] windows::core::Error),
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

impl From<opus::Error> for AudioError {
    fn from(err: opus::Error) -> Self {
        Self::Opus(err.description())
    }
}
