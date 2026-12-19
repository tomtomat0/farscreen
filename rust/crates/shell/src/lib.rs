//! Tray icon, panel and settings windows.
//!
//! The shell owns one thread with a message loop ([`Shell::run`]). The app talks to it through a
//! [`ShellHandle`] from any thread, and the shell calls the app through a [`ShellHandler`]. The tray
//! alone needs a few megabytes: the pages run in WebView2, which starts when a window opens and is
//! closed with all its processes a while after the last one is hidden.
//!
//! # What the program around it must bring
//!
//! - **`WebView2Loader.dll` beside the exe.** Without it the tray works and opening a window reports
//!   [`ShellError::Loader`].
//! - **An application manifest with per-monitor DPI awareness v2.** [`Shell::new`] also asks for it,
//!   but Windows refuses once the process has created a window or asked for a DPI value, and then
//!   the panel is blurred and misplaced on scaled displays. Only the program's own crate can embed a
//!   manifest, so it is not done here:
//!
//!   ```xml
//!   <assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
//!     <application xmlns="urn:schemas-microsoft-com:asm.v3">
//!       <windowsSettings>
//!         <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
//!         <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
//!       </windowsSettings>
//!     </application>
//!   </assembly>
//!   ```
//!
//! # How it ends
//!
//! [`Shell::run`] returns after [`ShellHandle::quit`], and also when an installer, an updater or
//! `taskkill` closes the hidden control window. When Windows itself ends the session there is no time
//! for that: see [`ShellHandler::end_session`].

#[cfg(not(windows))]
compile_error!("farscreen-shell is for Windows only");

mod assets;
mod error;
mod handle;
mod hotkey;
mod icon;
mod inner;
mod instance;
mod menu;
mod pages;
mod placement;
mod power;
mod shell;
mod state;
mod theme;
mod tray;
mod webview;
mod win;

pub use assets::{Assets, EmbeddedAssets, FolderAssets};
pub use error::{Result, ShellError};
pub use handle::{CommandResult, DialogGuard, Reply, ShellHandle};
pub use hotkey::Hotkey;
pub use instance::{Instance, InstanceGuard, acquire_instance};
pub use menu::{Action, MenuItem, tray_menu};
pub use placement::{Display, Edge, Rect, panel_bounds, taskbar_edge};
pub use shell::{Origin, Shell, ShellEvent, ShellHandler, ShellOptions, WindowKind};
pub use state::{
    NamedSource, ThemeChoice, TrayQueue, TrayQueueItem, TrayReceiver, TraySession, TraySettings,
    TraySource, TrayState, TrayUpdate,
};
