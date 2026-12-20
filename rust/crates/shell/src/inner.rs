//! The shell thread: requests, window messages, tray, theme and what the two windows do.
//!
//! Window messages can arrive inside almost any Win32 or WebView2 call, so a method may be entered
//! again while another one runs. No `RefCell` borrow may therefore be held across such a call:
//! values are cloned or taken out first.

use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
    sync::atomic::Ordering::SeqCst,
    time::{Duration, Instant},
};

use serde_json::json;
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
        Graphics::Gdi::{CreateSolidBrush, DeleteObject, FillRect, HDC, InvalidateRect},
        UI::{
            HiDpi::GetDpiForWindow,
            Input::KeyboardAndMouse::{GetAsyncKeyState, ReleaseCapture, VK_MENU},
            Shell::{NIN_BALLOONUSERCLICK, NIN_SELECT, NINF_KEY},
            WindowsAndMessaging::*,
        },
    },
    core::w,
};

use crate::{
    assets::Assets,
    error::ShellError,
    handle::{Reply, Request, ShellHandle, WM_WAKE},
    hotkey::Registered,
    instance::WM_SHOW_REQUEST,
    menu::{Action, tray_menu},
    pages::{Browser, Leaving, Page, Settling},
    placement::{Rect, dragged_to, panel_bounds},
    power::Power,
    shell::{Apartment, Origin, ShellEvent, ShellHandler, ShellOptions, WindowKind},
    state::ThemeChoice,
    theme::Theme,
    tray::{Tray, point_from_wparam},
    win::{display_of, from_win, loword, on_some_display, post, window_rect},
};

/// Logical pixels, as in the Electron version.
const PANEL_SIZE: (f64, f64) = (400.0, 640.0);
const PANEL_MARGIN: f64 = 12.0;
const SETTINGS_MIN: (f64, f64) = (620.0, 440.0);
/// A click on the tray icon first blurs (hides) the open panel; that click must not reopen it.
const REOPEN_GUARD: Duration = Duration::from_millis(300);
/// Explorer sends NIN_KEYSELECT twice for the Enter key.
const KEY_REPEAT: Duration = Duration::from_millis(200);
const TRAY_RETRY: Duration = Duration::from_secs(5);
/// Longest wait for a browser that is still starting when the program ends; a slow PC right after
/// sign-in may need seconds. The tray icon is gone by then. The app ends the process 12 s after quit
/// was asked for, so a longer wait would not help.
const BROWSER_WAIT: Duration = Duration::from_secs(8);

/// shellapi.h: the icon was chosen with the keyboard.
const NIN_KEYSELECT: u32 = NIN_SELECT | NINF_KEY;
const WM_TRAY: u32 = WM_APP + 2;
/// WM_TRAY again, from our own queue. `instance` has WM_APP + 3.
const WM_TRAY_QUEUED: u32 = WM_APP + 4;
const TIMER_LINGER: usize = 1;
const TIMER_TRAY: usize = 2;
pub(crate) const TIMER_PAGES: usize = 3;
pub(crate) const TIMER_SETTLED: usize = 4;

pub(crate) struct Inner {
    pub assets: Rc<dyn Assets>,
    pub data_folder: PathBuf,
    pub dev: bool,
    linger: Duration,
    pub switches: String,
    take_focus: bool,
    pub page_class: Vec<u16>,
    pub handler: Box<dyn ShellHandler>,
    pub handle: ShellHandle,
    control: HWND,
    taskbar_created: u32,
    pub tray: Tray,
    hotkeys: Registered,
    power: Power,
    pub theme: Cell<Theme>,
    /// By `WindowKind`.
    pub pages: [RefCell<Option<Rc<Page>>>; 2],
    pub next_page: Cell<u64>,
    pub browser: RefCell<Browser>,
    /// Counts environments, so that each exit event finds its own.
    pub browser_run: Cell<u64>,
    pub leaving: RefCell<Vec<Leaving>>,
    pub settling: RefCell<Vec<Settling>>,
    /// Every WebView2 callback that is still to come holds a clone.
    pub awaited: Rc<()>,
    hidden_by_blur: Cell<Option<Instant>>,
    key_select: Cell<Option<Instant>>,
    /// Where the user dragged the pinned panel; it opens there again.
    moved_to: Cell<Option<(i32, i32)>>,
    placing: Cell<bool>,
    /// What the last `PanelVisible` said.
    told_visible: Cell<bool>,
    /// The message loop must end.
    pub ending: Cell<bool>,
    /// `shut_down` has begun.
    pub quitting: Cell<bool>,
    /// `end_session` was called.
    session_over: Cell<bool>,
    /// Last, so that COM ends after everything above.
    _com: Apartment,
}

impl Inner {
    pub fn new(
        options: ShellOptions,
        handler: Box<dyn ShellHandler>,
        control: HWND,
        page_class: Vec<u16>,
        com: Apartment,
    ) -> Self {
        let handle = ShellHandle::default();
        handle.0.pinned.store(options.pinned, SeqCst);
        let target = control.0 as isize;
        handle
            .0
            .attach(move || post(HWND(target as *mut _), WM_WAKE, 0, 0));
        Self {
            assets: Rc::from(options.assets),
            data_folder: options.data_folder,
            dev: options.dev,
            linger: options.linger,
            switches: options.browser_switches,
            take_focus: options.take_focus,
            page_class,
            handler,
            handle,
            control,
            // SAFETY: the name is a constant string.
            taskbar_created: unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) },
            tray: Tray::new(control, WM_TRAY),
            hotkeys: Registered::default(),
            power: Power::watch(control),
            theme: Cell::new(Theme::read(ThemeChoice::System)),
            pages: Default::default(),
            next_page: Cell::new(1),
            browser: RefCell::new(Browser::None),
            browser_run: Cell::new(0),
            leaving: RefCell::default(),
            settling: RefCell::default(),
            awaited: Rc::new(()),
            hidden_by_blur: Cell::new(None),
            key_select: Cell::new(None),
            moved_to: Cell::new(None),
            placing: Cell::new(false),
            told_visible: Cell::new(false),
            ending: Cell::new(false),
            quitting: Cell::new(false),
            session_over: Cell::new(false),
            _com: com,
        }
    }

    pub fn start(self: &Rc<Self>) {
        self.theme.get().apply_to_menus();
        self.refresh();
    }

    pub fn shut_down(self: &Rc<Self>) {
        self.quitting.set(true);
        self.handle.0.detach();
        // First what the user sees and other programs wait for; the rest may take a moment.
        self.tray.remove();
        self.hotkeys.replace(self.control, Vec::new());
        self.close_page(WindowKind::Panel);
        self.close_page(WindowKind::Settings);
        self.finish_callbacks();
        self.settling.take();
        self.leaving.take();
        // SAFETY: created on this thread.
        let _ = unsafe { DestroyWindow(self.control) };
    }

    /// A browser that is still starting is a suspended process, and WebView2 needs this thread to
    /// wake it up. Without this it would stay behind for ever.
    fn finish_callbacks(&self) {
        let deadline = Instant::now() + BROWSER_WAIT;
        while Rc::strong_count(&self.awaited) > 1 {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                tracing::warn!("the browser did not finish starting before the program ended");
                return;
            }
            let mut msg = MSG::default();
            // SAFETY: the usual message loop, with a time limit. `Shell::run` took WM_QUIT out.
            unsafe {
                MsgWaitForMultipleObjectsEx(
                    None,
                    left.as_millis() as u32 + 1,
                    QS_ALLINPUT,
                    MWMO_INPUTAVAILABLE,
                );
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        }
    }

    /// Ends the message loop; the rest happens when `Shell` is dropped.
    fn quit(&self) {
        // Later it would end a loop that this thread runs afterwards.
        if !self.quitting.get() {
            // The loop in which Windows moves or resizes a window swallows WM_QUIT, so `Shell::run`
            // looks at this too.
            self.ending.set(true);
            // SAFETY: all of them only concern this thread.
            unsafe {
                // The loop of an open tray menu would not end for a WM_QUIT.
                let _ = EndMenu();
                // Ends moving and resizing.
                let _ = ReleaseCapture();
                // Wakes the loop up when this message was sent and not posted.
                PostQuitMessage(0);
            }
        }
    }

    fn end_session(&self) {
        if !self.session_over.replace(true) {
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

    // -- requests and messages ------------------------------------------------------------------

    pub fn run_missed_requests(self: &Rc<Self>) {
        if self.handle.0.missed() {
            self.run_requests();
        }
    }

    fn run_requests(self: &Rc<Self>) {
        for _ in 0..self.handle.0.received() {
            let Some(request) = self.handle.0.next() else {
                return; // a nested call has run them
            };
            match request {
                Request::StateChanged => self.refresh(),
                Request::ShowPanel => self.show_panel(),
                Request::TogglePanel => self.toggle_panel(),
                Request::HidePanel => self.hide_panel(),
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
                            let failed = self.browser.borrow_mut().forget(Some(run));
                            drop(failed);
                        }
                        // A fresh one is created the next time the window is opened.
                        self.close_page(window);
                    }
                }
                Request::BrowserGone { run } => {
                    let gone: Vec<_> = self
                        .leaving
                        .borrow_mut()
                        .extract_if(.., |l| l.run == run)
                        .collect();
                    for browser in gone {
                        self.handler.event(ShellEvent::BrowserGone {
                            after: browser.since.elapsed(),
                        });
                    }
                }
                Request::SetHotkeys(hotkeys) => {
                    for (id, error) in self.hotkeys.replace(self.control, hotkeys) {
                        self.handler.event(ShellEvent::HotkeyRefused { id, error });
                    }
                }
                Request::Notify { title, text } => {
                    if let Err(error) = self.tray.balloon(&*self.assets, &title, &text) {
                        // Not worth a `Problem`, which the app may want to show as a notification.
                        tracing::warn!(%error, "a notification was not shown");
                    }
                }
                Request::Quit => self.quit(),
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

    pub fn window_message(
        self: &Rc<Self>,
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> Option<LRESULT> {
        if hwnd == self.control {
            return self.control_message(msg, wparam, lparam);
        }
        let Some(page) = self.open_pages().into_iter().find(|p| p.hwnd == hwnd) else {
            // Closed already, but WebView2 still needs the window. By default it would be destroyed.
            return (msg == WM_CLOSE).then_some(LRESULT(0));
        };
        let close = || match page.kind {
            WindowKind::Panel => self.hide_panel(),
            WindowKind::Settings => self.close_page(WindowKind::Settings),
        };
        match msg {
            // The close button, Alt+F4 and the taskbar come this way.
            WM_SYSCOMMAND if wparam.0 as u32 & 0xfff0 == SC_CLOSE => close(),
            // This one without the other comes from a program that wants this one to end. While a
            // window is visible, taskkill does not ask the control window.
            WM_CLOSE => {
                // In case the browser handles an Alt+F4 in its own way.
                // SAFETY: a plain query.
                if unsafe { GetAsyncKeyState(VK_MENU.0.into()) } < 0 {
                    close();
                } else {
                    self.quit();
                }
            }
            _ => return self.other_page_message(&page, msg, wparam, lparam),
        }
        Some(LRESULT(0))
    }

    fn other_page_message(
        self: &Rc<Self>,
        page: &Page,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> Option<LRESULT> {
        match page.kind {
            WindowKind::Panel => self.panel_message(page, msg, wparam),
            WindowKind::Settings => self.settings_message(page, msg, wparam, lparam),
        }
        .or_else(|| self.page_message(page, msg, wparam, lparam))
    }

    fn control_message(
        self: &Rc<Self>,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> Option<LRESULT> {
        match msg {
            // Installers, updaters and taskkill end a program by closing its windows.
            WM_CLOSE => self.quit(),
            // Only `shut_down` destroys it. Whoever else managed to must not leave a program without
            // a way to reach it.
            WM_DESTROY => self.quit(),
            WM_QUERYENDSESSION => return Some(LRESULT(1)),
            WM_ENDSESSION => {
                if wparam.0 != 0 {
                    self.end_session();
                }
            }
            _ if self.quitting.get() => return None,
            WM_WAKE => self.run_requests(),
            WM_SHOW_REQUEST => self.show_panel(),
            // Explorer may send this instead of posting it, and then it arrives inside any call to
            // Windows or WebView2, for example while the panel is being closed. So it waits its turn.
            WM_TRAY => {
                if !post(self.control, WM_TRAY_QUEUED, wparam.0, lparam.0) {
                    tracing::warn!("the message queue is full, a click on the tray icon is lost");
                }
            }
            WM_TRAY_QUEUED => match loword(lparam.0 as usize) {
                // The browser needs a moment to start, and the button is down for about 100 ms.
                WM_LBUTTONDOWN => self.prepare_panel(),
                NIN_SELECT => self.toggle_panel(),
                NIN_KEYSELECT => {
                    let now = Instant::now();
                    if self
                        .key_select
                        .replace(Some(now))
                        .is_none_or(|t| now - t > KEY_REPEAT)
                    {
                        self.toggle_panel();
                    }
                }
                NIN_BALLOONUSERCLICK => self.show_panel(),
                WM_CONTEXTMENU => self.show_menu(point_from_wparam(wparam.0)),
                _ => {}
            },
            WM_TIMER => {
                self.clear_timer(wparam.0); // every timer here fires once
                match wparam.0 {
                    TIMER_LINGER
                        if self
                            .page(WindowKind::Panel)
                            .is_some_and(|p| !p.visible.get()) =>
                    {
                        self.close_page(WindowKind::Panel)
                    }
                    TIMER_TRAY => self.refresh(),
                    TIMER_PAGES => self.start_views(),
                    TIMER_SETTLED => drop(self.settling.take()),
                    _ => {}
                }
            }
            WM_SETTINGCHANGE | WM_DISPLAYCHANGE | WM_DPICHANGED => {
                self.refresh();
                if let Some(page) = self
                    .page(WindowKind::Panel)
                    .filter(|p| p.visible.get() && self.moved_to.get().is_none())
                {
                    self.place_panel(&page);
                }
                return None;
            }
            WM_HOTKEY => {
                if let Some(id) = self.hotkeys.pressed(lparam.0) {
                    self.handler.event(ShellEvent::Hotkey(id));
                }
            }
            WM_POWERBROADCAST => {
                // SAFETY: the arguments of the message being handled.
                if let Some(event) = unsafe { self.power.message(wparam.0, lparam.0) } {
                    self.handler.event(event);
                }
                return Some(LRESULT(1));
            }
            _ if msg == self.taskbar_created => {
                self.tray.forget();
                self.refresh();
            }
            _ => return None,
        }
        Some(LRESULT(0))
    }

    fn panel_message(self: &Rc<Self>, page: &Page, msg: u32, wparam: WPARAM) -> Option<LRESULT> {
        match msg {
            WM_ACTIVATE => {
                let active = loword(wparam.0) != WA_INACTIVE;
                self.handle.0.panel_active.store(active, SeqCst);
                if !active
                    && page.visible.get()
                    && !self.handle.pinned()
                    && self.handle.0.dialogs.load(SeqCst) == 0
                {
                    self.hidden_by_blur.set(Some(Instant::now()));
                    self.hide_panel();
                }
                None
            }
            // Only a drag by the user ends here, not our own SetWindowPos.
            WM_EXITSIZEMOVE => {
                if self.handle.pinned()
                    && let Some(at) = window_rect(page.hwnd)
                {
                    self.moved_to.set(dragged_to(at, self.panel_target()));
                }
                None
            }
            _ => None,
        }
    }

    fn settings_message(
        self: &Rc<Self>,
        page: &Page,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> Option<LRESULT> {
        match msg {
            WM_GETMINMAXINFO => {
                // SAFETY: for this message lparam points to a MINMAXINFO that may be written to.
                unsafe {
                    let scale = f64::from(GetDpiForWindow(page.hwnd).max(96)) / 96.0;
                    let info = &mut *(lparam.0 as *mut MINMAXINFO);
                    info.ptMinTrackSize.x = (SETTINGS_MIN.0 * scale).round() as i32;
                    info.ptMinTrackSize.y = (SETTINGS_MIN.1 * scale).round() as i32;
                }
                Some(LRESULT(0))
            }
            WM_SIZE => {
                if page.visible.get()
                    && let Some(view) = page.view()
                {
                    view.set_visible(wparam.0 as u32 != SIZE_MINIMIZED);
                }
                None
            }
            _ => None,
        }
    }

    fn page_message(
        &self,
        page: &Page,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> Option<LRESULT> {
        match msg {
            WM_ERASEBKGND => {
                let mut area = RECT::default();
                // SAFETY: wparam is the device context to paint on, and the brush is deleted after use.
                unsafe {
                    GetClientRect(page.hwnd, &mut area).ok()?;
                    let brush = CreateSolidBrush(self.theme.get().background_colorref());
                    FillRect(HDC(wparam.0 as *mut _), &area, brush);
                    let _ = DeleteObject(brush.into());
                }
                return Some(LRESULT(1));
            }
            WM_DPICHANGED => {
                if !self.placing.get() {
                    // SAFETY: for this message lparam points to the suggested rectangle.
                    let suggested = from_win(unsafe { *(lparam.0 as *const RECT) });
                    self.set_bounds(page.hwnd, suggested);
                }
                return Some(LRESULT(0));
            }
            _ => {}
        }
        let view = page.view()?;
        match msg {
            WM_SIZE if wparam.0 as u32 != SIZE_MINIMIZED => {
                view.set_size(
                    loword(lparam.0 as usize) as i32,
                    loword(lparam.0 as usize >> 16) as i32,
                );
            }
            WM_MOVE => view.parent_moved(),
            WM_SETFOCUS => view.focus(),
            _ => return None,
        }
        Some(LRESULT(0))
    }

    // -- state, theme and tray ------------------------------------------------------------------

    /// Brings tray, theme and open pages up to date.
    fn refresh(self: &Rc<Self>) {
        if self.quitting.get() {
            return;
        }
        let state = match self.handler.tray_state() {
            Ok(state) => state,
            Err(e) => return self.problem(e),
        };
        let theme = Theme::read(state.settings.theme);
        if self.theme.replace(theme) != theme {
            theme.apply_to_menus();
            self.recolour(&theme);
        }
        let sending = state.live_sessions().next().is_some();
        match self
            .tray
            .update(&*self.assets, theme.dark_taskbar, sending, state.tooltip())
        {
            Ok(()) => {}
            Err(ShellError::TrayIcon) => {
                // At sign-in Explorer may not be ready yet.
                tracing::warn!("the tray icon was refused, trying again");
                self.set_timer(TIMER_TRAY, TRAY_RETRY);
            }
            Err(e) => self.problem(e),
        }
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

    fn recolour(&self, theme: &Theme) {
        for page in self.open_pages() {
            theme.apply_to_frame(page.hwnd);
            // SAFETY: repaints the whole window.
            let _ = unsafe { InvalidateRect(Some(page.hwnd), None, true) };
            if let Some(Err(e)) = page.view().map(|v| v.set_theme(theme)) {
                tracing::warn!(%e, "could not change the colours of a page");
            }
        }
    }

    /// Built when asked for, so it always shows the current devices and sessions.
    fn show_menu(self: &Rc<Self>, at: (i32, i32)) {
        let items = match self.handler.tray_state() {
            Ok(state) => tray_menu(&state),
            Err(e) => return self.problem(e),
        };
        match self.tray.popup(&items, at) {
            Ok(Some(Action::OpenPanel)) => self.show_panel(),
            Ok(Some(Action::Command(command))) => {
                self.handler
                    .command(Origin::Tray, command, Reply::ignored())
            }
            Ok(None) => {}
            Err(e) => self.problem(e),
        }
    }

    // -- panel ----------------------------------------------------------------------------------

    fn toggle_panel(self: &Rc<Self>) {
        if self
            .page(WindowKind::Panel)
            .is_some_and(|p| p.visible.get())
        {
            self.hide_panel();
        } else if self
            .hidden_by_blur
            .get()
            .is_none_or(|t| t.elapsed() > REOPEN_GUARD)
        {
            self.show_panel();
        }
    }

    /// Starts loading the panel without showing it. It is closed again when nobody opens it.
    fn prepare_panel(self: &Rc<Self>) {
        if self.page(WindowKind::Panel).is_none()
            && self.ensure_page(WindowKind::Panel, None).is_some()
        {
            self.set_timer(TIMER_LINGER, self.linger);
        }
    }

    fn show_panel(self: &Rc<Self>) {
        let now = Instant::now();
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
                Some((x, y)) => {
                    // SAFETY: moves our own window.
                    let _ = unsafe {
                        SetWindowPos(
                            page.hwnd,
                            None,
                            x,
                            y,
                            0,
                            0,
                            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                        )
                    };
                }
                None => self.place_panel(&page),
            }
            self.set_visible(&page, true);
            if page.ready.get() {
                page.send(&self.state_message());
            }
            // It has its background colour already, so the panel answers the click at once even while
            // the page still loads.
            Self::show_or_hide(&page);
            if !page.visible.get() {
                return; // hidden again by a message that came meanwhile
            }
            page.signal(json!({ "type": "shown" }));
            if page.painted.get() {
                page.send(r#"{"t":"shown"}"#);
            }
            self.tell_panel_visible();
        }
        self.focus(&page);
    }

    fn hide_panel(&self) {
        let Some(page) = self.page(WindowKind::Panel).filter(|p| p.visible.get()) else {
            return;
        };
        self.set_visible(&page, false);
        Self::show_or_hide(&page);
        if !page.visible.get() {
            self.set_timer(TIMER_LINGER, self.linger);
        }
        self.tell_panel_visible();
    }

    /// Brings the panel window in line with `visible`, also when a nested call changes that.
    fn show_or_hide(page: &Page) {
        loop {
            let visible = page.visible.get();
            let how = if visible { SW_SHOWNOACTIVATE } else { SW_HIDE };
            // SAFETY: our own window.
            let _ = unsafe { ShowWindow(page.hwnd, how) };
            if page.visible.get() == visible {
                return;
            }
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

    pub fn panel_target(&self) -> Rect {
        let tray = self.tray.rect();
        let Some((display, scale)) = display_of(tray) else {
            return Rect::new(0, 0, PANEL_SIZE.0 as i32, PANEL_SIZE.1 as i32);
        };
        let px = |v: f64| (v * scale).round() as i32;
        panel_bounds(
            tray,
            &display,
            (px(PANEL_SIZE.0), px(PANEL_SIZE.1)),
            px(PANEL_MARGIN),
        )
    }

    fn place_panel(&self, page: &Page) {
        let target = self.panel_target();
        // The size already fits the target display, so the suggestion of WM_DPICHANGED is ignored.
        let nested = self.placing.replace(true);
        self.set_bounds(page.hwnd, target);
        self.placing.set(nested);
    }

    /// The top of the panel, where it can be dragged, is on some display.
    fn reachable(&self, at: (i32, i32)) -> bool {
        on_some_display((at.0 + self.panel_target().width / 2, at.1 + 20))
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
        // SAFETY: shows our own window.
        unsafe {
            let how = if IsIconic(page.hwnd).as_bool() {
                SW_RESTORE
            } else {
                SW_SHOWNOACTIVATE
            };
            let _ = ShowWindow(page.hwnd, how);
        }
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
        // A nested call may change it again while WebView2 is at work.
        while let Some(view) = page.view() {
            let visible = page.visible.get();
            view.set_visible(visible);
            if page.visible.get() == visible {
                return;
            }
        }
    }

    fn focus(&self, page: &Page) {
        if self.take_focus {
            // SAFETY: our own window. Windows refuses when the user is busy elsewhere, which is right.
            let _ = unsafe { SetForegroundWindow(page.hwnd) };
        }
    }

    fn set_bounds(&self, hwnd: HWND, r: Rect) {
        // SAFETY: moves our own window.
        if let Err(e) = unsafe {
            SetWindowPos(
                hwnd,
                None,
                r.x,
                r.y,
                r.width,
                r.height,
                SWP_NOZORDER | SWP_NOACTIVATE,
            )
        } {
            tracing::warn!(%e, "could not move a window");
        }
    }

    pub fn set_timer(&self, id: usize, after: Duration) {
        let ms = u32::try_from(after.as_millis())
            .unwrap_or(USER_TIMER_MAXIMUM)
            .min(USER_TIMER_MAXIMUM);
        // SAFETY: without a callback the timer posts WM_TIMER to the control window.
        unsafe { SetTimer(Some(self.control), id, ms, None) };
    }

    pub fn stop_linger(&self) {
        self.clear_timer(TIMER_LINGER);
    }

    fn clear_timer(&self, id: usize) {
        // SAFETY: fails harmlessly when the timer is not set.
        let _ = unsafe { KillTimer(Some(self.control), id) };
    }
}
