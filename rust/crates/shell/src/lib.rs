//! Tray icon, panel and settings windows.
//!
//! The shell owns one thread with a message loop ([`Shell::run`]). The app talks to it through a
//! [`ShellHandle`] from any thread, and the shell calls the app through a [`ShellHandler`]. The tray
//! alone needs a few megabytes: the pages run in WebView2, or in WebKitGTK on Linux, which starts when a
//! window opens and is closed with all its processes a while after the last one is hidden.
//!
//! # What the program around it must bring on Windows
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
//! # On Linux
//!
//! - **Only a display is needed**, X11 or Wayland; without one [`Shell::new`] fails. Everything else of
//!   the desktop is reached over D-Bus by a thread of its own, with time limits, and may be missing:
//!   tray, notifications, standby, light or dark, and shortcuts on Wayland. GTK starts with the first
//!   window, on the thread of the shell, and stays with that thread. WebKitGTK 4.1 is loaded then; it
//!   is not linked, and where it is missing, opening a window reports [`ShellError::System`].
//! - **The panel** is a pop-up beside the tray icon on X11. On Wayland, where no program can place a
//!   window, and on desktops that show no tray icons, it is an ordinary window with a title bar, which
//!   stays open until it is closed.
//! - **Without a tray icon**, closing the last window does not quit, as devices may still be connected
//!   or shortcuts in use. Once per run a notification, or else a dialog, says that Farscreen goes on,
//!   that starting it again opens its window, and offers to quit. The panel also opens by itself at
//!   the start, see [`ShellOptions::show_without_tray`].
//! - **The desktop file must be called `app.farscreen.desktop`**, so that windows, notifications and
//!   portals find the name and icon of the program.
//!
//! # How it ends
//!
//! [`Shell::run`] returns after [`ShellHandle::quit`], and also when an installer, an updater or
//! `taskkill` closes the hidden control window. When Windows itself ends the session there is no time
//! for that: see [`ShellHandler::end_session`]. On Linux SIGTERM, SIGINT, SIGHUP, the session manager,
//! logind and the end of the display server all call that method, and then `run` returns.

#[cfg(not(any(windows, target_os = "linux")))]
compile_error!("farscreen-shell is for Windows and Linux only");

mod assets;
#[cfg(target_os = "linux")]
mod desktop;
#[cfg(target_os = "linux")]
mod display;
mod error;
mod handle;
mod hotkey;
mod icon;
mod inner;
mod instance;
mod menu;
#[cfg(target_os = "linux")]
mod message;
mod pages;
mod placement;
#[cfg(windows)]
mod power;
mod shell;
mod state;
mod theme;
#[cfg(windows)]
mod tray;
mod webview;
#[cfg(windows)]
mod win;

pub use assets::{Assets, EmbeddedAssets, FolderAssets};
pub use error::{Result, ShellError};
pub use handle::{CommandResult, DialogGuard, Reply, ShellHandle};
pub use hotkey::Hotkey;
pub use instance::{Instance, InstanceGuard, acquire_instance};
pub use menu::{Action, MenuItem, tray_menu};
#[cfg(target_os = "linux")]
pub use message::show_message;
pub use placement::{Display, Edge, Rect, panel_bounds, taskbar_edge};
pub use shell::{Origin, Shell, ShellEvent, ShellHandler, ShellOptions, WindowKind};
pub use state::{
    NamedSource, ThemeChoice, TrayQueue, TrayQueueItem, TrayReceiver, TraySession, TraySettings,
    TraySource, TrayState, TrayUpdate,
};
