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

#[cfg(doc)]
use crate::shell::ShellEvent;
use crate::{error::ShellError, hotkey::Hotkey, shell::WindowKind};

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
    HidePanel {
        /// The user closed it, and did not just use another window or end the program.
        by_user: bool,
    },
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
        /// Number of the browser that ended as a whole.
        browser_gone: Option<u64>,
    },
    #[cfg(windows)]
    BrowserGone {
        run: u64,
    },
    SetHotkeys {
        hotkeys: Vec<(u16, Hotkey)>,
        chosen: Vec<u16>,
    },
    Notify {
        title: String,
        text: String,
    },
    Quit,
    #[cfg(target_os = "linux")]
    Desktop(crate::desktop::Event),
    #[cfg(feature = "testing")]
    DevTools {
        window: WindowKind,
        method: String,
        params: String,
        done: DevToolsDone,
    },
}

/// Wakes the shell thread up; false when the system refused.
type Wake = Box<dyn Fn() -> bool + Send>;

/// Everything about the queue is behind one lock, so these always hold:
/// - `state_queued` is true exactly while a `StateChanged` is in `requests`;
/// - `woken` is true only from a successful post until the shell receives it, and every request that
///   arrives meanwhile is there when the shell looks.
#[derive(Default)]
struct Queue {
    requests: VecDeque<Request>,
    state_queued: bool,
    woken: bool,
    wake: Option<Wake>,
    closed: bool,
}

impl Queue {
    fn add(&mut self, request: Request) {
        self.requests.push_back(request);
        if !self.woken {
            // It only appends to a list of the system, so it is fine under the lock.
            self.woken = self.wake.as_ref().is_some_and(|wake| wake());
        }
    }
}

#[derive(Default)]
pub(crate) struct Shared {
    queue: Mutex<Queue>,
    /// Dialogs that keep the panel open although it lost the focus.
    pub dialogs: AtomicUsize,
    pub pinned: AtomicBool,
    pub panel_visible: AtomicBool,
    pub panel_active: AtomicBool,
    /// Window handles by `WindowKind`, 0 when there is none.
    pub windows: [AtomicIsize; 2],
    /// Where a second copy asks.
    #[cfg(target_os = "linux")]
    pub listening: Option<Arc<crate::instance::Listening>>,
}

impl Shared {
    pub fn attach(&self, wake: impl Fn() -> bool + Send + 'static) {
        self.lock().wake = Some(Box::new(wake));
    }

    /// From here on requests are dropped.
    pub fn detach(&self) {
        let left = {
            let mut queue = self.lock();
            queue.closed = true;
            queue.wake = None;
            take(&mut queue.requests)
        };
        // Not under the lock: a request may hold something that pushes another one when dropped.
        drop(left);
    }

    /// The wake-up arrived. Returns how many requests to run now; later ones send their own, so a
    /// handler that keeps adding requests cannot lock the message loop out.
    pub fn received(&self) -> usize {
        let mut queue = self.lock();
        queue.woken = false;
        queue.requests.len()
    }

    /// Requests wait but no wake-up is on its way, because the system refused it. That happens when the
    /// message queue is full, so the message loop has messages to handle and looks here after each.
    #[cfg(any(windows, test))]
    pub fn missed(&self) -> bool {
        let queue = self.lock();
        !queue.woken && !queue.requests.is_empty()
    }

    /// One at a time: a request may handle messages, and with them the next wake-up, before it is
    /// done. The requests behind it then still run in order.
    pub fn next(&self) -> Option<Request> {
        let mut queue = self.lock();
        let request = queue.requests.pop_front()?;
        if matches!(request, Request::StateChanged) {
            // Before the state is read, so a change from here on asks for another look.
            queue.state_queued = false;
        }
        Some(request)
    }

    pub fn push(&self, request: Request) {
        let mut queue = self.lock();
        if queue.closed {
            drop(queue);
            drop(request); // not under the lock, see `detach`
        } else {
            queue.add(request);
        }
    }

    fn push_state_changed(&self) {
        let mut queue = self.lock();
        if !queue.closed && !queue.state_queued {
            queue.state_queued = true;
            queue.add(Request::StateChanged);
        }
    }

    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Controls the shell from any thread. Calls return at once; the work happens on the shell thread.
#[derive(Clone, Default)]
pub struct ShellHandle(pub(crate) Arc<Shared>);

impl ShellHandle {
    #[cfg(target_os = "linux")]
    pub(crate) fn listening(listening: Option<Arc<crate::instance::Listening>>) -> Self {
        Self(Arc::new(Shared {
            listening,
            ..Shared::default()
        }))
    }

    /// The app state changed. The shell asks [`crate::ShellHandler::snapshot`] for it when it is
    /// ready, so a burst of changes costs one snapshot.
    pub fn state_changed(&self) {
        self.0.push_state_changed();
    }

    pub fn show_panel(&self) {
        self.0.push(Request::ShowPanel);
    }

    /// For the global shortcut; does what a click on the tray icon does.
    pub fn toggle_panel(&self) {
        self.0.push(Request::TogglePanel);
    }

    pub fn hide_panel(&self) {
        self.0.push(Request::HidePanel { by_user: false });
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

    /// The program is about to end, which can take seconds. From here on a copy that is started is
    /// not told that this one shows its panel. It waits for the end and takes over.
    #[cfg(target_os = "linux")]
    pub fn leave(&self) {
        if let Some(listening) = &self.0.listening {
            listening.leave();
        }
    }

    /// Replaces all global hotkeys, so two of them can also swap their keys. The ids are the app's
    /// own and come back in [`ShellEvent::Hotkey`] when one is pressed, and in
    /// [`ShellEvent::HotkeyRefused`] when another program already uses the keys.
    ///
    /// On Wayland the desktop decides, and may ask the user. So that no dialog comes up by itself, this
    /// asks only for what the desktop has taken before. The others wait for the user, who is told so
    /// once ([`ShellEvent::HotkeyWaits`]), and [`choose_hotkeys`](Self::choose_hotkeys) asks for them.
    pub fn set_hotkeys(&self, hotkeys: Vec<(u16, Hotkey)>) {
        self.choose_hotkeys(hotkeys, Vec::new());
    }

    /// The same after the user has chosen those with the ids in `chosen`, also the same keys again. A
    /// Wayland desktop is asked for these. Of the others the keys that it has count, not the ones here.
    pub fn choose_hotkeys(&self, hotkeys: Vec<(u16, Hotkey)>, chosen: Vec<u16>) {
        self.0.push(Request::SetHotkeys { hotkeys, chosen });
    }

    /// Shows a notification without a sound. A click on it opens the panel. Whether the user wants
    /// notifications is for the app to check. On Windows nothing is shown while there is no tray
    /// icon.
    pub fn notify(&self, title: impl Into<String>, text: impl Into<String>) {
        self.0.push(Request::Notify {
            title: title.into(),
            text: text.into(),
        });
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
            "app.hidePanel" => self.0.push(Request::HidePanel { by_user: true }),
            "app.setPanelPinned" => self.set_pinned(command["pinned"] == true, true),
            "app.openSettings" => {
                self.open_settings(command["section"].as_str().map(str::to_owned))
            }
            _ => return None,
        }
        Some(CommandResult::ok())
    }

    /// Raw HWND of an open window; on Linux its XID, and nothing on Wayland, where a window has no
    /// such number.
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

    /// Raw HWND, or XID on X11, to use as the owner of the dialog.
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

    fn drain(shell: &ShellHandle) -> Vec<Request> {
        std::iter::from_fn(|| shell.0.next()).collect()
    }

    #[test]
    fn every_command_gets_one_answer() {
        let shell = ShellHandle::default();
        Reply::to(shell.clone(), WindowKind::Panel, 1, 1).send(CommandResult::ok());
        drop(Reply::to(shell.clone(), WindowKind::Panel, 1, 2));
        Reply::ignored().send(CommandResult::ok());
        let answers: Vec<_> = drain(&shell)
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
        assert_eq!(drain(&shell).len(), 1);
        shell.state_changed();
        assert_eq!(drain(&shell).len(), 1);
    }

    /// A change that comes after the wake-up but before its request ran used to leave the flag set
    /// with nothing in the queue, and every later change was ignored.
    #[test]
    fn a_change_between_wake_up_and_request_is_not_the_last_one() {
        let shell = ShellHandle::default();
        shell.state_changed();
        shell.0.received();
        shell.state_changed();
        assert_eq!(drain(&shell).len(), 1);
        shell.state_changed();
        assert_eq!(drain(&shell).len(), 1);
    }

    #[test]
    fn one_wake_up_per_batch_and_a_refused_one_is_noticed() {
        let shell = ShellHandle::default();
        let (sent, accept) = (
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicBool::new(true)),
        );
        let (count, ok) = (sent.clone(), accept.clone());
        shell.0.attach(move || {
            count.fetch_add(1, SeqCst);
            ok.load(SeqCst)
        });
        shell.show_panel();
        shell.hide_panel();
        assert_eq!((sent.load(SeqCst), shell.0.missed()), (1, false));
        assert_eq!(shell.0.received(), 2);
        assert_eq!(drain(&shell).len(), 2);
        accept.store(false, SeqCst);
        shell.show_panel();
        assert!(shell.0.missed());
        accept.store(true, SeqCst);
        shell.hide_panel(); // the next one tries again
        assert_eq!((sent.load(SeqCst), shell.0.missed()), (3, false));
        assert_eq!(drain(&shell).len(), 2);
    }

    #[test]
    fn a_closed_shell_keeps_nothing() {
        let shell = ShellHandle::default();
        let reply = Reply::to(shell.clone(), WindowKind::Panel, 1, 1);
        shell.show_panel();
        shell.0.detach();
        drop(reply);
        shell.state_changed();
        shell.quit();
        assert!(shell.0.next().is_none());
    }

    /// Several threads push while one drains, with a third of the wake-ups refused. Nothing may get
    /// lost, stay behind or change its order, and the last state must be seen.
    #[test]
    fn stress() {
        const THREADS: u64 = 8;
        const EACH: u64 = 20_000;
        let shell = ShellHandle::default();
        let state = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let (wake, woken) = std::sync::mpsc::channel();
        let tries = AtomicUsize::new(0);
        shell
            .0
            .attach(move || !tries.fetch_add(1, SeqCst).is_multiple_of(3) && wake.send(()).is_ok());
        let producers: Vec<_> = (0..THREADS)
            .map(|thread| {
                let (shell, state) = (shell.clone(), state.clone());
                std::thread::spawn(move || {
                    for id in 0..EACH {
                        Reply::to(shell.clone(), WindowKind::Panel, thread, id)
                            .send(CommandResult::ok());
                        state.fetch_add(1, SeqCst);
                        shell.state_changed();
                    }
                })
            })
            .collect();
        let (mut next, mut seen) = ([0; THREADS as usize], 0);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while next.iter().sum::<u64>() < THREADS * EACH || seen < THREADS * EACH {
            assert!(
                std::time::Instant::now() < deadline,
                "stuck at {next:?}, {seen}"
            );
            // The message loop: a wake-up, or another message (here: some time) and then a look.
            let due = match woken.recv_timeout(std::time::Duration::from_millis(1)) {
                Ok(()) => true,
                Err(_) => shell.0.missed(),
            };
            for _ in 0..if due { shell.0.received() } else { 0 } {
                match shell.0.next() {
                    Some(Request::Answer { page, id, .. }) => {
                        assert_eq!(id, next[page as usize]);
                        next[page as usize] += 1;
                    }
                    Some(Request::StateChanged) => seen = state.load(SeqCst),
                    _ => break,
                }
            }
        }
        for producer in producers {
            assert!(producer.join().is_ok());
        }
        assert!(shell.0.next().is_none());
    }

    #[test]
    fn result_matches_the_interface() {
        let json =
            serde_json::to_string(&CommandResult::failed("invalid", "No.")).unwrap_or_default();
        assert_eq!(json, r#"{"ok":false,"error":"No.","errorCode":"invalid"}"#);
    }
}
