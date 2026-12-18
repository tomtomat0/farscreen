//! The thread-safe side of the shell.

use std::{
    collections::VecDeque,
    mem::take,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, AtomicIsize, AtomicUsize, Ordering::SeqCst},
    },
};

use serde::Serialize;
use serde_json::Value;
use windows::Win32::{Foundation::HWND, UI::WindowsAndMessaging::WM_APP};

use crate::{error::ShellError, shell::WindowKind, win::post};

pub(crate) const WM_WAKE: u32 = WM_APP + 1;

/// `CommandResult` of src/shared/commands.ts.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandResult {
    pub ok: bool,
    /// Plain-language reason when not ok.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
}

impl CommandResult {
    pub fn ok() -> Self {
        Self {
            ok: true,
            ..Self::default()
        }
    }

    pub fn failed(code: &str, error: impl Into<String>) -> Self {
        Self {
            ok: false,
            error: Some(error.into()),
            error_code: Some(code.to_owned()),
        }
    }
}

#[cfg(feature = "testing")]
pub(crate) type DevToolsDone = Box<dyn FnOnce(Result<String, String>) + Send>;

pub(crate) enum Request {
    StateChanged,
    ShowPanel,
    TogglePanel,
    HidePanel,
    OpenSettings(Option<String>),
    SetPinned {
        pinned: bool,
        remember: bool,
    },
    Focus(WindowKind),
    Answer {
        window: WindowKind,
        page: u64,
        id: u64,
        result: CommandResult,
    },
    PageFailed {
        window: WindowKind,
        page: u64,
        error: ShellError,
        browser_gone: bool,
    },
    BrowserGone {
        run: u64,
    },
    Quit,
    #[cfg(feature = "testing")]
    DevTools {
        window: WindowKind,
        method: String,
        params: String,
        done: DevToolsDone,
    },
}

#[derive(Default)]
pub(crate) struct Shared {
    queue: Mutex<VecDeque<Request>>,
    /// The control window, 0 before and after the life of the shell.
    control: AtomicIsize,
    state_waiting: AtomicBool,
    /// Dialogs that keep the panel open although it lost the focus.
    pub dialogs: AtomicUsize,
    pub pinned: AtomicBool,
    pub panel_visible: AtomicBool,
    pub panel_active: AtomicBool,
    /// Window handles by `WindowKind`, 0 when there is none.
    pub windows: [AtomicIsize; 2],
}

impl Shared {
    pub fn attach(&self, control: HWND) {
        self.control.store(control.0 as isize, SeqCst);
    }

    pub fn detach(&self) {
        self.control.store(0, SeqCst);
        self.lock().clear();
    }

    pub fn take(&self) -> VecDeque<Request> {
        self.state_waiting.store(false, SeqCst);
        take(&mut *self.lock())
    }

    pub fn push(&self, request: Request) {
        let control = self.control.load(SeqCst);
        let first = {
            let mut queue = self.lock();
            queue.push_back(request);
            queue.len() == 1
        };
        // One wake-up empties the whole queue.
        if first && control != 0 {
            post(HWND(control as *mut _), WM_WAKE, 0, 0);
        }
    }

    fn lock(&self) -> MutexGuard<'_, VecDeque<Request>> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Controls the shell from any thread. Calls return at once; the work happens on the shell thread.
#[derive(Clone, Default)]
pub struct ShellHandle(pub(crate) Arc<Shared>);

impl ShellHandle {
    /// The app state changed. The shell asks [`crate::ShellHandler::snapshot`] for it when it is
    /// ready, so a burst of changes costs one snapshot.
    pub fn state_changed(&self) {
        if !self.0.state_waiting.swap(true, SeqCst) {
            self.0.push(Request::StateChanged);
        }
    }

    pub fn show_panel(&self) {
        self.0.push(Request::ShowPanel);
    }

    /// For the global shortcut; does what a click on the tray icon does.
    pub fn toggle_panel(&self) {
        self.0.push(Request::TogglePanel);
    }

    pub fn hide_panel(&self) {
        self.0.push(Request::HidePanel);
    }

    pub fn open_settings(&self, section: Option<String>) {
        self.0.push(Request::OpenSettings(section));
    }

    /// `remember: false` pins for this run only and leaves the user's saved choice alone.
    pub fn set_pinned(&self, pinned: bool, remember: bool) {
        // Already visible in the snapshot that follows the command.
        self.0.pinned.store(pinned, SeqCst);
        self.0.push(Request::SetPinned { pinned, remember });
    }

    pub fn pinned(&self) -> bool {
        self.0.pinned.load(SeqCst)
    }

    pub fn panel_visible(&self) -> bool {
        self.0.panel_visible.load(SeqCst)
    }

    pub fn quit(&self) {
        self.0.push(Request::Quit);
    }

    /// Hold the guard while a system dialog is open for `window`, so that the panel does not hide
    /// itself. The window gets the focus back afterwards.
    pub fn dialog(&self, window: Option<WindowKind>) -> DialogGuard {
        let parent = window.filter(|w| *w == WindowKind::Settings || self.panel_visible());
        DialogGuard::new(self.clone(), parent)
    }

    /// The same for work that brings up a prompt of its own (the UAC prompt of an elevated helper).
    /// Only the panel gets the focus back, and only when it had it.
    pub fn system_prompt(&self) -> DialogGuard {
        DialogGuard::new(
            self.clone(),
            self.0
                .panel_active
                .load(SeqCst)
                .then_some(WindowKind::Panel),
        )
    }

    /// Runs the commands that only concern windows; `None` for any other command.
    pub fn run_window_command(&self, command: &Value) -> Option<CommandResult> {
        match command["type"].as_str()? {
            "app.hidePanel" => self.hide_panel(),
            "app.setPanelPinned" => self.set_pinned(command["pinned"] == true, true),
            "app.openSettings" => {
                self.open_settings(command["section"].as_str().map(str::to_owned))
            }
            _ => return None,
        }
        Some(CommandResult::ok())
    }

    /// Raw HWND of an open window.
    pub fn window(&self, window: WindowKind) -> Option<isize> {
        Some(self.0.windows[window as usize].load(SeqCst)).filter(|h| *h != 0)
    }

    #[cfg(feature = "testing")]
    pub fn devtools(
        &self,
        window: WindowKind,
        method: &str,
        params: &str,
        done: impl FnOnce(Result<String, String>) + Send + 'static,
    ) {
        self.0.push(Request::DevTools {
            window,
            method: method.into(),
            params: params.into(),
            done: Box::new(done),
        });
    }
}

pub struct DialogGuard {
    handle: ShellHandle,
    parent: Option<WindowKind>,
}

impl DialogGuard {
    fn new(handle: ShellHandle, parent: Option<WindowKind>) -> Self {
        handle.0.dialogs.fetch_add(1, SeqCst);
        Self { handle, parent }
    }

    /// Raw HWND to use as the owner of the dialog.
    pub fn parent(&self) -> Option<isize> {
        self.parent.and_then(|w| self.handle.window(w))
    }
}

impl Drop for DialogGuard {
    fn drop(&mut self) {
        self.handle.0.dialogs.fetch_sub(1, SeqCst);
        if let Some(window) = self.parent {
            self.handle.0.push(Request::Focus(window));
        }
    }
}

/// Answers one command. Can be moved to another thread; dropping it without an answer tells the
/// page that the command failed.
pub struct Reply(Option<ReplyTo>);

struct ReplyTo {
    shell: ShellHandle,
    window: WindowKind,
    page: u64,
    id: u64,
}

impl Reply {
    pub(crate) fn to(shell: ShellHandle, window: WindowKind, page: u64, id: u64) -> Self {
        Self(Some(ReplyTo {
            shell,
            window,
            page,
            id,
        }))
    }

    /// For commands nobody waits for.
    pub(crate) fn ignored() -> Self {
        Self(None)
    }

    pub fn send(mut self, result: CommandResult) {
        self.answer(result);
    }

    fn answer(&mut self, result: CommandResult) {
        if let Some(ReplyTo {
            shell,
            window,
            page,
            id,
        }) = self.0.take()
        {
            shell.0.push(Request::Answer {
                window,
                page,
                id,
                result,
            });
        }
    }
}

impl Drop for Reply {
    fn drop(&mut self) {
        self.answer(CommandResult::failed("internal", "That did not work."));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_command_gets_one_answer() {
        let shell = ShellHandle::default();
        Reply::to(shell.clone(), WindowKind::Panel, 1, 1).send(CommandResult::ok());
        drop(Reply::to(shell.clone(), WindowKind::Panel, 1, 2));
        Reply::ignored().send(CommandResult::ok());
        let answers: Vec<_> = shell
            .0
            .take()
            .into_iter()
            .map(|r| match r {
                Request::Answer { id, result, .. } => (id, result.ok),
                _ => (0, false),
            })
            .collect();
        assert_eq!(answers, [(1, true), (2, false)]);
    }

    #[test]
    fn bursts_of_changes_are_one_request() {
        let shell = ShellHandle::default();
        (0..5).for_each(|_| shell.state_changed());
        assert_eq!(shell.0.take().len(), 1);
        shell.state_changed();
        assert_eq!(shell.0.take().len(), 1);
    }

    #[test]
    fn result_matches_the_interface() {
        let json =
            serde_json::to_string(&CommandResult::failed("invalid", "No.")).unwrap_or_default();
        assert_eq!(json, r#"{"ok":false,"error":"No.","errorCode":"invalid"}"#);
    }
}
