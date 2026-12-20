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
    /// A producer made a mistake, see [`FrameFeed`](crate::FrameFeed).
    #[error("a picture cannot be used: {0}")]
    BadPicture(&'static str),
    #[error("a worker thread could not be started: {0}")]
    Thread(String),
    /// A bug in this crate or in the callback of a pipeline.
    #[error("crashed in {0}")]
    Panicked(String),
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

/// Turns a panic into an error, so that it is reported at once instead of as a silent standstill.
pub(crate) fn catch<T>(what: &str, work: impl FnOnce() -> T) -> Result<T> {
    // Whatever was being changed is dropped by the callers after a panic, never used again.
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).map_err(|payload| {
        let text = payload
            .downcast_ref::<&str>()
            .map(|text| text.to_string())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "no message".into());
        VideoError::Panicked(format!("{what}: {text}"))
    })
}
