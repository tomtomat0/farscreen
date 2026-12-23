//! The windows of GTK, their WebKitGTK pages and the processes behind them.

use std::{
    cell::{Cell, RefCell},
    fs,
    rc::Rc,
    time::{Duration, Instant},
};

use gtk::{gdk_pixbuf, glib, prelude::*};

use super::{Page, SETTINGS_SIZE};
use crate::{
    display,
    error::{Result, ShellError},
    handle::Request,
    icon::Picture,
    inner::{Inner, SETTINGS_MIN, TIMER_GONE},
    shell::{ShellEvent, WindowKind, current},
    theme::FRAMED,
    webview::{Context, PageEvent, WebView},
};

const WINDOW_ICON: &str = "assets/icon.ico";
const WINDOW_ICON_SIZES: [i32; 4] = [16, 32, 48, 128];
/// How often to look whether the processes have ended, and for how long.
const LOOK_AGAIN: Duration = Duration::from_millis(100);
const LOOK_LIMIT: Duration = Duration::from_secs(20);

/// The processes behind the pages, from the first page to the last.
#[derive(Default)]
pub(crate) struct Engine {
    context: RefCell<Option<Rc<Context>>>,
    /// The last page was closed then, and not all processes have ended.
    leaving: Cell<Option<Instant>>,
}

/// A top-level window, destroyed on drop.
pub(crate) struct Window {
    window: gtk::Window,
    handle: isize,
}

impl Window {
    /// The XID, for the app; 0 on Wayland.
    pub fn handle(&self) -> isize {
        self.handle
    }

    pub fn gtk(&self) -> &gtk::Window {
        &self.window
    }

    /// The panel as a pop-up beside the tray, or as an ordinary window.
    pub fn dress(&self, pops_up: bool) {
        self.window.set_decorated(!pops_up);
        self.window.set_skip_taskbar_hint(pops_up);
        self.window.set_skip_pager_hint(pops_up);
        self.window.set_keep_above(pops_up);
        // A line around it, as nothing else would set it apart from what is behind.
        self.window.set_border_width(u32::from(pops_up));
        let style = self.window.style_context();
        if pops_up {
            style.add_class(FRAMED);
        } else {
            style.remove_class(FRAMED);
        }
    }

    /// The panel cannot be resized, and is as big as its page asks for. A frame, which GTK draws
    /// itself on some desktops, comes on top.
    pub fn set_size(&self, width: i32, height: i32) {
        if let Some(page) = self.window.child() {
            let line = 2 * self.window.border_width() as i32;
            page.set_size_request(width - line, height - line);
        }
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: our own window; nothing uses it afterwards.
        unsafe { self.window.destroy() };
    }
}

impl Inner {
    pub(super) fn create_window(&self, kind: WindowKind) -> Result<Window> {
        self.start_windows()?;
        let window = gtk::Window::new(gtk::WindowType::Toplevel);
        window.set_focus_on_map(self.take_focus);
        match kind {
            WindowKind::Panel => {
                window.set_title("Farscreen");
                window.set_resizable(false);
                window.connect_is_active_notify(|window| {
                    with_page(WindowKind::Panel, window, |shell, page| {
                        shell.panel_active(page, window.is_active())
                    });
                });
                window.connect_configure_event(|window, _| {
                    with_page(WindowKind::Panel, window, |shell, page| {
                        shell.panel_moved(page)
                    });
                    false
                });
            }
            WindowKind::Settings => {
                window.set_title("Farscreen settings");
                window.set_position(gtk::WindowPosition::Center);
                let zoom = display::zoom();
                let area = display::display_at(None).map(|d| d.work_area);
                let px = |(w, h): (f64, f64)| {
                    let (w, h) = ((w * zoom).round() as i32, (h * zoom).round() as i32);
                    area.map_or((w, h), |a| (w.min(a.width), h.min(a.height)))
                };
                let (size, least) = (px(SETTINGS_SIZE), px(SETTINGS_MIN));
                window.set_default_size(size.0, size.1);
                window.set_size_request(least.0, least.1);
            }
        }
        // The close button, Alt+F4 and the window list come this way.
        window.connect_delete_event(move |window, _| {
            with_page(kind, window, |shell, _| {
                match kind {
                    WindowKind::Panel => shell.hide_panel(),
                    WindowKind::Settings => shell.close_page(kind),
                }
                shell.closed_by_user();
            });
            glib::Propagation::Stop
        });
        window.realize();
        let handle = display::xid(&window).unwrap_or(0);
        Ok(Window { window, handle })
    }

    pub fn window_icons(&self) -> Vec<gdk_pixbuf::Pixbuf> {
        let Some(ico) = self.assets.read(WINDOW_ICON) else {
            return Vec::new();
        };
        WINDOW_ICON_SIZES
            .iter()
            .filter_map(|size| Picture::from_ico(WINDOW_ICON, &ico, *size).ok())
            .map(|p| {
                let pixels = glib::Bytes::from_owned(p.rgba);
                let rgb = gdk_pixbuf::Colorspace::Rgb;
                gdk_pixbuf::Pixbuf::from_bytes(
                    &pixels,
                    rgb,
                    true,
                    8,
                    p.width,
                    p.height,
                    p.width * 4,
                )
            })
            .collect()
    }

    /// Gives every window without a page its page, starting the web engine first when needed.
    pub fn start_views(self: &Rc<Self>) {
        for page in self.open_pages() {
            if page.view().is_some() {
                continue;
            }
            match self.create_view(&page) {
                Ok(view) => drop(page.view.replace(Some(view))),
                Err(e) => {
                    self.explain_no_window(&e);
                    self.problem(e);
                    self.close_page(page.kind);
                }
            }
        }
    }

    fn create_view(&self, page: &Page) -> Result<Rc<WebView>> {
        let known = self.system.engine.context.borrow().clone();
        let context = match known {
            Some(context) => context,
            None => {
                let context = Rc::new(Context::new(self.assets.clone())?);
                let mut place = self.system.engine.context.borrow_mut();
                place.insert(context).clone()
            }
        };
        let (window, id) = (page.kind, page.id);
        let handle = self.handle.clone();
        let failed = move |error| {
            handle.0.push(Request::PageFailed {
                window,
                page: id,
                error,
                browser_gone: None,
            });
        };
        let event = move |event| match event {
            PageEvent::Message { json, files } => {
                if let Some(shell) = current() {
                    shell.page_says(window, id, &json, files);
                }
            }
            PageEvent::Drag(press) => {
                if let Some(shell) = current()
                    && let Some(page) = shell.page(window).filter(|p| p.id == id)
                {
                    shell.drag(&page, press);
                }
            }
            // Not handled here: a page must not be closed from inside its own event.
            PageEvent::Failed { kind } => failed(ShellError::PageStopped(kind)),
            PageEvent::NotLoaded { status } => failed(ShellError::PageNotLoaded(status)),
        };
        let view = WebView::new(&context, &self.theme.get(), self.dev, event)?;
        view.set_zoom(display::zoom());
        page.window.window.add(view.widget());
        view.widget().show();
        view.load(&page.query())?;
        view.focus();
        Ok(Rc::new(view))
    }

    /// The web process ends with its page.
    pub(super) fn close_view(&self, view: Rc<WebView>, page: Rc<Page>) {
        drop(view);
        drop(page);
    }

    /// Lets the web engine go when no window is left. Its processes end by themselves.
    pub(super) fn release_browser(&self) {
        if !self.open_pages().is_empty() {
            return;
        }
        let context = self.system.engine.context.take();
        if context.is_some() && !self.quitting.get() {
            self.system.engine.leaving.set(Some(Instant::now()));
            self.set_timer(TIMER_GONE, LOOK_AGAIN);
        }
        drop(context);
    }

    /// Tells when the processes have ended, and then gives back the memory they needed here.
    pub fn look_for_processes(&self) {
        let Some(since) = self.system.engine.leaving.get() else {
            return;
        };
        let reopened = self.system.engine.context.borrow().is_some();
        if reopened || since.elapsed() > LOOK_LIMIT {
            if !reopened {
                tracing::warn!("the processes of the pages have not ended");
            }
            return self.system.engine.leaving.set(None);
        }
        if page_processes().next().is_some() {
            return self.set_timer(TIMER_GONE, LOOK_AGAIN);
        }
        self.system.engine.leaving.set(None);
        #[cfg(target_env = "gnu")]
        // SAFETY: may be called at any time.
        unsafe {
            libc::malloc_trim(0);
        }
        self.handler.event(ShellEvent::BrowserGone {
            after: since.elapsed(),
        });
    }

    /// A page fails for itself here. The process for the network is started again by WebKit.
    pub fn forget_browser(&self, _: u64) {}
}

/// Process ids of the web engine that belong to us.
fn page_processes() -> impl Iterator<Item = u32> {
    let threads = fs::read_dir("/proc/self/task").into_iter().flatten();
    threads
        .flatten()
        .filter_map(|t| fs::read_to_string(t.path().join("children")).ok())
        .flat_map(|children| {
            let ids = children.split_whitespace().map(str::parse);
            ids.collect::<Result<Vec<u32>, _>>().unwrap_or_default()
        })
        .filter(|id| {
            fs::read_to_string(format!("/proc/{id}/comm")).is_ok_and(|n| n.starts_with("WebKit"))
        })
}

/// For signals of a window, which may still come while it is being closed.
fn with_page(kind: WindowKind, window: &gtk::Window, act: impl FnOnce(&Rc<Inner>, &Page)) {
    if let Some(shell) = current().filter(|s| !s.quitting.get())
        && let Some(page) = shell.page(kind).filter(|p| p.window.window == *window)
    {
        act(&shell, &page);
    }
}
