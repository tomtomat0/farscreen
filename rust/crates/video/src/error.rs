use windows::core::HRESULT;

pub type Result<T, E = VideoError> = std::result::Result<T, E>;

#[derive(Debug, Clone, thiserror::Error)]
pub enum VideoError {
    /// A Windows call failed; `what` names the step, for the log.
    #[error("{what}: {source}")]
    Windows {
        what: &'static str,
        source: windows::core::Error,
    },
    #[error("Windows cannot capture this screen or window")]
    CaptureUnsupported,
    #[error("the screen or window is gone")]
    SourceGone,
    #[error("the encoder {0} accepted no frames or returned none for too long")]
    EncoderStalled(String),
    #[error("no H.264 encoder works on this computer (last error: {0})")]
    NoEncoder(String),
    #[error("a worker thread could not be started: {0}")]
    Thread(String),
}

impl VideoError {
    pub fn hresult(&self) -> Option<HRESULT> {
        match self {
            Self::Windows { source, .. } => Some(source.code()),
            _ => None,
        }
    }
}

/// Names the step that failed, so that a bare HRESULT in a user's log means something.
pub(crate) trait Context<T> {
    fn context(self, what: &'static str) -> Result<T>;
}

impl<T> Context<T> for windows::core::Result<T> {
    fn context(self, what: &'static str) -> Result<T> {
        self.map_err(|source| VideoError::Windows { what, source })
    }
}

/// For out parameters that stay empty although the call reported success.
impl<T> Context<T> for Option<T> {
    fn context(self, what: &'static str) -> Result<T> {
        self.ok_or_else(|| VideoError::Windows {
            what,
            source: windows::Win32::Foundation::E_POINTER.into(),
        })
    }
}
