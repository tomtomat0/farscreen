//! The public side of the shell thread: options, the app's callbacks and the message loop.

use std::{cell::RefCell, path::PathBuf, rc::Rc, sync::Arc, time::Duration};

use serde_json::Value;

use crate::{
    assets::Assets,
    error::{Result, ShellError},
    handle::{Reply, ShellHandle},
    inner::Inner,
    state::TrayState,
};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
pub(crate) use self::linux::MainThread;
#[cfg(windows)]
pub(crate) use self::windows::Apartment;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WindowKind {
    Panel = 0,
    Settings = 1,
}

/// Who issued a command, see `CommandOrigin` in src/shared/commands.ts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Origin {
    Panel,
    Settings,
    Tray,
}

impl From<WindowKind> for Origin {
    fn from(window: WindowKind) -> Self {
        match window {
            WindowKind::Panel => Self::Panel,
            WindowKind::Settings => Self::Settings,
        }
    }
}

#[derive(Debug)]
pub enum ShellEvent {
    /// Only comes when it changed. [`ShellHandle::panel_visible`] has the state.
    PanelVisible(bool),
    /// `remember` is false when the pin is for this run only.
    Pinned { pinned: bool, remember: bool },
    /// A window that was asked for shows its content. `cold` when its page had to be loaded first.
    Painted {
        window: WindowKind,
        after: Duration,
        cold: bool,
    },
    /// The last browser process ended, this long after its last page was closed.
    BrowserGone { after: Duration },
    /// The computer goes to sleep when this returns, at the latest after about two seconds. Captures
    /// and encoders must have stopped by then, or they spin when it wakes up. On Linux it only comes
    /// where logind runs.
    Suspend,
    /// It is awake again; always after a `Suspend`.
    Resume,
    /// The display went off or on. It can be off for hours without the computer going to sleep.
    /// Windows only.
    DisplayOn(bool),
    /// A global hotkey was pressed, see [`ShellHandle::set_hotkeys`].
    Hotkey(u16),
    /// Mostly because another program uses the same keys. On Wayland also because the desktop has no
    /// shortcuts for programs, or the user said no, see [`ShellHandle::set_hotkeys`]. There the error is a `System` that can be shown to the user: `what`
    /// is the reason and `detail` mostly what helps, both parts of a sentence.
    HotkeyRefused { id: u16, error: ShellError },
    /// A Wayland desktop asks the user before it gives out a shortcut, and was not asked for this one
    /// yet. That starts when the user chooses it.
    HotkeyWaits(u16),
    /// A Wayland desktop has taken the hotkey with these keys, written as in the settings. The user may
    /// have picked others there than those that were asked for. On X11 only after a `HotkeyRefused`, when the
    /// hotkey works after all.
    HotkeyWorks { id: u16, keys: String },
    /// After a `HotkeyRefused` on Wayland: the hotkey goes on working with these keys from before.
    HotkeyKept { id: u16, keys: String },
    /// The hotkey does not work with its keys on Wayland, which the user was told before, perhaps in an
    /// earlier run.
    HotkeyOff(u16),
    /// Something did not work; the shell goes on.
    Problem(ShellError),
}

/// The app behind the shell. Every method runs on the shell thread and must not block. A panic in
/// one ends the program, as it cannot unwind through the system.
pub trait ShellHandler: 'static {
    /// The whole `AppState` as JSON, for the pages.
    fn snapshot(&self) -> Arc<str>;

    /// The part the tray needs. Called after every change, also while no page is open: override it
    /// when building the whole snapshot is expensive.
    fn tray_state(&self) -> Result<TrayState> {
        Ok(TrayState::from_json(&self.snapshot())?)
    }

    /// `command` is a `Command` of src/shared/commands.ts, not yet checked.
    fn command(&self, origin: Origin, command: Value, reply: Reply);

    fn event(&self, event: ShellEvent);

    /// The program is about to be ended: by the system, when the user signs out or shuts down, or by
    /// an installer that replaces it. On Linux also by SIGTERM, SIGINT or SIGHUP, or because the
    /// display server ended. Save everything before returning, within about three seconds. In the
    /// first case Windows ends the process as soon as this returns, or after five seconds, so code
    /// behind [`Shell::run`] may never run. In the second it does. On Linux it runs as long as the
    /// session waits for this process. Called at most once.
    fn end_session(&self);
}

pub struct ShellOptions {
    /// Names the window classes on Windows; the same name as in [`crate::acquire_instance`].
    pub instance_name: String,
    /// `assets/*.ico` and `ui/*`.
    pub assets: Box<dyn Assets>,
    /// Browser profile. Must not be shared with another program. On Linux the pages leave nothing on
    /// disk; only the shortcuts that a Wayland desktop knows are noted here.
    pub data_folder: PathBuf,
    /// DevTools, context menu and reload keys in the pages.
    pub dev: bool,
    pub pinned: bool,
    /// How long a hidden panel keeps its page for a quick second look.
    pub linger: Duration,
    /// Switches for the browser processes of WebView2.
    pub browser_switches: String,
    /// False for unattended runs, so that windows do not take the focus from the user.
    pub take_focus: bool,
    /// Linux only: open the panel at the start when the desktop shows no tray icons, as nothing else
    /// would then tell that Farscreen runs. Set it to false for a start that the user did not ask
    /// for, such as the one at sign-in.
    pub show_without_tray: bool,
    /// Linux only: ends the program in order when nothing behind [`Shell::run`] would run any more. Either
    /// the display is gone and GTK ends the process as soon as this returns, or the program has to end and
    /// GTK waits for something that never comes. May then come without
    /// [`end_session`](ShellHandler::end_session), on any thread, and on two at once. May block, and need
    /// not return.
    #[cfg(target_os = "linux")]
    pub finish: Arc<dyn Fn() + Send + Sync>,
}

impl ShellOptions {
    /// Drawing without the GPU takes about 40 MB less, and scrolling a small page costs no more
    /// processor time. The rest stops background traffic and features for foreign pages. Local
    /// network checks, not enforced for our thumbnails from 127.0.0.1 in runtime 159, would show a
    /// permission prompt.
    pub const BROWSER_SWITCHES: &str = "--disable-gpu \
        --disable-features=msSmartScreenProtection,msWebOOUI,msPdfOOUI,LocalNetworkAccessChecks \
        --disable-background-networking --disable-component-update --disable-sync --no-first-run";

    pub fn new(
        instance_name: impl Into<String>,
        assets: impl Assets,
        data_folder: impl Into<PathBuf>,
    ) -> Self {
        Self {
            instance_name: instance_name.into(),
            assets: Box::new(assets),
            data_folder: data_folder.into(),
            dev: false,
            pinned: false,
            linger: Duration::from_secs(60),
            browser_switches: Self::BROWSER_SWITCHES.into(),
            take_focus: true,
            show_without_tray: true,
            #[cfg(target_os = "linux")]
            finish: Arc::new(|| {}),
        }
    }
}

thread_local! {
    static CURRENT: RefCell<Option<Rc<Inner>>> = const { RefCell::new(None) };
}

/// The shell of this thread, for callbacks that the system and the web engine call without any
/// context.
pub(crate) fn current() -> Option<Rc<Inner>> {
    // try_with: a window may get its last messages while the thread is already ending.
    CURRENT.try_with(|c| c.borrow().clone()).ok().flatten()
}

/// Lives on the thread that created it.
pub struct Shell(Rc<Inner>);

impl Shell {
    pub fn handle(&self) -> ShellHandle {
        self.0.handle.clone()
    }
}

impl Drop for Shell {
    fn drop(&mut self) {
        self.0.shut_down();
        let last = CURRENT.take();
        drop(last);
    }
}
