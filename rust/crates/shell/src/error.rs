use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub enum ShellError {
    #[cfg(windows)]
    #[error("Windows refused: {0}")]
    Windows(#[from] windows::core::Error),
    #[cfg(windows)]
    #[error("WebView2Loader.dll is missing or broken next to the program: {0}")]
    Loader(windows::core::Error),
    #[cfg(windows)]
    #[error("the WebView2 runtime could not start: {0}")]
    WebView(windows::core::Error),
    /// The desktop or one of its libraries refused something, or is missing.
    #[cfg(target_os = "linux")]
    #[error("{what}: {detail}")]
    System { what: &'static str, detail: String },
    #[error("a page process stopped (kind {0})")]
    PageStopped(i32),
    #[error("a page could not be loaded (status {0})")]
    PageNotLoaded(i32),
    #[error("the tray icon could not be added")]
    TrayIcon,
    #[error("asset {0} is missing or unreadable")]
    Asset(String),
    #[error("could not create the folder {0}: {1}")]
    DataFolder(PathBuf, std::io::Error),
    #[error("the state snapshot is not valid: {0}")]
    State(#[from] serde_json::Error),
    #[error("{0:?} cannot be a global hotkey")]
    Hotkey(String),
    #[error("a shell already runs on this thread")]
    AlreadyRunning,
}

#[cfg(target_os = "linux")]
impl ShellError {
    pub(crate) fn system(what: &'static str, detail: impl ToString) -> Self {
        Self::System {
            what,
            detail: detail.to_string(),
        }
    }
}

pub type Result<T, E = ShellError> = std::result::Result<T, E>;
