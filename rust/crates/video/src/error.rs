#[cfg(windows)]
use windows::core::HRESULT;

pub type Result<T, E = VideoError> = std::result::Result<T, E>;

#[derive(Debug, Clone, thiserror::Error)]
pub enum VideoError {
    /// A Windows call failed; `what` names the step, for the log.
    #[cfg(windows)]
    #[error("{what}: {source}")]
    Windows {
        what: &'static str,
        source: windows::core::Error,
    },
    /// A call of the system or of one of its libraries failed; `what` names the step, for the log.
    #[cfg(target_os = "linux")]
    #[error("{what}: {detail}")]
    System { what: &'static str, detail: String },
    #[cfg_attr(windows, error("Windows cannot capture this screen or window"))]
    #[cfg_attr(
        target_os = "linux",
        error("this screen or window cannot be captured on this desktop")
    )]
    CaptureUnsupported,
    /// A part of the system that Farscreen needs is not there. The text names it, for the user too.
    #[cfg(target_os = "linux")]
    #[error("{0} has to be installed")]
    Missing(&'static str),
    /// The portal is there, but offers nothing, also after it was asked to start its part for this desktop.
    /// GNOME's portal stays like that after that part has crashed.
    #[cfg(target_os = "linux")]
    #[error("the desktop's part of the portal does not work")]
    Asleep,
    /// The portal is there, but took too long to answer. It can stand still for more than a minute.
    #[cfg(target_os = "linux")]
    #[error("the desktop's portal did not answer in time: {0}")]
    NoAnswer(String),
    /// Somebody said no in the desktop's own dialog.
    #[cfg(target_os = "linux")]
    #[error("sharing the screen was not allowed")]
    Refused,
    /// The desktop would have to open its dialog, and nobody has just asked for that. See
    /// [`portal::may_ask`](crate::portal::may_ask).
    #[cfg(target_os = "linux")]
    #[error("sharing the screen again needs the desktop's dialog")]
    NeedsDialog,
    /// The connection to the desktop's pictures broke, as when PipeWire is started again. The user
    /// has not stopped anything, so what was shared can be taken up again.
    #[cfg(target_os = "linux")]
    #[error("the connection to the pictures of the desktop broke: {0}")]
    Interrupted(String),
    #[error("the screen or window is gone")]
    SourceGone,
    #[error("the encoder {0} accepted no frames or returned none for too long")]
    EncoderStalled(String),
    /// There are encoders in software, but they did not answer in time. They only get that slow with the
    /// whole computer, so another try later helps.
    #[cfg(target_os = "linux")]
    #[error("the encoder {0} did not answer in time, so this computer is too busy")]
    Busy(String),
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
    #[cfg(windows)]
    pub fn hresult(&self) -> Option<HRESULT> {
        match self {
            Self::Windows { source, .. } => Some(source.code()),
            _ => None,
        }
    }

    /// The computer is too slow for its encoders at the moment.
    pub(crate) fn is_busy(&self) -> bool {
        #[cfg(windows)]
        return false;
        #[cfg(target_os = "linux")]
        return matches!(self, Self::Busy(_));
    }

    /// An encoder that says this will never work, however often it is asked. That is what NVIDIA's
    /// encoder answers on laptops where the card shows nothing.
    #[cfg(windows)]
    pub(crate) fn is_hopeless(&self) -> bool {
        self.hresult() == Some(windows::Win32::Foundation::E_UNEXPECTED)
    }

    /// No error of GStreamer means that. An encoder that cannot work here does not pass the test
    /// picture, so it is not in the list in the first place.
    #[cfg(target_os = "linux")]
    pub(crate) fn is_hopeless(&self) -> bool {
        false
    }
}

/// Names the step that failed, so that a bare HRESULT in a user's log means something.
pub(crate) trait Context<T> {
    fn context(self, what: &'static str) -> Result<T>;
}

#[cfg(windows)]
impl<T> Context<T> for windows::core::Result<T> {
    fn context(self, what: &'static str) -> Result<T> {
        self.map_err(|source| VideoError::Windows { what, source })
    }
}

#[cfg(target_os = "linux")]
impl<T, E: std::fmt::Display> Context<T> for std::result::Result<T, E> {
    fn context(self, what: &'static str) -> Result<T> {
        self.map_err(|err| VideoError::System {
            what,
            detail: err.to_string(),
        })
    }
}

/// For out parameters that stay empty although the call reported success.
impl<T> Context<T> for Option<T> {
    fn context(self, what: &'static str) -> Result<T> {
        #[cfg(windows)]
        return self.ok_or_else(|| VideoError::Windows {
            what,
            source: windows::Win32::Foundation::E_POINTER.into(),
        });
        #[cfg(target_os = "linux")]
        return self.ok_or_else(|| VideoError::System {
            what,
            detail: "there is none".into(),
        });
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
