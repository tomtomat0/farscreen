use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub enum ShellError {
    #[error("Windows refused: {0}")]
    Windows(#[from] windows::core::Error),
    #[error("WebView2Loader.dll is missing or broken next to the program: {0}")]
    Loader(windows::core::Error),
    #[error("the WebView2 runtime could not start: {0}")]
    WebView(windows::core::Error),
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

pub type Result<T, E = ShellError> = std::result::Result<T, E>;
