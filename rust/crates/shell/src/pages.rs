//! The life of the windows, their pages and the browser processes behind them.

use std::{
    any::Any,
    cell::{Cell, RefCell},
    rc::Rc,
    sync::atomic::Ordering::SeqCst,
    time::{Duration, Instant},
};

use serde::Deserialize;
use serde_json::{Value, json};
use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED, ICoreWebView2Environment,
};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, RECT, WPARAM},
        Graphics::Dwm::{DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmSetWindowAttribute},
        UI::WindowsAndMessaging::*,
    },
    core::{PCWSTR, Result as WinResult, w},
};

use crate::{
    error::{Result, ShellError},
    handle::{Reply, Request},
    icon::Icon,
    inner::{Inner, TIMER_PAGES, TIMER_SETTLED},
    placement::Rect,
    shell::{ShellEvent, WindowKind, current},
    webview::{self, Controller, PageEvent, WebView},
    win::{display_of, instance},
};

/// Logical pixels, as in the Electron version.
const SETTINGS_SIZE: (f64, f64) = (820.0, 640.0);
const PAGE_RETRY: Duration = Duration::from_millis(500);
/// Closing a page less than about 250 ms after its controller came leaks two or three process handles
/// inside the WebView2 runtime (seen in 159, also in a program with nothing else in it).
const SETTLE: Duration = Duration::from_secs(1);
const WINDOW_ICON: &str = "assets/icon.ico";

pub(crate) enum Browser<E = ICoreWebView2Environment> {
    None,
    Starting,
    /// With the number its exit event carries.
    Ready(u64, E),
}

impl<E> Browser<E> {
    /// A browser failed: the one with this number, or the one that was starting for `None`. Another
    /// one that came after it stays. Drop the result after the borrow has ended.
    #[must_use]
    pub fn forget(&mut self, failed: Option<u64>) -> Self {
        let this = match self {
            Self::None => return Self::None,
            Self::Starting => None,
            Self::Ready(run, _) => Some(*run),
        };
        if this != failed {
            return Self::None;
        }
        std::mem::replace(self, Self::None)
    }
}

/// A browser whose pages are closed but whose processes have not all ended.
pub(crate) struct Leaving {
    pub run: u64,
    pub since: Instant,
    /// Dropping it would also drop the exit event.
    _environment: ICoreWebView2Environment,
}

/// The page of a closed window, kept until `SETTLE` is over. In the order to drop: the page needs its
/// window until the end.
pub(crate) struct Settling {
    /// A `WebView`, or a `Controller` that never got that far.
    _view: Box<dyn Any>,
    _page: Rc<Page>,
}

/// One window with its page.
pub(crate) struct Page {
    pub id: u64,
    pub kind: WindowKind,
    pub hwnd: HWND,
    /// Settings section to open, until the page knows it.
    pub section: RefCell<Option<String>>,
    view: RefCell<Option<Rc<WebView>>>,
    starting: Cell<bool>,
    /// When the controller came.
    started: Cell<Option<Instant>>,
    failed_before: Cell<bool>,
    /// The page listens, and has asked for its first state.
    pub ready: Cell<bool>,
    pub painted: Cell<bool>,
    pub visible: Cell<bool>,
    /// When the window was asked for, until it has painted. True: the page had to be loaded.
    pub requested: Cell<Option<(Instant, bool)>>,
    _icon: Option<Icon>,
}

impl Page {
    pub fn view(&self) -> Option<Rc<WebView>> {
        self.view.borrow().clone()
    }

    /// Does nothing before the page listens: it then asks for the state by itself.
    pub fn send(&self, message: &str) {
        if let Some(view) = self.view().filter(|_| self.ready.get()) {
            view.send(message);
        }
    }

    /// A `UiSignal` of src/shared/ipc.ts.
    pub fn signal(&self, signal: Value) {
        self.send(&json!({ "t": "signal", "v": signal }).to_string());
    }
}

impl Drop for Page {
    fn drop(&mut self) {
        drop(self.view.take());
        // SAFETY: created on this thread; fails harmlessly when the window is already gone.
        let _ = unsafe { DestroyWindow(self.hwnd) };
    }
}

#[derive(Deserialize)]
#[serde(tag = "t", rename_all = "lowercase")]
enum Message {
    State { id: u64 },
    Command { id: u64, command: Value },
    Drop { id: u64 },
    Painted,
}

impl Inner {
    // -- windows --------------------------------------------------------------------------------

    pub fn ensure_page(
        self: &Rc<Self>,
        kind: WindowKind,
        section: Option<String>,
    ) -> Option<Rc<Page>> {
        if self.quitting.get() {
            return None;
        }
        if let Some(page) = self.page(kind) {
            return Some(page);
        }
        let (hwnd, icon) = match self.create_window(kind) {
            Ok(made) => made,
            Err(e) => {
                self.problem(e);
                return None;
            }
        };
        let id = self.next_page.get();
        self.next_page.set(id + 1);
        self.pages[kind as usize].replace(Some(Rc::new(Page {
            id,
            kind,
            hwnd,
            section: RefCell::new(section),
            view: RefCell::default(),
            starting: Cell::new(false),
            started: Cell::new(None),
            failed_before: Cell::new(false),
            ready: Cell::new(false),
            painted: Cell::new(false),
            visible: Cell::new(false),
            requested: Cell::new(None),
            _icon: icon,
        })));
        self.handle.0.windows[kind as usize].store(hwnd.0 as isize, SeqCst);
        self.start_views();
        self.page(kind)
    }

    fn create_window(&self, kind: WindowKind) -> Result<(HWND, Option<Icon>)> {
        let panel = kind == WindowKind::Panel;
        let (title, style, ex_style, at) = if panel {
            (
                w!("Farscreen"),
                WS_POPUP | WS_CLIPCHILDREN,
                WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
                self.panel_target(),
            )
        } else {
            let (display, scale) =
                display_of(self.tray.rect()).ok_or_else(windows::core::Error::from_thread)?;
            let area = display.work_area;
            let width = ((SETTINGS_SIZE.0 * scale).round() as i32).min(area.width);
            let height = ((SETTINGS_SIZE.1 * scale).round() as i32).min(area.height);
            let at = Rect::new(
                area.x + (area.width - width) / 2,
                area.y + (area.height - height) / 2,
                width,
                height,
            );
            (
                w!("Farscreen settings"),
                WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
                WINDOW_EX_STYLE(0),
                at,
            )
        };
        // SAFETY: class and title outlive the call.
        let hwnd = unsafe {
            CreateWindowExW(
                ex_style,
                PCWSTR(self.page_class.as_ptr()),
                title,
                style,
                at.x,
                at.y,
                at.width,
                at.height,
                None,
                None,
                Some(instance()?),
                None,
            )?
        };
        self.theme.get().apply_to_frame(hwnd);
        if panel {
            // Windows 11 rounds the corners, children included, and adds the shadow. Windows 10 refuses.
            let round = DWMWCP_ROUND;
            // SAFETY: size and pointer match the attribute, a 32-bit enum.
            let _ = unsafe {
                DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_WINDOW_CORNER_PREFERENCE,
                    (&raw const round).cast(),
                    size_of_val(&round) as u32,
                )
            };
            return Ok((hwnd, None));
        }
        let icon = self
            .assets
            .read(WINDOW_ICON)
            .and_then(|bytes| Icon::from_ico(WINDOW_ICON, &bytes, 48).ok());
        if let Some(icon) = &icon {
            for size in [ICON_BIG, ICON_SMALL] {
                // SAFETY: the page keeps the icon as long as the window.
                unsafe {
                    SendMessageW(
                        hwnd,
                        WM_SETICON,
                        Some(WPARAM(size as usize)),
                        Some(LPARAM(icon.handle().0 as isize)),
                    )
                };
            }
        }
        Ok((hwnd, icon))
    }

    /// Closes window and page, and the browser after the last one.
    pub fn close_page(&self, kind: WindowKind) {
        let Some(page) = self.pages[kind as usize].take() else {
            return;
        };
        // All notes come before the calls below: those may handle a message that opens the window
        // again, and what it notes must stay.
        self.handle.0.windows[kind as usize].store(0, SeqCst);
        page.visible.set(false);
        if kind == WindowKind::Panel {
            self.stop_linger();
            self.handle.0.panel_visible.store(false, SeqCst);
            self.handle.0.panel_active.store(false, SeqCst);
        }
        if !self.quitting.get() {
            // The page can no longer say that it stopped showing the pairing code: code entry must
            // not stay open for it.
            self.handler.command(
                kind.into(),
                json!({ "type": "remote.setCodeEntryOpen", "open": false }),
                Reply::ignored(),
            );
            self.tell_panel_visible();
        }
        // SAFETY: hides our own window.
        let _ = unsafe { ShowWindow(page.hwnd, SW_HIDE) };
        // A caller may still hold the page, so do not wait for its drop.
        if let Some(view) = page.view.take() {
            self.close_view(view, page);
        }
        self.release_browser();
    }

    // -- browser --------------------------------------------------------------------------------

    /// Gives every window without a page its page, starting the browser first when needed.
    pub fn start_views(self: &Rc<Self>) {
        let waiting: Vec<_> = self
            .open_pages()
            .into_iter()
            .filter(|p| p.view().is_none() && !p.starting.get())
            .collect();
        if waiting.is_empty() {
            return;
        }
        let ready = match &*self.browser.borrow() {
            Browser::Starting => return,
            Browser::None => None,
            Browser::Ready(run, environment) => Some((*run, environment.clone())),
        };
        let Some((run, environment)) = ready else {
            return self.start_browser();
        };
        for page in waiting {
            page.starting.set(true);
            let same = environment.clone();
            // Holds the window too, also when it is closed meanwhile: without a parent WebView2 gives
            // up at once and leaves the browser it has just launched behind, suspended.
            let (awaited, parent) = (self.awaited.clone(), page.clone());
            let asked = webview::create_controller(&environment, page.hwnd, move |result| {
                if let Some(shell) = current() {
                    shell.view_created(parent, run, &same, result);
                }
                drop(awaited);
            });
            if let Err(e) = asked {
                self.view_failed(&page, run, ShellError::WebView(e));
                // The pages after this one wait for the timer, also when this one has given up.
                return self.set_timer(TIMER_PAGES, PAGE_RETRY);
            }
        }
    }

    fn start_browser(self: &Rc<Self>) {
        self.browser.replace(Browser::Starting);
        let awaited = self.awaited.clone();
        let started =
            webview::create_environment(&self.data_folder, &self.switches, move |result| {
                if let Some(shell) = current() {
                    shell.browser_started(result);
                }
                drop(awaited);
            });
        if let Err(e) = started {
            self.start_failed(e);
        }
    }

    fn browser_started(self: &Rc<Self>, result: WinResult<ICoreWebView2Environment>) {
        if self.open_pages().is_empty() {
            // Every window was closed meanwhile. No process runs before the first page, so there
            // would be no exit event either.
            self.browser.replace(Browser::None);
            return;
        }
        let run = self.browser_run.get() + 1;
        self.browser_run.set(run);
        let handle = self.handle.clone();
        let ready = result.and_then(|environment| {
            webview::on_browser_exit(&environment, move || {
                handle.0.push(Request::BrowserGone { run })
            })?;
            Ok(environment)
        });
        match ready {
            Ok(environment) => {
                self.browser.replace(Browser::Ready(run, environment));
                self.start_views();
            }
            Err(e) => self.start_failed(ShellError::WebView(e)),
        }
    }

    fn view_created(
        self: &Rc<Self>,
        page: Rc<Page>,
        run: u64,
        environment: &ICoreWebView2Environment,
        result: WinResult<Controller>,
    ) {
        page.starting.set(false);
        page.started.set(Some(Instant::now()));
        if !self.is_open(&page) {
            // The window was closed while its page was being created.
            if let Ok(controller) = result {
                self.close_view(controller, page);
            }
            return;
        }
        match result.and_then(|controller| self.set_up_view(&page, run, environment, controller)) {
            Ok(view) => {
                page.view.replace(Some(view.clone()));
                // The focus came while there was no page to take it.
                // SAFETY: a plain query.
                if unsafe { GetForegroundWindow() } == page.hwnd {
                    view.focus();
                }
            }
            Err(e) => self.view_failed(&page, run, ShellError::WebView(e)),
        }
    }

    /// Closes the page of a window, which must not be drawn any more, as soon as that is safe.
    fn close_view(&self, view: impl Any, page: Rc<Page>) {
        let settled = page.started.get().is_none_or(|t| t.elapsed() >= SETTLE);
        let settling = Settling {
            _view: Box::new(view),
            _page: page,
        };
        // Handles do not matter when the program ends.
        if settled || self.quitting.get() {
            return drop(settling);
        }
        self.settling.borrow_mut().push(settling);
        self.set_timer(TIMER_SETTLED, SETTLE);
    }

    fn set_up_view(
        &self,
        page: &Page,
        run: u64,
        environment: &ICoreWebView2Environment,
        controller: Controller,
    ) -> WinResult<Rc<WebView>> {
        let (window, id) = (page.kind, page.id);
        let handle = self.handle.clone();
        let event = move |event| match event {
            PageEvent::Message { json, files } => {
                if let Some(shell) = current() {
                    shell.page_says(window, id, &json, files);
                }
            }
            // Not handled here: a page must not be closed from inside its own event.
            PageEvent::Failed { kind } => {
                let browser_gone =
                    kind == COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED.0;
                handle.0.push(Request::PageFailed {
                    window,
                    page: id,
                    error: ShellError::PageStopped(kind),
                    browser_gone: browser_gone.then_some(run),
                });
            }
            PageEvent::NotLoaded { status } => {
                handle.0.push(Request::PageFailed {
                    window,
                    page: id,
                    error: ShellError::PageNotLoaded(status),
                    browser_gone: None,
                });
            }
        };
        let view = WebView::new(
            environment,
            controller,
            self.assets.clone(),
            &self.theme.get(),
            self.dev,
            event,
        )?;
        let mut area = RECT::default();
        // SAFETY: `area` outlives the call.
        unsafe { GetClientRect(page.hwnd, &mut area)? };
        view.set_size(area.right, area.bottom);
        view.set_visible(page.visible.get());
        view.load(&match (window, page.section.take()) {
            (WindowKind::Panel, _) => "window=panel".to_owned(),
            (WindowKind::Settings, None) => "window=settings".to_owned(),
            (WindowKind::Settings, Some(section)) => format!("window=settings&section={section}"),
        })?;
        Ok(Rc::new(view))
    }

    /// The browser did not start, so no window that waits for it gets a page.
    fn start_failed(self: &Rc<Self>, error: ShellError) {
        let failed = self.browser.borrow_mut().forget(None);
        drop(failed);
        let waiting: Vec<_> = self
            .open_pages()
            .into_iter()
            .filter(|p| p.view().is_none() && !p.starting.get())
            .collect();
        self.try_again(&waiting, error);
    }

    fn view_failed(self: &Rc<Self>, page: &Rc<Page>, run: u64, error: ShellError) {
        page.starting.set(false);
        let failed = self.browser.borrow_mut().forget(Some(run));
        drop(failed);
        self.try_again(std::slice::from_ref(page), error);
    }

    /// Once more with a new browser, for example when the last one was just shutting down.
    fn try_again(self: &Rc<Self>, pages: &[Rc<Page>], error: ShellError) {
        if pages.iter().any(|p| p.failed_before.get()) {
            self.problem(error);
            pages.iter().for_each(|p| self.close_page(p.kind));
            return;
        }
        tracing::warn!(%error, "a page could not be created, trying again");
        pages.iter().for_each(|p| p.failed_before.set(true));
        self.set_timer(TIMER_PAGES, PAGE_RETRY);
    }

    /// Lets the browser go when no window is left. Its processes end by themselves. One that is still
    /// starting is dealt with when it is ready.
    fn release_browser(&self) {
        if !self.open_pages().is_empty() || !matches!(*self.browser.borrow(), Browser::Ready(..)) {
            return;
        }
        if let Browser::Ready(run, environment) = self.browser.replace(Browser::None) {
            self.leaving.borrow_mut().push(Leaving {
                run,
                since: Instant::now(),
                _environment: environment,
            });
        }
    }

    // -- messages from the pages ----------------------------------------------------------------

    fn page_says(self: &Rc<Self>, kind: WindowKind, id: u64, json: &str, files: Vec<String>) {
        let Some(page) = self.page(kind).filter(|p| p.id == id) else {
            return;
        };
        match serde_json::from_str(json) {
            Ok(Message::State { id }) => {
                let first = !page.ready.replace(true);
                page.send(&format!(
                    r#"{{"t":"answer","id":{id},"v":{}}}"#,
                    self.handler.snapshot()
                ));
                if first && let Some(section) = page.section.take() {
                    page.signal(json!({ "type": "section", "section": section }));
                }
                if first && kind == WindowKind::Panel && page.visible.get() {
                    page.signal(json!({ "type": "shown" }));
                }
            }
            Ok(Message::Command { id: call, command }) => {
                self.handler.command(
                    kind.into(),
                    command,
                    Reply::to(self.handle.clone(), kind, id, call),
                );
            }
            Ok(Message::Drop { id }) => {
                page.send(&json!({ "t": "answer", "id": id, "v": files }).to_string())
            }
            Ok(Message::Painted) => {
                if !page.painted.replace(true)
                    && let Some(view) = page.view()
                {
                    view.reveal();
                }
                if let Some((since, cold)) = page.requested.take() {
                    self.handler.event(ShellEvent::Painted {
                        window: kind,
                        after: since.elapsed(),
                        cold,
                    });
                }
            }
            Err(e) => tracing::warn!(%e, "ignored a message from a page"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Browser;

    #[test]
    fn a_late_failure_does_not_take_the_next_browser() {
        let mut browser = Browser::Ready(2, ());
        for other in [Some(1), None] {
            assert!(matches!(browser.forget(other), Browser::None));
        }
        assert!(matches!(browser, Browser::Ready(2, ())));
        assert!(matches!(browser.forget(Some(2)), Browser::Ready(2, ())));
        assert!(matches!(browser, Browser::None));
        browser = Browser::Starting;
        assert!(matches!(browser.forget(Some(2)), Browser::None));
        assert!(matches!(browser.forget(None), Browser::Starting));
        assert!(matches!(browser, Browser::None));
    }
}
