//! The desktop, the tray and the two windows on Linux.
//!
//! The panel comes in two forms. On X11, with a tray icon, it is what it is on Windows: without a
//! frame, beside the tray, and gone when the user goes elsewhere. On Wayland no program can place a
//! window, and without a tray icon a window that vanishes could not be found again. There it is an
//! ordinary small window with a title bar, which stays until it is closed.

use std::{
    cell::{Cell, OnceCell, RefCell},
    collections::HashMap,
    rc::Rc,
    sync::{Arc, atomic::Ordering::SeqCst},
    time::{Duration, Instant},
};

use gtk::{gdk, glib, prelude::*};
use serde_json::json;
use tokio::sync::oneshot;
use x11rb::protocol::Event as XEvent;

use super::{Inner, PANEL_MARGIN, PANEL_SIZE, REOPEN_GUARD, TIMER_LINGER};
use crate::{
    desktop::{self, Desktop, Event, Look, Note},
    display::{self, Finish, Link, Lookout, Source},
    error::{Result, ShellError},
    hotkey::{GrabNews, Grabs, Hotkey, accelerator, is_layout_news, needs_shift},
    icon::{Picture, tray_image},
    instance::{Listening, listener},
    menu::{Action, tray_menu},
    pages::{Engine, Page},
    placement::{Display, Rect, panel_bounds},
    shell::{MainThread, ShellEvent, ShellOptions, WindowKind, current},
    state::{ThemeChoice, TrayState},
    theme::{self, Theme},
    webview::Press,
};

/// In the data folder: the shortcuts that a Wayland desktop knows.
const SHORTCUTS: &str = "desktop-shortcuts";
const NOTE_ICON: &str = "assets/icon.ico";
const NOTE_ICON_SIZE: i32 = 64;
/// Longest wait for news about the tray before a panel that was asked for opens without it. A little
/// more than that of `desktop`.
const TRAY_WAIT: Duration = Duration::from_millis(3500);
const TIMER_TRAY: usize = 2;
/// Whether the processes of the pages have ended.
pub(crate) const TIMER_GONE: usize = 3;

const TIMER_FOCUS: usize = 4;
const FOCUS_AGAIN: Duration = Duration::from_millis(250);
const TIMER_RAISE: usize = 5;
/// How long a desktop may take to bring a window to the front that has asked for it.
const RAISE_LIMIT: Duration = Duration::from_millis(400);

const STAYING: (&str, &str) = (
    "Farscreen is still running",
    "This desktop shows no icon for it. Start Farscreen again to open its window.",
);

/// The one library that is loaded only when a window opens, so that a missing one is noticed here.
const WEBKIT_PACKAGES: &str = "Install WebKitGTK 4.1, then open Farscreen again. The package is \
                               called libwebkit2gtk-4.1-0 on Debian and Ubuntu, webkit2gtk4.1 on \
                               Fedora, and webkit2gtk-4.1 on Arch.";

pub(crate) struct System {
    /// Sources go before what they watch.
    sources: RefCell<Vec<Source>>,
    main_loop: glib::MainLoop,
    timers: RefCell<HashMap<usize, glib::SourceId>>,
    listening: Option<Arc<Listening>>,
    finish: Finish,
    lookout: RefCell<Option<Lookout>>,
    link: Link,
    grabs: Grabs,
    /// Until the shell ends.
    desktop: RefCell<Option<Desktop>>,
    pictures: RefCell<HashMap<&'static str, Arc<Vec<Picture>>>>,
    /// Whether the tray icon shows, once that is known.
    tray: Cell<Option<bool>>,
    /// Where it was clicked last, in logical pixels.
    tray_at: Cell<Option<(i32, i32)>>,
    show_without_tray: bool,
    /// The panel was asked for before anything was known about the tray.
    show_later: Cell<bool>,
    /// The user was told in this run that Farscreen goes on without a window.
    told_staying: Cell<bool>,
    /// The message that no window can be opened is on the screen.
    explaining: Cell<bool>,
    /// The next window that opens may use it to get the focus.
    token: RefCell<Option<String>>,
    /// What the desktop prefers, or what GTK's theme looks like.
    dark: Cell<Option<bool>>,
    gtk_dark: Cell<bool>,
    style: OnceCell<gtk::CssProvider>,
    /// When the panel stopped being the active window.
    left: Cell<Option<Instant>>,
    /// The user moves the panel, or has moved it.
    dragged: Cell<bool>,
    pub engine: Engine,
    /// Last: everything above belongs to this thread.
    _main: MainThread,
}

impl System {
    pub fn new(options: &ShellOptions) -> Result<Self> {
        let main = MainThread::enter()?;
        Ok(Self {
            sources: RefCell::default(),
            main_loop: glib::MainLoop::new(None, false),
            timers: RefCell::default(),
            listening: listener(&options.instance_name),
            finish: options.finish.clone(),
            lookout: RefCell::default(),
            link: Link::connect()?,
            grabs: Grabs::default(),
            desktop: RefCell::default(),
            pictures: RefCell::default(),
            tray: Cell::new(None),
            tray_at: Cell::new(None),
            show_without_tray: options.show_without_tray,
            show_later: Cell::new(false),
            told_staying: Cell::new(false),
            explaining: Cell::new(false),
            token: RefCell::default(),
            dark: Cell::new(None),
            gtk_dark: Cell::new(false),
            style: OnceCell::new(),
            left: Cell::new(None),
            dragged: Cell::new(false),
            engine: Engine::default(),
            _main: main,
        })
    }

    /// Runs the requests from the main loop, never from inside this call.
    pub fn waker(&self) -> impl Fn() -> bool + Send + 'static {
        || {
            glib::source::idle_add_full(glib::Priority::DEFAULT, || {
                with_shell(|s| s.run_requests());
                glib::ControlFlow::Break
            });
            true
        }
    }

    pub fn theme(&self, choice: ThemeChoice) -> Theme {
        Theme::new(choice, self.dark.get().unwrap_or(self.gtk_dark.get()))
    }

    pub fn listening(&self) -> Option<Arc<Listening>> {
        self.listening.clone()
    }

    pub fn begin_the_end(&self) {
        if let Some(lookout) = &*self.lookout.borrow() {
            lookout.has_begun();
        }
    }

    pub fn main_loop(&self) -> glib::MainLoop {
        self.main_loop.clone()
    }

    /// The panel is a pop-up beside the tray, not an ordinary window.
    fn pops_up(&self) -> bool {
        display::is_x11() && self.tray.get() == Some(true)
    }
}

impl Inner {
    pub fn start(self: &Rc<Self>) {
        let mut sources = display::watch_signals(|| with_shell(|s| s.end_session()));
        sources.push(display::watch_display(&self.system.link, || {
            with_shell(|s| s.read_display())
        }));
        if let Some(listening) = &self.system.listening {
            use std::os::fd::AsRawFd;
            let fd = listening.socket().as_raw_fd();
            sources.push(display::watch_fd(fd, || with_shell(|s| s.asked_by_copy())));
        }
        self.system.sources.replace(sources);
        match Lookout::start(self.system.finish.clone()) {
            Ok(lookout) => {
                lookout.watch(self.system.link.fd());
                self.system.lookout.replace(Some(lookout));
            }
            Err(e) => tracing::warn!(%e, "nobody looks out for a display that ends"),
        }
        let started = Desktop::start(desktop::Settings {
            shell: self.handle.clone(),
            icon: self
                .assets
                .read(NOTE_ICON)
                .and_then(|ico| Picture::from_ico(NOTE_ICON, &ico, NOTE_ICON_SIZE).ok()),
            shortcuts: matches!(self.system.link, Link::Wayland(_))
                .then(|| self.data_folder.join(SHORTCUTS)),
        });
        match started {
            Ok(desktop) => drop(self.system.desktop.replace(Some(desktop))),
            Err(e) => {
                self.problem(e);
                self.desktop_event(Event::TrayShown(false));
            }
        }
        if self.system.show_without_tray {
            self.set_timer(TIMER_TRAY, TRAY_WAIT);
        }
        self.refresh();
    }

    pub fn shut_down(self: &Rc<Self>) {
        self.quitting.set(true);
        self.handle.leave();
        self.handle.0.detach();
        self.system.sources.take();
        // First what the user sees and other programs wait for.
        let desktop = self.system.desktop.take();
        if let Some(desktop) = desktop {
            desktop.stop();
        }
        if let Link::X11 { x, root } = &self.system.link {
            self.system.grabs.replace(x, *root, Vec::new());
        }
        self.close_page(WindowKind::Panel);
        self.close_page(WindowKind::Settings);
        for (_, timer) in self.system.timers.take() {
            timer.remove();
        }
        if let Some(display) = self
            .system
            .style
            .get()
            .and_then(|_| gdk::Display::default())
        {
            display.flush();
        }
    }

    /// Ends the main loop; the rest happens when `Shell` is dropped.
    pub(super) fn quit(&self) {
        self.ending.set(true);
        self.system.main_loop.quit();
    }

    /// Starts GTK with the first window.
    pub fn start_windows(&self) -> Result<()> {
        if self.system.style.get().is_some() {
            return Ok(());
        }
        display::start_gtk()?;
        if let (Some(lookout), Some(fd)) = (&*self.system.lookout.borrow(), display::gdk_fd()) {
            lookout.watch(fd);
        }
        self.system.gtk_dark.set(theme::gtk_is_dark());
        self.theme.set(self.system.theme(self.theme.get().choice));
        gtk::Window::set_default_icon_list(&self.window_icons());
        let style = self.system.style.get_or_init(gtk::CssProvider::new);
        if let Some(screen) = gdk::Screen::default() {
            const PRIORITY: u32 = gtk::ffi::GTK_STYLE_PROVIDER_PRIORITY_APPLICATION as u32;
            gtk::StyleContext::add_provider_for_screen(&screen, style, PRIORITY);
        }
        self.theme.get().apply(style);
        if let Some(display) = gdk::Display::default() {
            for monitor in (0..display.n_monitors()).filter_map(|n| display.monitor(n)) {
                monitor.connect_workarea_notify(|_| with_shell(|s| s.displays_changed()));
            }
            display.connect_monitor_added(|_, monitor| {
                monitor.connect_workarea_notify(|_| with_shell(|s| s.displays_changed()));
                with_shell(|s| s.displays_changed());
            });
            display.connect_monitor_removed(|_, _| with_shell(|s| s.displays_changed()));
        }
        Ok(())
    }

    fn displays_changed(&self) {
        if let Some(page) = self
            .page(WindowKind::Panel)
            .filter(|p| p.visible.get() && self.moved_to.get().is_none() && !self.quitting.get())
        {
            self.place_panel(&page);
        }
    }

    // -- the display and other copies -------------------------------------------------------------

    /// Something came from the display server on our own connection.
    fn read_display(self: &Rc<Self>) {
        loop {
            match self.system.link.next() {
                Ok(Some(event)) => self.x_event(&event),
                Ok(None) => return,
                Err(()) => {
                    tracing::warn!("the display is gone");
                    // It would report the end again and again.
                    self.system.sources.take();
                    return self.end_session();
                }
            }
        }
    }

    pub fn display_gone(&self) {
        self.end_session();
    }

    /// The display is gone, and GTK ends the process as soon as this returns.
    pub fn cut_off(&self) {
        tracing::warn!("the display is gone, and GTK ends");
        self.end_session();
        (self.system.finish)();
    }

    fn x_event(&self, event: &XEvent) {
        let Link::X11 { x, root } = &self.system.link else {
            return;
        };
        match event {
            event if is_layout_news(event) => {
                let news = self.system.grabs.layout_changed(x, *root);
                for (id, error) in self.grabbed(news) {
                    self.handler.event(ShellEvent::HotkeyRefused { id, error });
                }
            }
            _ => {
                if let Some(id) = self.system.grabs.pressed(event) {
                    self.handler.event(ShellEvent::Hotkey(id));
                }
            }
        }
    }

    /// Tells what works again, and returns the ones that were refused.
    fn grabbed(&self, news: GrabNews) -> Vec<(u16, ShellError)> {
        for (id, key) in news.works {
            let keys = accelerator(&key);
            self.handler.event(ShellEvent::HotkeyWorks { id, keys });
        }
        news.refused
    }

    fn asked_by_copy(self: &Rc<Self>) {
        let Some(listening) = &self.system.listening else {
            return;
        };
        while let Some(token) = listening.next() {
            self.keep_token(token);
            self.show_panel();
        }
    }

    fn keep_token(&self, token: Option<String>) {
        if token.is_some() {
            self.system.token.replace(token);
        }
    }

    // -- the desktop ------------------------------------------------------------------------------

    pub(super) fn desktop_event(self: &Rc<Self>, event: Event) {
        if self.ending.get() {
            return; // the end came with the same requests, see `with_shell`
        }
        match event {
            Event::TrayShown(shown) => self.tray_known(shown),
            Event::TrayClicked { at, token } => {
                // Where the icon is; some desktops send zeros.
                let scale = match self.start_windows() {
                    Ok(()) => display::scale(),
                    Err(_) => 1,
                };
                let at = Some(at).filter(|at| *at != (0, 0));
                self.system
                    .tray_at
                    .set(at.map(|(x, y)| (x / scale, y / scale)));
                self.keep_token(token);
                self.toggle_panel();
            }
            Event::TrayChosen { action, token } => {
                self.keep_token(token);
                self.choose(action);
            }
            Event::NoteClicked { token } => {
                self.keep_token(token);
                self.show_panel();
            }
            Event::NoteQuit { token } => {
                // GNOME takes the click for a start, and starts nothing again until that has ended.
                if let Some(token) = token {
                    display::end_start(&token);
                }
                self.choose(Action::Command(json!({ "type": "app.quit" })));
            }
            Event::NoteFailed => self.tell_staying_in_a_window(),
            Event::Dark(dark) => {
                self.system.dark.set(Some(dark));
                self.refresh();
            }
            Event::Suspend(done) => self.before_the_end(done, |shell| {
                shell.handler.event(ShellEvent::Suspend);
            }),
            Event::Resume => self.handler.event(ShellEvent::Resume),
            Event::SessionEnds(done) => self.before_the_end(done, |shell| shell.end_session()),
            Event::Hotkey { id, token } => {
                self.keep_token(token);
                self.handler.event(ShellEvent::Hotkey(id));
            }
            Event::HotkeyRefused { id, error } => {
                self.handler.event(ShellEvent::HotkeyRefused { id, error })
            }
            Event::HotkeyWaits(id) => self.handler.event(ShellEvent::HotkeyWaits(id)),
            Event::HotkeyWorks { id, keys } => {
                self.handler.event(ShellEvent::HotkeyWorks { id, keys });
            }
            Event::HotkeyKept { id, keys } => {
                self.handler.event(ShellEvent::HotkeyKept { id, keys });
            }
            Event::HotkeyOff(id) => self.handler.event(ShellEvent::HotkeyOff(id)),
        }
    }

    /// The desktop waits until the sender is gone.
    fn before_the_end(self: &Rc<Self>, done: oneshot::Sender<()>, act: impl FnOnce(&Rc<Self>)) {
        act(self);
        let _ = done.send(());
    }

    fn tray_known(self: &Rc<Self>, shown: bool) {
        let before = self.system.tray.replace(Some(shown));
        let asked = self.system.show_later.take();
        self.clear_timer(TIMER_TRAY);
        let open = self
            .page(WindowKind::Panel)
            .filter(|p| p.visible.get() && before != Some(shown));
        if let Some(page) = open {
            // It becomes the other kind of panel. As an ordinary window it is bigger by a title bar,
            // and shown anew it gets a place where that fits.
            let active = page.window.gtk().is_active();
            if !shown {
                self.show_window(&page, false);
            }
            self.place_panel(&page);
            self.show_window(&page, true);
            if active {
                self.focus(&page);
            }
        } else if asked || before.is_none() && !shown && self.system.show_without_tray {
            self.show_panel();
        }
    }

    /// True while the panel cannot know yet which kind it is; it then opens by itself soon.
    pub(super) fn waits_for_tray(&self) -> bool {
        let waits = self.system.tray.get().is_none();
        if waits {
            self.system.show_later.set(true);
            self.set_timer(TIMER_TRAY, TRAY_WAIT);
        }
        waits
    }

    pub(super) fn read_theme(&self, choice: ThemeChoice) -> Theme {
        self.system.theme(choice)
    }

    pub(super) fn recolour(&self, theme: &Theme) {
        let Some(style) = self.system.style.get() else {
            return;
        };
        theme.apply(style);
        for page in self.open_pages() {
            if let Some(view) = page.view() {
                view.set_theme(theme);
            }
        }
    }

    pub(super) fn update_tray(&self, state: &TrayState, theme: &Theme) {
        let sending = state.live_sessions().next().is_some();
        let image = tray_image(sending, theme.dark_taskbar);
        let known = self.system.pictures.borrow().get(image).cloned();
        let pictures = match known {
            Some(pictures) => pictures,
            None => {
                let ico = self.assets.read(image);
                let read = ico
                    .ok_or_else(|| ShellError::Asset(image.to_owned()))
                    .and_then(|ico| Picture::for_tray(image, &ico));
                match read {
                    Ok(mut pictures) => {
                        if theme::is_panel_unknown() {
                            pictures.iter_mut().for_each(Picture::outline);
                        }
                        let pictures = Arc::new(pictures);
                        let mut all = self.system.pictures.borrow_mut();
                        all.insert(image, pictures.clone());
                        pictures
                    }
                    Err(e) => return self.problem(e),
                }
            }
        };
        if let Some(desktop) = &*self.system.desktop.borrow() {
            desktop.look(Look {
                image,
                pictures,
                tip: state.tooltip(),
                menu: tray_menu(state),
            });
        }
    }

    /// Those that a Wayland desktop refuses are told later.
    pub(super) fn set_hotkeys(
        self: &Rc<Self>,
        hotkeys: Vec<(u16, Hotkey)>,
        chosen: Vec<u16>,
    ) -> Vec<(u16, ShellError)> {
        match &self.system.link {
            Link::X11 { x, root } => {
                let news = self.system.grabs.replace(x, *root, hotkeys);
                // Events that came with the answers would not wake the main loop up.
                self.read_display();
                self.grabbed(news)
            }
            Link::Wayland(_) => {
                if let Some(desktop) = &*self.system.desktop.borrow() {
                    let shifted = hotkeys.iter().filter(|(_, key)| needs_shift(key));
                    let shifted = shifted.map(|(id, _)| *id).collect();
                    desktop.set_hotkeys(hotkeys, chosen, shifted);
                }
                Vec::new()
            }
        }
    }

    pub(super) fn notify(&self, title: String, text: String) {
        self.note(title, text, false);
    }

    fn note(&self, title: String, text: String, staying: bool) {
        if let Some(desktop) = &*self.system.desktop.borrow() {
            desktop.notify(Note {
                title,
                text,
                staying,
            });
        }
    }

    // -- windows ----------------------------------------------------------------------------------

    /// Without a tray icon nothing would tell that Farscreen goes on, or how to get it back. It does
    /// go on, as receivers and shortcuts may still need it, and says so once per run.
    pub fn closed_by_user(&self) {
        if self.system.tray.get() != Some(true)
            && !self.quitting.get()
            && self.open_pages().iter().all(|p| !p.visible.get())
            && !self.system.told_staying.replace(true)
        {
            let (title, text) = STAYING;
            self.note(title.into(), text.into(), true);
        }
    }

    /// Where notifications do not work either.
    fn tell_staying_in_a_window(&self) {
        if self.system.style.get().is_none() {
            return;
        }
        let (title, text) = STAYING;
        let dialog = gtk::MessageDialog::new(
            None::<&gtk::Window>,
            gtk::DialogFlags::empty(),
            gtk::MessageType::Info,
            gtk::ButtonsType::None,
            title,
        );
        dialog.set_title("Farscreen");
        dialog.set_secondary_text(Some(text));
        dialog.add_button("Quit Farscreen", gtk::ResponseType::Close);
        dialog.add_button("OK", gtk::ResponseType::Ok);
        dialog.set_default_response(gtk::ResponseType::Ok);
        dialog.connect_response(|dialog, response| {
            dialog.close();
            if response == gtk::ResponseType::Close {
                with_shell(|s| s.desktop_event(Event::NoteQuit { token: None }));
            }
        });
        dialog.show_all();
    }

    /// A window was asked for and cannot be shown. The log alone would leave the user with a program
    /// that seems not to start.
    pub fn explain_no_window(&self, error: &ShellError) {
        if self.system.explaining.replace(true) {
            return;
        }
        let dialog = gtk::MessageDialog::new(
            None::<&gtk::Window>,
            gtk::DialogFlags::empty(),
            gtk::MessageType::Error,
            gtk::ButtonsType::None,
            "Farscreen cannot open its window",
        );
        dialog.set_title("Farscreen");
        dialog.set_secondary_text(Some(&format!("{error}.\n\n{WEBKIT_PACKAGES}")));
        dialog.add_button("Quit Farscreen", gtk::ResponseType::Close);
        dialog.add_button("OK", gtk::ResponseType::Ok);
        dialog.set_default_response(gtk::ResponseType::Ok);
        dialog.connect_response(|dialog, response| {
            dialog.close();
            with_shell(|s| {
                s.system.explaining.set(false);
                if response == gtk::ResponseType::Close {
                    s.desktop_event(Event::NoteQuit { token: None });
                }
            });
        });
        dialog.show_all();
    }

    /// As an ordinary window it can be open behind others, and a click on the tray icon then brings
    /// it to the front. That click itself takes the focus from the window.
    pub(super) fn is_behind(&self, page: &Page) -> bool {
        let left = self.system.left.get();
        !self.system.pops_up()
            && !page.window.gtk().is_active()
            && left.is_none_or(|t| t.elapsed() > REOPEN_GUARD)
    }

    pub fn show_window(&self, page: &Page, visible: bool) {
        if !visible {
            return page.window.gtk().hide();
        }
        page.window.gtk().show();
    }

    pub(super) fn show_settings(&self, page: &Page) {
        page.window.gtk().deiconify();
        page.window.gtk().show();
    }

    pub(super) fn move_to(&self, page: &Page, (x, y): (i32, i32)) {
        page.window.dress(self.system.pops_up());
        self.tell_title(page);
        let target = self.panel_target();
        page.window.set_size(target.width, target.height);
        page.window.gtk().move_(x, y);
    }

    /// Whether the panel has a title bar. Then its page needs no close button of its own, and no pin,
    /// as such a window stays open anyway.
    pub fn tell_title(&self, page: &Page) {
        if page.kind == WindowKind::Panel {
            page.send(&json!({ "t": "titled", "v": !self.system.pops_up() }).to_string());
        }
    }

    pub(super) fn place_panel(&self, page: &Page) {
        self.system.dragged.set(false);
        page.window.dress(self.system.pops_up());
        self.tell_title(page);
        let target = self.panel_target();
        page.window.set_size(target.width, target.height);
        if self.system.pops_up() {
            page.window.gtk().move_(target.x, target.y);
        }
    }

    /// Of the panel as a pop-up; its size counts for the other kind too.
    pub fn panel_target(&self) -> Rect {
        let zoom = display::zoom();
        let px = |v: f64| (v * zoom).round() as i32;
        let size = (px(PANEL_SIZE.0), px(PANEL_SIZE.1));
        let at = self.system.tray_at.get();
        match display::display_at(at) {
            Some(display) => panel_target(at, &display, size, px(PANEL_MARGIN)),
            None => Rect::new(0, 0, size.0, size.1),
        }
    }

    pub(super) fn on_some_display(&self, point: (i32, i32)) -> bool {
        display::on_some_display(point)
    }

    /// The panel was asked for while it is open, and should come to the front.
    pub(super) fn raise_open(&self, page: &Page) {
        if self.take_focus && !display::is_x11() && !page.window.gtk().is_active() {
            match &*self.system.token.borrow() {
                Some(_) => self.set_timer(TIMER_RAISE, RAISE_LIMIT),
                None => self.show_anew(page),
            }
        }
    }

    /// On Wayland a window comes to the front only with a token of what the user has just done, and
    /// neither a terminal nor the shortcuts of GNOME and Plasma give one. A window that opens needs
    /// none.
    fn show_anew(&self, page: &Page) {
        let window = page.window.gtk();
        if page.visible.get() && !window.is_active() {
            window.hide();
            window.show();
        }
    }

    pub(super) fn focus(&self, page: &Page) {
        let token = self.system.token.take();
        // On Wayland it would be used up before the window needs it.
        if let Some(token) = token.as_ref().filter(|_| display::is_x11()) {
            display::end_start(token);
        }
        if self.take_focus {
            display::raise(page.window.gtk(), token);
        }
    }

    /// The panel became the active window, or stopped being it.
    pub fn panel_active(self: &Rc<Self>, page: &Page, active: bool) {
        self.handle.0.panel_active.store(active, SeqCst);
        self.clear_timer(TIMER_FOCUS);
        if !active {
            self.system.left.set(Some(Instant::now()));
            self.look_for_focus(page);
        }
    }

    /// Hides the pop-up when the focus went elsewhere. GTK also says so while something only grabs
    /// the keyboard: an open list of the page itself, a volume key or a screenshot. The panel then
    /// stays, and as nobody tells how that ends, this looks again.
    fn look_for_focus(self: &Rc<Self>, page: &Page) {
        if !self.system.pops_up() || !page.visible.get() || page.window.gtk().is_active() {
            return;
        }
        if self.system.link.has_focus(page.window.handle() as u32) {
            self.set_timer(TIMER_FOCUS, FOCUS_AGAIN);
        } else {
            self.panel_left(page);
        }
        // Events that came with the answer would not wake the main loop up.
        self.read_display();
    }

    /// The mouse went down where the pinned panel can be moved.
    pub fn drag(&self, page: &Page, press: Press) {
        if page.kind == WindowKind::Panel && self.handle.pinned() {
            self.system.dragged.set(true);
            let (x, y) = (press.at.0 as i32, press.at.1 as i32);
            let window = page.window.gtk();
            window.begin_move_drag(press.button as i32, x, y, press.time);
        }
    }

    /// The panel is somewhere else, or as big as before.
    pub fn panel_moved(&self, page: &Page) {
        if self.system.dragged.get() && self.system.pops_up() && self.handle.pinned() {
            let (x, y) = page.window.gtk().position();
            let home = self.panel_target();
            let at = Rect::new(x, y, home.width, home.height);
            self.moved_to.set(crate::placement::dragged_to(at, home));
        }
    }

    // -- timers -----------------------------------------------------------------------------------

    pub fn set_timer(&self, id: usize, after: Duration) {
        self.clear_timer(id);
        let timer = glib::timeout_add_local_once(after, move || {
            with_shell(|shell| {
                // It has ended, and must not be removed any more.
                shell.system.timers.borrow_mut().remove(&id);
                match id {
                    TIMER_LINGER => shell.linger_over(),
                    TIMER_TRAY => shell.tray_known(false),
                    TIMER_FOCUS => {
                        if let Some(page) = shell.page(WindowKind::Panel) {
                            shell.look_for_focus(&page);
                        }
                    }
                    TIMER_GONE => shell.look_for_processes(),
                    TIMER_RAISE => {
                        if let Some(page) = shell.page(WindowKind::Panel) {
                            shell.show_anew(&page);
                        }
                    }
                    _ => {}
                }
            });
        });
        self.system.timers.borrow_mut().insert(id, timer);
    }

    pub(super) fn clear_timer(&self, id: usize) {
        let timer = self.system.timers.borrow_mut().remove(&id);
        if let Some(timer) = timer {
            timer.remove();
        }
    }
}

/// For callbacks of the system; nothing happens once the shell has begun to end. The main loop still goes
/// through what was ready at that moment. A window that opens or comes to the front then waits for a
/// compositor that ends as well.
fn with_shell(act: impl FnOnce(&Rc<Inner>)) {
    if let Some(shell) = current().filter(|s| !s.ending.get() && !s.quitting.get()) {
        act(&shell);
    }
}

fn panel_target(
    tray: Option<(i32, i32)>,
    display: &Display,
    size: (i32, i32),
    margin: i32,
) -> Rect {
    // Only the point of the click is known, not the size of the icon.
    let tray = tray.map(|(x, y)| Rect::new(x, y, 1, 1));
    panel_bounds(tray, display, size, margin)
}
