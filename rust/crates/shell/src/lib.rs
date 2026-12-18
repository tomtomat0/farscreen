//! Tray icon, panel and settings windows.
//!
//! The shell owns one thread with a message loop ([`Shell::run`]). The app talks to it through a
//! [`ShellHandle`] from any thread, and the shell calls the app through a [`ShellHandler`]. The tray
//! alone needs a few megabytes: the pages run in WebView2, which starts when a window opens and is
//! closed with all its processes a while after the last one is hidden.

#[cfg(not(windows))]
compile_error!("farscreen-shell is for Windows only");

mod assets;
mod error;
mod handle;
mod icon;
mod inner;
mod instance;
mod menu;
mod pages;
mod placement;
mod shell;
mod state;
mod theme;
mod tray;
mod webview;
mod win;

pub use assets::{Assets, EmbeddedAssets, FolderAssets};
pub use error::{Result, ShellError};
pub use handle::{CommandResult, DialogGuard, Reply, ShellHandle};
pub use instance::{Instance, InstanceGuard, acquire_instance};
pub use menu::{Action, MenuItem, tray_menu};
pub use placement::{Display, Edge, Rect, panel_bounds, taskbar_edge};
pub use shell::{Origin, Shell, ShellEvent, ShellHandler, ShellOptions, WindowKind};
pub use state::{
    NamedSource, ThemeChoice, TrayQueue, TrayQueueItem, TrayReceiver, TraySession, TraySettings,
    TraySource, TrayState, TrayUpdate,
};
