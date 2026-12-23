//! The life of the windows and their pages, and what the pages say. The windows themselves and the
//! processes of the web engine are in the module of each system.

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::atomic::Ordering::SeqCst,
    time::Instant,
};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    handle::Reply,
    inner::Inner,
    shell::{ShellEvent, WindowKind},
    webview::WebView,
};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
pub(crate) use self::linux::{Engine, Window};
#[cfg(windows)]
pub(crate) use self::windows::{Browser, Leaving, Settling, Window};

/// Logical pixels, as in the Electron version.
const SETTINGS_SIZE: (f64, f64) = (820.0, 640.0);

/// One window with its page.
pub(crate) struct Page {
    pub id: u64,
    pub kind: WindowKind,
    /// Settings section to open, until the page knows it.
    pub section: RefCell<Option<String>>,
    view: RefCell<Option<Rc<WebView>>>,
    /// The page listens, and has asked for its first state.
    pub ready: Cell<bool>,
    pub painted: Cell<bool>,
    pub visible: Cell<bool>,
    /// When the window was asked for, until it has painted. True: the page had to be loaded.
    pub requested: Cell<Option<(Instant, bool)>>,
    /// After `view`: the page needs its window until the end.
    pub window: Window,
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

    /// The part of the address that tells the page what it is, see src/ui/index.tsx.
    fn query(&self) -> String {
        match (self.kind, self.section.take()) {
            (WindowKind::Panel, _) => "window=panel".to_owned(),
            (WindowKind::Settings, None) => "window=settings".to_owned(),
            (WindowKind::Settings, Some(section)) => format!("window=settings&section={section}"),
        }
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
        let id = self.next_page.get();
        self.next_page.set(id + 1);
        let window = match self.create_window(kind) {
            Ok(window) => window,
            Err(e) => {
                self.problem(e);
                return None;
            }
        };
        let handle = window.handle();
        self.pages[kind as usize].replace(Some(Rc::new(Page {
            id,
            kind,
            section: RefCell::new(section),
            view: RefCell::default(),
            ready: Cell::new(false),
            painted: Cell::new(false),
            visible: Cell::new(false),
            requested: Cell::new(None),
            window,
        })));
        self.handle.0.windows[kind as usize].store(handle, SeqCst);
        self.start_views();
        self.page(kind)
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
        self.show_window(&page, false);
        // A caller may still hold the page, so do not wait for its drop.
        if let Some(view) = page.view.take() {
            self.close_view(view, page);
        }
        self.release_browser();
    }

    fn page_says(self: &Rc<Self>, kind: WindowKind, id: u64, json: &str, files: Vec<String>) {
        let Some(page) = self.page(kind).filter(|p| p.id == id) else {
            return;
        };
        match serde_json::from_str(json) {
            Ok(Message::State { id }) => {
                let first = !page.ready.replace(true);
                #[cfg(target_os = "linux")]
                self.tell_title(&page);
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
