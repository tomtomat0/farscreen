//! The shell thread: requests, tray, theme and what the two windows do. The messages, windows and
//! timers of the system are in the module of each system.
//!
//! Window messages can arrive inside almost any Win32 or WebView2 call, and GTK calls handlers from
//! inside its own functions, so a method may be entered again while another one runs. No `RefCell`
//! borrow may therefore be held across such a call: values are cloned or taken out first.

use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
    sync::atomic::Ordering::SeqCst,
    time::{Duration, Instant},
};

use serde_json::json;

use crate::{
    assets::Assets,
    error::ShellError,
    handle::{Reply, Request, ShellHandle},
    menu::Action,
    pages::Page,
    shell::{Origin, ShellEvent, ShellHandler, ShellOptions, WindowKind},
    state::ThemeChoice,
    theme::Theme,
};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
pub(crate) use self::linux::{System, TIMER_GONE};
#[cfg(windows)]
pub(crate) use self::windows::{System, TIMER_PAGES, TIMER_SETTLED};

/// Logical pixels, as in the Electron version.
const PANEL_SIZE: (f64, f64) = (400.0, 640.0);
const PANEL_MARGIN: f64 = 12.0;
pub(crate) const SETTINGS_MIN: (f64, f64) = (620.0, 440.0);
/// A click on the tray icon first blurs (hides) the open panel; that click must not reopen it.
const REOPEN_GUARD: Duration = Duration::from_millis(300);
const TIMER_LINGER: usize = 1;

pub(crate) struct Inner {
    pub assets: Rc<dyn Assets>,
    pub data_folder: PathBuf,
    pub dev: bool,
    linger: Duration,
    #[cfg(windows)]
    pub switches: String,
    pub take_focus: bool,
    pub handler: Box<dyn ShellHandler>,
    pub handle: ShellHandle,
    pub theme: Cell<Theme>,
    /// By `WindowKind`.
    pub pages: [RefCell<Option<Rc<Page>>>; 2],
    pub next_page: Cell<u64>,
    hidden_by_blur: Cell<Option<Instant>>,
    /// Where the user dragged the pinned panel; it opens there again.
    moved_to: Cell<Option<(i32, i32)>>,
    /// What the last `PanelVisible` said.
    told_visible: Cell<bool>,
    /// The message loop must end.
    pub ending: Cell<bool>,
    /// `shut_down` has begun.
    pub quitting: Cell<bool>,
    /// `end_session` was called.
    session_over: Cell<bool>,
    /// Last: on Windows COM ends with it.
    pub system: System,
}

impl Inner {
    pub fn new(options: ShellOptions, handler: Box<dyn ShellHandler>, system: System) -> Self {
        #[cfg(windows)]
        let handle = ShellHandle::default();
        #[cfg(target_os = "linux")]
        let handle = ShellHandle::listening(system.listening());
        handle.0.pinned.store(options.pinned, SeqCst);
        handle.0.attach(system.waker());
        Self {
            assets: Rc::from(options.assets),
            data_folder: options.data_folder,
            dev: options.dev,
            linger: options.linger,
            #[cfg(windows)]
            switches: options.browser_switches,
            take_focus: options.take_focus,
            handler,
            handle,
            theme: Cell::new(system.theme(ThemeChoice::System)),
            pages: Default::default(),
            next_page: Cell::new(1),
            hidden_by_blur: Cell::new(None),
            moved_to: Cell::new(None),
            told_visible: Cell::new(false),
            ending: Cell::new(false),
            quitting: Cell::new(false),
            session_over: Cell::new(false),
            system,
        }
    }

    fn end_session(&self) {
        if !self.session_over.replace(true) {
            #[cfg(target_os = "linux")]
            {
                self.handle.leave();
                self.system.begin_the_end();
            }
            self.handler.end_session();
            self.quit();
        }
    }

    pub fn problem(&self, error: ShellError) {
        tracing::error!(%error, "shell");
        self.handler.event(ShellEvent::Problem(error));
    }

    pub fn page(&self, kind: WindowKind) -> Option<Rc<Page>> {
        self.pages[kind as usize].borrow().clone()
    }

    /// False once the window was closed, even if another one of its kind is open.
    pub fn is_open(&self, page: &Page) -> bool {
        self.page(page.kind).is_some_and(|p| p.id == page.id)
    }

    pub fn open_pages(&self) -> Vec<Rc<Page>> {
        self.pages
            .iter()
            .filter_map(|p| p.borrow().clone())
            .collect()
    }

    // -- requests ---------------------------------------------------------------------------------

    fn run_requests(self: &Rc<Self>) {
        for _ in 0..self.handle.0.received() {
            let Some(request) = self.handle.0.next() else {
                return; // a nested call has run them
            };
            match request {
                Request::StateChanged => self.refresh(),
                Request::ShowPanel => self.show_panel(),
                Request::TogglePanel => self.toggle_panel(),
                Request::HidePanel { by_user } => {
                    self.hide_panel();
                    if by_user {
                        self.closed_by_user();
                    }
                }
                Request::OpenSettings(section) => self.open_settings(section),
                Request::SetPinned { pinned, remember } => {
                    if !pinned {
                        self.moved_to.set(None);
                    }
                    self.handler.event(ShellEvent::Pinned { pinned, remember });
                    self.refresh();
                }
                Request::Focus(kind) => {
                    if let Some(page) = self.page(kind).filter(|p| p.visible.get()) {
                        self.focus(&page);
                    }
                }
                Request::Answer {
                    window,
                    page,
                    id,
                    result,
                } => {
                    if let Some(page) = self.page(window).filter(|p| p.id == page) {
                        page.send(&json!({ "t": "answer", "id": id, "v": result }).to_string());
                    }
                }
                Request::PageFailed {
                    window,
                    page,
                    error,
                    browser_gone,
                } => {
                    if self.page(window).is_some_and(|p| p.id == page) {
                        self.problem(error);
                        if let Some(run) = browser_gone {
                            self.forget_browser(run);
                        }
                        // A fresh one is created the next time the window is opened.
                        self.close_page(window);
                    }
                }
                #[cfg(windows)]
                Request::BrowserGone { run } => self.browser_gone(run),
                Request::SetHotkeys { hotkeys, chosen } => {
                    for (id, error) in self.set_hotkeys(hotkeys, chosen) {
                        self.handler.event(ShellEvent::HotkeyRefused { id, error });
                    }
                }
                Request::Notify { title, text } => self.notify(title, text),
                Request::Quit => self.quit(),
                #[cfg(target_os = "linux")]
                Request::Desktop(event) => self.desktop_event(event),
                #[cfg(feature = "testing")]
                Request::DevTools {
                    window,
                    method,
                    params,
                    done,
                } => match self.page(window).and_then(|p| p.view()) {
                    Some(view) => {
                        if let Err(e) = view.devtools(&method, &params, move |r| {
                            done(r.map_err(|e| e.to_string()))
                        }) {
                            tracing::error!(%e, "DevTools call");
                        }
                    }
                    None => done(Err("no page".into())),
                },
            }
        }
    }

    /// What the user chose in the tray menu.
    fn choose(self: &Rc<Self>, action: Action) {
        match action {
            Action::OpenPanel => self.show_panel(),
            Action::Command(command) => {
                self.handler
                    .command(Origin::Tray, command, Reply::ignored())
            }
        }
    }

    // -- state and theme --------------------------------------------------------------------------

    /// Brings tray, theme and open pages up to date.
    fn refresh(self: &Rc<Self>) {
        if self.quitting.get() {
            return;
        }
        let state = match self.handler.tray_state() {
            Ok(state) => state,
            Err(e) => return self.problem(e),
        };
        let theme = self.read_theme(state.settings.theme);
        if self.theme.replace(theme) != theme {
            self.recolour(&theme);
        }
        self.update_tray(&state, &theme);
        let open: Vec<_> = self
            .open_pages()
            .into_iter()
            .filter(|p| p.ready.get() && p.visible.get())
            .collect();
        if !open.is_empty() {
            let message = self.state_message();
            open.iter().for_each(|p| p.send(&message));
        }
    }

    fn state_message(&self) -> String {
        format!(r#"{{"t":"state","v":{}}}"#, self.handler.snapshot())
    }

    // -- panel ----------------------------------------------------------------------------------

    fn toggle_panel(self: &Rc<Self>) {
        if let Some(page) = self.page(WindowKind::Panel).filter(|p| p.visible.get()) {
            if self.is_behind(&page) {
                self.show_panel();
            } else {
                self.hide_panel();
            }
        } else if self
            .hidden_by_blur
            .get()
            .is_none_or(|t| t.elapsed() > REOPEN_GUARD)
        {
            self.show_panel();
        }
    }

    fn show_panel(self: &Rc<Self>) {
        let now = Instant::now();
        #[cfg(target_os = "linux")]
        if self.waits_for_tray() {
            return;
        }
        let Some(page) = self.ensure_page(WindowKind::Panel, None) else {
            return;
        };
        if !page.visible.get() {
            self.clear_timer(TIMER_LINGER);
            page.requested.set(Some((now, !page.painted.get())));
            let kept = self
                .moved_to
                .get()
                .filter(|at| self.handle.pinned() && self.reachable(*at));
            self.moved_to.set(kept);
            match kept {
                Some(at) => self.move_to(&page, at),
                None => self.place_panel(&page),
            }
            self.set_visible(&page, true);
            if page.ready.get() {
                page.send(&self.state_message());
            }
            // It has its background colour already, so the panel answers the click at once even while
            // the page still loads.
            self.show_or_hide(&page);
            if !page.visible.get() {
                return; // hidden again by a message that came meanwhile
            }
            page.signal(json!({ "type": "shown" }));
            if page.painted.get() {
                page.send(r#"{"t":"shown"}"#);
            }
            self.tell_panel_visible();
        } else {
            #[cfg(target_os = "linux")]
            self.raise_open(&page);
        }
        self.focus(&page);
    }

    pub fn hide_panel(&self) {
        let Some(page) = self.page(WindowKind::Panel).filter(|p| p.visible.get()) else {
            return;
        };
        self.set_visible(&page, false);
        self.show_or_hide(&page);
        if !page.visible.get() {
            self.set_timer(TIMER_LINGER, self.linger);
        }
        self.tell_panel_visible();
    }

    /// Brings the panel window in line with `visible`, also when a nested call changes that.
    fn show_or_hide(&self, page: &Page) {
        loop {
            let visible = page.visible.get();
            self.show_window(page, visible);
            if page.visible.get() == visible {
                return;
            }
        }
    }

    /// The panel lost the focus.
    fn panel_left(self: &Rc<Self>, page: &Page) {
        if page.visible.get() && !self.handle.pinned() && self.handle.0.dialogs.load(SeqCst) == 0 {
            self.hidden_by_blur.set(Some(Instant::now()));
            self.hide_panel();
        }
    }

    /// The panel was hidden for as long as it keeps its page.
    fn linger_over(&self) {
        if self
            .page(WindowKind::Panel)
            .is_some_and(|p| !p.visible.get())
        {
            self.close_page(WindowKind::Panel);
        }
    }

    /// Reports changes only, so the events alternate and the last one is right, also after nested
    /// calls.
    pub fn tell_panel_visible(&self) {
        let visible = self.handle.panel_visible();
        if self.told_visible.replace(visible) != visible {
            self.handler.event(ShellEvent::PanelVisible(visible));
        }
    }

    /// The top of the panel, where it can be dragged, is on some display.
    fn reachable(&self, at: (i32, i32)) -> bool {
        self.on_some_display((at.0 + self.panel_target().width / 2, at.1 + 20))
    }

    // -- settings -------------------------------------------------------------------------------

    fn open_settings(self: &Rc<Self>, section: Option<String>) {
        let now = Instant::now();
        // The section becomes part of a URL.
        let section = section.filter(|s| s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'));
        let existing = self.page(WindowKind::Settings);
        let Some(page) = self.ensure_page(WindowKind::Settings, section.clone()) else {
            return;
        };
        match (existing, section) {
            (None, _) => page.requested.set(Some((now, true))),
            (Some(_), Some(section)) if page.ready.get() => {
                page.signal(json!({ "type": "section", "section": section }))
            }
            // Sent when the page asks for its first state. bridge.js keeps it until the settings are
            // on screen, which is later.
            (Some(_), Some(section)) => drop(page.section.replace(Some(section))),
            (Some(_), None) => {}
        }
        self.show_settings(&page);
        self.set_visible(&page, true);
        self.focus(&page);
    }

    // -- helpers --------------------------------------------------------------------------------

    fn set_visible(&self, page: &Page, visible: bool) {
        if !self.is_open(page) {
            return;
        }
        page.visible.set(visible);
        if page.kind == WindowKind::Panel {
            self.handle.0.panel_visible.store(visible, SeqCst);
        }
        // A nested call may change it again while the web engine is at work.
        while let Some(view) = page.view() {
            let visible = page.visible.get();
            view.set_visible(visible);
            if page.visible.get() == visible {
                return;
            }
        }
    }

    pub fn stop_linger(&self) {
        self.clear_timer(TIMER_LINGER);
    }
}
