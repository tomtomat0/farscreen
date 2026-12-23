//! The windows of Windows, their WebView2 pages and the browser processes behind them.

use std::{
    any::Any,
    cell::Cell,
    rc::Rc,
    time::{Duration, Instant},
};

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

use super::{Page, SETTINGS_SIZE};
use crate::{
    error::{Result, ShellError},
    handle::Request,
    icon::Icon,
    inner::{Inner, TIMER_PAGES, TIMER_SETTLED},
    placement::Rect,
    shell::{WindowKind, current},
    webview::{self, Controller, PageEvent, WebView},
    win::{display_of, instance},
};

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

/// A top-level window, destroyed on drop, and how far its page is.
pub(crate) struct Window {
    pub hwnd: HWND,
    starting: Cell<bool>,
    /// When the controller came.
    started: Cell<Option<Instant>>,
    failed_before: Cell<bool>,
    _icon: Option<Icon>,
}

impl Window {
    /// Raw, for the app.
    pub fn handle(&self) -> isize {
        self.hwnd.0 as isize
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: created on this thread; fails harmlessly when the window is already gone.
        let _ = unsafe { DestroyWindow(self.hwnd) };
    }
}

impl Inner {
    pub(super) fn create_window(&self, kind: WindowKind) -> Result<Window> {
        let window = |hwnd, icon| Window {
            hwnd,
            starting: Cell::new(false),
            started: Cell::new(None),
            failed_before: Cell::new(false),
            _icon: icon,
        };
        let panel = kind == WindowKind::Panel;
        let (title, style, ex_style, at) = if panel {
            (
                w!("Farscreen"),
                WS_POPUP | WS_CLIPCHILDREN,
                WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
                self.panel_target(),
            )
        } else {
            let (display, scale) = display_of(self.system.tray.rect())
                .ok_or_else(windows::core::Error::from_thread)?;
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
                PCWSTR(self.system.page_class.as_ptr()),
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
            return Ok(window(hwnd, None));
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
        Ok(window(hwnd, icon))
    }

    /// Gives every window without a page its page, starting the browser first when needed.
    pub fn start_views(self: &Rc<Self>) {
        let waiting: Vec<_> = self
            .open_pages()
            .into_iter()
            .filter(|p| p.view().is_none() && !p.window.starting.get())
            .collect();
        if waiting.is_empty() {
            return;
        }
        let ready = match &*self.system.browser.borrow() {
            Browser::Starting => return,
            Browser::None => None,
            Browser::Ready(run, environment) => Some((*run, environment.clone())),
        };
        let Some((run, environment)) = ready else {
            return self.start_browser();
        };
        for page in waiting {
            page.window.starting.set(true);
            let same = environment.clone();
            // Holds the window too, also when it is closed meanwhile: without a parent WebView2 gives
            // up at once and leaves the browser it has just launched behind, suspended.
            let (awaited, parent) = (self.system.awaited.clone(), page.clone());
            let asked = webview::create_controller(&environment, page.window.hwnd, move |result| {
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
        self.system.browser.replace(Browser::Starting);
        let awaited = self.system.awaited.clone();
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
            self.system.browser.replace(Browser::None);
            return;
        }
        let run = self.system.browser_run.get() + 1;
        self.system.browser_run.set(run);
        let handle = self.handle.clone();
        let ready = result.and_then(|environment| {
            webview::on_browser_exit(&environment, move || {
                handle.0.push(Request::BrowserGone { run })
            })?;
            Ok(environment)
        });
        match ready {
            Ok(environment) => {
                self.system
                    .browser
                    .replace(Browser::Ready(run, environment));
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
        page.window.starting.set(false);
        page.window.started.set(Some(Instant::now()));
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
                if unsafe { GetForegroundWindow() } == page.window.hwnd {
                    view.focus();
                }
            }
            Err(e) => self.view_failed(&page, run, ShellError::WebView(e)),
        }
    }

    /// Closes the page of a window, which must not be drawn any more, as soon as that is safe.
    pub(super) fn close_view(&self, view: impl Any, page: Rc<Page>) {
        let settled = page
            .window
            .started
            .get()
            .is_none_or(|t| t.elapsed() >= SETTLE);
        let settling = Settling {
            _view: Box::new(view),
            _page: page,
        };
        // Handles do not matter when the program ends.
        if settled || self.quitting.get() {
            return drop(settling);
        }
        self.system.settling.borrow_mut().push(settling);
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
        unsafe { GetClientRect(page.window.hwnd, &mut area)? };
        view.set_size(area.right, area.bottom);
        view.set_visible(page.visible.get());
        view.load(&page.query())?;
        Ok(Rc::new(view))
    }

    /// The browser did not start, so no window that waits for it gets a page.
    fn start_failed(self: &Rc<Self>, error: ShellError) {
        let failed = self.system.browser.borrow_mut().forget(None);
        drop(failed);
        let waiting: Vec<_> = self
            .open_pages()
            .into_iter()
            .filter(|p| p.view().is_none() && !p.window.starting.get())
            .collect();
        self.try_again(&waiting, error);
    }

    fn view_failed(self: &Rc<Self>, page: &Rc<Page>, run: u64, error: ShellError) {
        page.window.starting.set(false);
        let failed = self.system.browser.borrow_mut().forget(Some(run));
        drop(failed);
        self.try_again(std::slice::from_ref(page), error);
    }

    /// Once more with a new browser, for example when the last one was just shutting down.
    fn try_again(self: &Rc<Self>, pages: &[Rc<Page>], error: ShellError) {
        if pages.iter().any(|p| p.window.failed_before.get()) {
            self.problem(error);
            pages.iter().for_each(|p| self.close_page(p.kind));
            return;
        }
        tracing::warn!(%error, "a page could not be created, trying again");
        pages.iter().for_each(|p| p.window.failed_before.set(true));
        self.set_timer(TIMER_PAGES, PAGE_RETRY);
    }

    /// Lets the browser go when no window is left. Its processes end by themselves. One that is still
    /// starting is dealt with when it is ready.
    pub(super) fn release_browser(&self) {
        if !self.open_pages().is_empty()
            || !matches!(*self.system.browser.borrow(), Browser::Ready(..))
        {
            return;
        }
        if let Browser::Ready(run, environment) = self.system.browser.replace(Browser::None) {
            self.system.leaving.borrow_mut().push(Leaving {
                run,
                since: Instant::now(),
                _environment: environment,
            });
        }
    }

    /// The browser with this number ended as a whole.
    pub fn forget_browser(&self, run: u64) {
        let failed = self.system.browser.borrow_mut().forget(Some(run));
        drop(failed);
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
