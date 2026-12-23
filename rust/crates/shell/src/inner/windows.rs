//! Window messages, the tray and the two windows on Windows.

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::atomic::Ordering::SeqCst,
    time::{Duration, Instant},
};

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

use super::{Inner, PANEL_MARGIN, PANEL_SIZE, SETTINGS_MIN, TIMER_LINGER};
use crate::{
    error::ShellError,
    hotkey::{Hotkey, Registered},
    instance::WM_SHOW_REQUEST,
    menu::tray_menu,
    pages::{Browser, Leaving, Page, Settling},
    placement::{Rect, dragged_to, panel_bounds},
    power::Power,
    shell::{Apartment, ShellEvent, WindowKind},
    state::{ThemeChoice, TrayState},
    theme::Theme,
    tray::{Tray, point_from_wparam},
    win::{WM_WAKE, display_of, from_win, loword, on_some_display, post, window_rect},
};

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
const TIMER_TRAY: usize = 2;
pub(crate) const TIMER_PAGES: usize = 3;
pub(crate) const TIMER_SETTLED: usize = 4;

pub(crate) struct System {
    pub page_class: Vec<u16>,
    control: HWND,
    taskbar_created: u32,
    pub tray: Tray,
    hotkeys: Registered,
    power: Power,
    pub browser: RefCell<Browser>,
    /// Counts environments, so that each exit event finds its own.
    pub browser_run: Cell<u64>,
    pub leaving: RefCell<Vec<Leaving>>,
    pub settling: RefCell<Vec<Settling>>,
    /// Every WebView2 callback that is still to come holds a clone.
    pub awaited: Rc<()>,
    key_select: Cell<Option<Instant>>,
    placing: Cell<bool>,
    /// Last, so that COM ends after everything above.
    _com: Apartment,
}

impl System {
    pub fn new(control: HWND, page_class: Vec<u16>, com: Apartment) -> Self {
        Self {
            page_class,
            control,
            // SAFETY: the name is a constant string.
            taskbar_created: unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) },
            tray: Tray::new(control, WM_TRAY),
            hotkeys: Registered::default(),
            power: Power::watch(control),
            browser: RefCell::new(Browser::None),
            browser_run: Cell::new(0),
            leaving: RefCell::default(),
            settling: RefCell::default(),
            awaited: Rc::new(()),
            key_select: Cell::new(None),
            placing: Cell::new(false),
            _com: com,
        }
    }

    /// Posts WM_WAKE to the control window.
    pub fn waker(&self) -> impl Fn() -> bool + Send + 'static {
        let target = self.control.0 as isize;
        move || post(HWND(target as *mut _), WM_WAKE, 0, 0)
    }

    pub fn theme(&self, choice: ThemeChoice) -> Theme {
        Theme::read(choice)
    }
}

impl Inner {
    pub fn start(self: &Rc<Self>) {
        self.theme.get().apply_to_menus();
        self.refresh();
    }

    pub fn shut_down(self: &Rc<Self>) {
        self.quitting.set(true);
        self.handle.0.detach();
        // First what the user sees and other programs wait for; the rest may take a moment.
        self.system.tray.remove();
        self.system.hotkeys.replace(self.system.control, Vec::new());
        self.close_page(WindowKind::Panel);
        self.close_page(WindowKind::Settings);
        self.finish_callbacks();
        self.system.settling.take();
        self.system.leaving.take();
        // SAFETY: created on this thread.
        let _ = unsafe { DestroyWindow(self.system.control) };
    }

    /// A browser that is still starting is a suspended process, and WebView2 needs this thread to
    /// wake it up. Without this it would stay behind for ever.
    fn finish_callbacks(&self) {
        let deadline = Instant::now() + BROWSER_WAIT;
        while Rc::strong_count(&self.system.awaited) > 1 {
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
    pub(super) fn quit(&self) {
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

    // -- messages ---------------------------------------------------------------------------------

    pub fn run_missed_requests(self: &Rc<Self>) {
        if self.handle.0.missed() {
            self.run_requests();
        }
    }

    pub(super) fn browser_gone(&self, run: u64) {
        let gone: Vec<_> = self
            .system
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

    pub fn window_message(
        self: &Rc<Self>,
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> Option<LRESULT> {
        if hwnd == self.system.control {
            return self.control_message(msg, wparam, lparam);
        }
        let Some(page) = self
            .open_pages()
            .into_iter()
            .find(|p| p.window.hwnd == hwnd)
        else {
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
                if !post(self.system.control, WM_TRAY_QUEUED, wparam.0, lparam.0) {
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
                        .system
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
                    TIMER_LINGER => self.linger_over(),
                    TIMER_TRAY => self.refresh(),
                    TIMER_PAGES => self.start_views(),
                    TIMER_SETTLED => drop(self.system.settling.take()),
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
                if let Some(id) = self.system.hotkeys.pressed(lparam.0) {
                    self.handler.event(ShellEvent::Hotkey(id));
                }
            }
            WM_POWERBROADCAST => {
                // SAFETY: the arguments of the message being handled.
                if let Some(event) = unsafe { self.system.power.message(wparam.0, lparam.0) } {
                    self.handler.event(event);
                }
                return Some(LRESULT(1));
            }
            _ if msg == self.system.taskbar_created => {
                self.system.tray.forget();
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
                if !active {
                    self.panel_left(page);
                }
                None
            }
            // Only a drag by the user ends here, not our own SetWindowPos.
            WM_EXITSIZEMOVE => {
                if self.handle.pinned()
                    && let Some(at) = window_rect(page.window.hwnd)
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
                    let scale = f64::from(GetDpiForWindow(page.window.hwnd).max(96)) / 96.0;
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
                    GetClientRect(page.window.hwnd, &mut area).ok()?;
                    let brush = CreateSolidBrush(self.theme.get().background_colorref());
                    FillRect(HDC(wparam.0 as *mut _), &area, brush);
                    let _ = DeleteObject(brush.into());
                }
                return Some(LRESULT(1));
            }
            WM_DPICHANGED => {
                if !self.system.placing.get() {
                    // SAFETY: for this message lparam points to the suggested rectangle.
                    let suggested = from_win(unsafe { *(lparam.0 as *const RECT) });
                    self.set_bounds(page.window.hwnd, suggested);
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

    // -- theme, tray and hotkeys ------------------------------------------------------------------

    pub(super) fn read_theme(&self, choice: ThemeChoice) -> Theme {
        Theme::read(choice)
    }

    pub(super) fn update_tray(&self, state: &TrayState, theme: &Theme) {
        let sending = state.live_sessions().next().is_some();
        match self
            .system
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
    }

    pub(super) fn set_hotkeys(
        &self,
        hotkeys: Vec<(u16, Hotkey)>,
        _chosen: Vec<u16>,
    ) -> Vec<(u16, ShellError)> {
        self.system.hotkeys.replace(self.system.control, hotkeys)
    }

    pub(super) fn notify(&self, title: String, text: String) {
        if let Err(error) = self.system.tray.balloon(&*self.assets, &title, &text) {
            // Not worth a `Problem`, which the app may want to show as a notification.
            tracing::warn!(%error, "a notification was not shown");
        }
    }

    pub(super) fn recolour(&self, theme: &Theme) {
        theme.apply_to_menus();
        for page in self.open_pages() {
            theme.apply_to_frame(page.window.hwnd);
            // SAFETY: repaints the whole window.
            let _ = unsafe { InvalidateRect(Some(page.window.hwnd), None, true) };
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
        match self.system.tray.popup(&items, at) {
            Ok(Some(action)) => self.choose(action),
            Ok(None) => {}
            Err(e) => self.problem(e),
        }
    }

    // -- windows ----------------------------------------------------------------------------------

    /// The tray icon shows that Farscreen is still there.
    pub(super) fn closed_by_user(&self) {}

    /// Starts loading the panel without showing it. It is closed again when nobody opens it.
    fn prepare_panel(self: &Rc<Self>) {
        if self.page(WindowKind::Panel).is_none()
            && self.ensure_page(WindowKind::Panel, None).is_some()
        {
            self.set_timer(TIMER_LINGER, self.linger);
        }
    }

    /// The open panel is on top of all other windows.
    pub(super) fn is_behind(&self, _: &Page) -> bool {
        false
    }

    pub fn show_window(&self, page: &Page, visible: bool) {
        let how = if visible { SW_SHOWNOACTIVATE } else { SW_HIDE };
        // SAFETY: our own window.
        let _ = unsafe { ShowWindow(page.window.hwnd, how) };
    }

    pub(super) fn show_settings(&self, page: &Page) {
        // SAFETY: shows our own window.
        unsafe {
            let how = if IsIconic(page.window.hwnd).as_bool() {
                SW_RESTORE
            } else {
                SW_SHOWNOACTIVATE
            };
            let _ = ShowWindow(page.window.hwnd, how);
        }
    }

    pub(super) fn move_to(&self, page: &Page, (x, y): (i32, i32)) {
        // SAFETY: moves our own window.
        let _ = unsafe {
            SetWindowPos(
                page.window.hwnd,
                None,
                x,
                y,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            )
        };
    }

    pub fn panel_target(&self) -> Rect {
        let tray = self.system.tray.rect();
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

    pub(super) fn place_panel(&self, page: &Page) {
        let target = self.panel_target();
        // The size already fits the target display, so the suggestion of WM_DPICHANGED is ignored.
        let nested = self.system.placing.replace(true);
        self.set_bounds(page.window.hwnd, target);
        self.system.placing.set(nested);
    }

    pub(super) fn on_some_display(&self, point: (i32, i32)) -> bool {
        on_some_display(point)
    }

    pub(super) fn focus(&self, page: &Page) {
        if self.take_focus {
            // SAFETY: our own window. Windows refuses when the user is busy elsewhere, which is right.
            let _ = unsafe { SetForegroundWindow(page.window.hwnd) };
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

    // -- timers -----------------------------------------------------------------------------------

    pub fn set_timer(&self, id: usize, after: Duration) {
        let ms = u32::try_from(after.as_millis())
            .unwrap_or(USER_TIMER_MAXIMUM)
            .min(USER_TIMER_MAXIMUM);
        // SAFETY: without a callback the timer posts WM_TIMER to the control window.
        unsafe { SetTimer(Some(self.system.control), id, ms, None) };
    }

    pub(super) fn clear_timer(&self, id: usize) {
        // SAFETY: fails harmlessly when the timer is not set.
        let _ = unsafe { KillTimer(Some(self.system.control), id) };
    }
}
