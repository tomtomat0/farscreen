//! The services of the core thread, wired in the order of `main.ts`, and what happens to all of
//! them together: the start, commands that app owns, standby, the end of the Windows session and
//! the shutdown (ARCHITECTURE.md, 2.6 and 2.7).

use crate::helpers::{
    KeepAwake, SharedWatching, WatchView, allowed_external_url, fill_server_info,
};
use crate::profile::Profile;
use crate::system::{LOGIN_ITEM_FAILED, SESSION_ENDS};
use crate::toasts::ToastFeed;
use farscreen_core::{
    BaseDeps, Drivers, EngineClient, HttpService, Lease, MediaLibrary, NetworkInfo,
    PlatformService, Result, SourcesService, Step, Task, WebHub, run_steps, spawn_logged, within,
};
use farscreen_discovery::{
    DROP_AFTER, Discovery, DiscoveryDeps, DiscoveryOptions, Registry, RegistryDeps, SocketOptions,
    WEB_DROP_AFTER,
};
use farscreen_media::{DecodeProbe, Library, MediaDeps, MediaOptions};
use farscreen_model::{
    AppState, Command, CommandOrigin, CommandResult, CommandType, ErrorCode, FarscreenError,
    NoticeLevel, SettingsKey, SettingsPatch, SourceSpec, UpdateStatus,
};
use farscreen_server::{HttpServer, RemoteDeps, RemoteService, ServerDeps, ServerOptions};
use farscreen_sessions::{SessionDeps, Sessions};
use farscreen_shell::{Hotkey, ShellHandle, WindowKind};
use farscreen_store::LockFile;
use farscreen_streams::{LiveDeps, LiveStreams};
#[cfg(windows)]
use farscreen_update::Launcher;
use farscreen_update::{CHECK_INTERVAL, FIRST_CHECK, FeedOptions, GitHub, UpdateDeps, Updater};
use serde_json::Value;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{BTreeSet, HashMap};
use std::future::ready;
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::Instant;

/// How long standby may take before the computer goes to sleep anyway (2.6).
pub const SUSPEND_LIMIT: Duration = Duration::from_millis(1800);
/// How long the end of the user's session may take (2.6).
pub const END_SESSION_LIMIT: Duration = Duration::from_millis(2800);
/// The firewall is checked again when the panel opens after this long.
const FIREWALL_RECHECK: Duration = Duration::from_secs(5 * 60);
/// The ids of the two global hotkeys.
const PANEL_HOTKEY: u16 = 1;
const STOP_HOTKEY: u16 = 2;
/// The value that remembers the pin of the panel.
pub const PINNED_KEY: &str = "panelPinned";
/// Set after the first start, which shows the panel.
const LAUNCHED_KEY: &str = "launchedBefore";

const PORT_FAILED: &str = "Farscreen could not open its network port, so other devices cannot \
                           connect. Choose another port in Settings, Network.";

/// Answers one command, on whatever thread asked.
pub type Answer = Box<dyn FnOnce(CommandResult) + Send>;

/// What the shell thread, stdin and the app itself ask of the core thread.
pub enum ToCore {
    /// The shell exists (or there is none): start the network and the rest.
    Begin(Option<ShellHandle>),
    /// A `Command` of src/shared/commands.ts, not yet checked.
    Command {
        origin: CommandOrigin,
        command: Value,
        answer: Answer,
    },
    /// Something the shell saw.
    Event(AppEvent),
    /// The computer goes to sleep; answer when sending has stopped.
    Suspend(std::sync::mpsc::Sender<()>),
    /// Awake again.
    Resume,
    /// The system ends the session or an installer ends us; answer when everything is saved.
    EndSession(std::sync::mpsc::Sender<()>),
    /// Shut down and end the core thread.
    Quit,
    /// Development only: holds the core thread, to test what the shell does with a slow core.
    Block(Duration),
    /// Development only: a panic on the core thread, to test that the program still ends.
    Crash,
}

/// The events of the shell that the core thread handles, without the shell's own types.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppEvent {
    /// The panel was shown or hidden.
    PanelVisible(bool),
    /// The pin of the panel changed; `remember` keeps it for the next start.
    Pinned { pinned: bool, remember: bool },
    /// A global shortcut was pressed.
    Hotkey(u16),
    /// The system refused a global shortcut. Without a `reason` another app has it.
    HotkeyRefused { id: u16, reason: Option<String> },
    /// A Wayland desktop gives out this shortcut once the user chooses it.
    HotkeyWaits(u16),
    /// A Wayland desktop gave out the shortcut, with these keys, or one that was refused on X11 works now.
    HotkeyWorks { id: u16, keys: String },
    /// After a refusal: the shortcut goes on working with these keys from before.
    HotkeyKept { id: u16, keys: String },
    /// A Wayland desktop does not have the shortcut, which the user was told before.
    HotkeyOff(u16),
    /// The settings window opened: tools and the virtual display are looked at again.
    SettingsOpened,
}

/// The parts that differ between the program and in-process tests.
pub struct Parts {
    pub profile: Profile,
    pub base: BaseDeps,
    pub net: Rc<dyn NetworkInfo>,
    pub engine: Rc<dyn EngineClient>,
    pub sources: Rc<dyn SourcesService>,
    pub platform: Rc<dyn PlatformService>,
    /// Ends the input thread, power requests and helper programs.
    pub close_platform: Rc<dyn Fn() -> Task<()>>,
    pub assets: Rc<dyn farscreen_server::Assets>,
    pub drivers: Box<dyn FnOnce(&DriverInputs) -> Drivers>,
    pub decode_probe: DecodeProbe,
    pub discovery: DiscoveryOptions,
    /// The folder of an installed copy; `None` turns updates off.
    pub install_dir: Option<PathBuf>,
    #[cfg(windows)]
    pub launcher: Rc<dyn Launcher>,
    /// Filled once the shell exists; empty when headless.
    pub shell: Rc<OnceCell<ShellHandle>>,
    /// Held until the last step of the shutdown.
    pub lock: Option<LockFile>,
    /// Asks the core loop to quit.
    pub to_core: mpsc::Sender<ToCore>,
}

/// What the drivers are made with.
pub struct DriverInputs {
    pub base: BaseDeps,
    pub net: Rc<dyn NetworkInfo>,
    pub http: Rc<dyn farscreen_core::HttpService>,
    pub hub: Rc<dyn WebHub>,
    pub registry: Rc<Registry>,
}

/// The discovery options of a profile.
pub fn discovery_options(profile: &Profile) -> DiscoveryOptions {
    let defaults = DiscoveryOptions::default();
    DiscoveryOptions {
        sockets: SocketOptions {
            enabled: profile.discovery,
            listen_any: profile.listen_any,
            ..SocketOptions::default()
        },
        bluetooth: defaults.bluetooth.filter(|_| profile.bluetooth),
        ..defaults
    }
}

/// Every service, and what app keeps of its own.
pub struct App {
    me: Weak<App>,
    profile: Profile,
    pub base: BaseDeps,
    net: Rc<dyn NetworkInfo>,
    pub http: Rc<HttpServer>,
    pub engine: Rc<dyn EngineClient>,
    sources: Rc<dyn SourcesService>,
    platform: Rc<dyn PlatformService>,
    close_platform: Rc<dyn Fn() -> Task<()>>,
    panel_watch: Rc<WatchView>,
    drivers: Drivers,
    discovery: Rc<Discovery>,
    live: Rc<LiveStreams>,
    media: Rc<Library>,
    pub sessions: Rc<Sessions>,
    remote: Rc<RemoteService>,
    updater: Rc<Updater>,
    shell: Rc<OnceCell<ShellHandle>>,
    to_core: mpsc::Sender<ToCore>,
    lock: RefCell<Option<LockFile>>,
    firewall_blocked: Cell<bool>,
    firewall_unread: Cell<Option<&'static str>>,
    firewall_running: Cell<bool>,
    firewall_checked: Cell<Option<Instant>>,
    /// Commands are refused while the computer sleeps.
    standby: RefCell<Option<Lease>>,
    /// The user's session ends: nothing comes back.
    ending: Cell<bool>,
    stopping: Cell<bool>,
    port_changes: RefCell<Option<mpsc::UnboundedSender<()>>>,
    awake: KeepAwake,
    /// Something happened that needed memory for a while.
    #[cfg(target_os = "linux")]
    news: Rc<tokio::sync::Notify>,
    toasts: RefCell<ToastFeed>,
    /// What the user was told about a shortcut, by its id.
    hotkey_notices: RefCell<HashMap<u16, String>>,
    /// The keys that a Wayland desktop said it has, which the settings follow.
    desktop_keys: RefCell<HashMap<u16, String>>,
    /// The shortcuts that a Wayland desktop does not have with the keys of the settings.
    idle_hotkeys: RefCell<BTreeSet<u16>>,
    /// Listeners that end with the first step of the shutdown.
    leases: RefCell<Vec<Lease>>,
}

impl App {
    /// Makes every service. Nothing is opened yet; [`begin`](Self::begin) starts the network.
    pub fn compose(parts: Parts) -> Rc<Self> {
        let Parts {
            profile,
            base,
            net,
            engine,
            sources,
            platform,
            close_platform,
            assets,
            drivers,
            decode_probe,
            discovery,
            install_dir,
            #[cfg(windows)]
            launcher,
            shell,
            lock,
            to_core,
        } = parts;
        let options = ServerOptions::new(profile.bind, profile.first_port);
        let http = HttpServer::new(ServerDeps {
            base: base.clone(),
            net: net.clone(),
            assets,
            options,
        });
        let hub: Rc<dyn WebHub> = http.hub();
        let watching = SharedWatching::new(sources.clone());
        let registry = Registry::new(RegistryDeps {
            store: base.store.clone(),
            state: base.state.clone(),
            clock: base.clock.clone(),
            drop_after: DROP_AFTER,
            web_drop_after: WEB_DROP_AFTER,
        });
        let drivers = drivers(&DriverInputs {
            base: base.clone(),
            net: net.clone(),
            http: http.clone(),
            hub: hub.clone(),
            registry: registry.clone(),
        });
        let found = Discovery::new(
            DiscoveryDeps {
                base: base.clone(),
                net: net.clone(),
                drivers: drivers.clone(),
                registry: registry.clone(),
            },
            discovery,
        );
        let live = LiveStreams::new(LiveDeps {
            base: base.clone(),
            http: http.clone(),
            engine: engine.clone(),
        });
        let media = Library::new(
            MediaDeps {
                base: base.clone(),
                http: http.clone(),
                decode_probe,
            },
            MediaOptions::default(),
        );
        let sessions = Sessions::new(SessionDeps {
            base: base.clone(),
            engine: engine.clone(),
            sources: watching.view(),
            registry: registry.clone(),
            drivers: drivers.clone(),
            live: live.clone(),
            media: media.clone(),
        });
        let remote = RemoteService::new(RemoteDeps {
            base: base.clone(),
            net: net.clone(),
            http: http.clone(),
            hub,
            engine: engine.clone(),
            sources: watching.view(),
        });
        let pending = GitHub::default_pending_dir()
            .filter(|_| profile.release)
            .unwrap_or_else(|| profile.data_dir.join("pending"));
        let updater = Updater::new(UpdateDeps {
            base: base.clone(),
            install_dir: install_dir.filter(|_| profile.updates),
            github: GitHub::new(
                farscreen_net::Client::default(),
                FeedOptions::default(),
                pending,
            ),
            #[cfg(windows)]
            launcher,
            #[cfg(target_os = "linux")]
            open_page: Rc::new({
                let platform = platform.clone();
                move |page: String| platform.open_url(&page)
            }),
            #[cfg(target_os = "linux")]
            program: Rc::new(farscreen_update::OwnProgram),
            quit: Rc::new({
                let to_core = to_core.clone();
                move || {
                    let _ = to_core.try_send(ToCore::Quit);
                }
            }),
            first_check: FIRST_CHECK,
            interval: CHECK_INTERVAL,
        });
        let awake = KeepAwake::new(Box::new({
            let platform = platform.clone();
            move |display| platform.keep_awake(display)
        }));
        let app = Rc::new_cyclic(|me| Self {
            me: me.clone(),
            profile,
            base,
            net,
            http,
            engine,
            sources,
            platform,
            close_platform,
            panel_watch: watching.view(),
            drivers,
            discovery: found,
            live,
            media,
            sessions,
            remote,
            updater,
            shell,
            to_core,
            lock: RefCell::new(lock),
            firewall_blocked: Cell::new(false),
            firewall_unread: Cell::new(None),
            firewall_running: Cell::new(false),
            firewall_checked: Cell::new(None),
            standby: RefCell::default(),
            ending: Cell::new(false),
            hotkey_notices: RefCell::default(),
            idle_hotkeys: RefCell::default(),
            desktop_keys: RefCell::default(),
            stopping: Cell::new(false),
            port_changes: RefCell::default(),
            awake,
            #[cfg(target_os = "linux")]
            news: Rc::default(),
            toasts: RefCell::default(),
            leases: RefCell::default(),
        });
        app.register_commands();
        app.provide_state();
        app
    }

    /// Command types that nobody handles; empty when the wiring is complete.
    pub fn unhandled(&self) -> Vec<CommandType> {
        self.base.bus.unhandled()
    }

    fn shell(&self) -> Option<&ShellHandle> {
        self.shell.get()
    }

    /// Asks the core loop to shut down.
    pub fn quit(&self) {
        let _ = self.to_core.try_send(ToCore::Quit);
    }

    // ---- start ----------------------------------------------------------------------------------

    /// After the tray icon is shown: the server, discovery and the rest.
    pub fn begin(&self, shell: Option<ShellHandle>) {
        if let Some(shell) = shell {
            let _ = self.shell.set(shell);
        }
        self.listen();
        let settings = self.base.store.settings();
        if self.profile.release
            && settings.launch_at_login
            && self.platform.login_item() != Some(true)
        {
            // People switch start-up apps off in the system itself; show that instead of undoing it.
            let patch = SettingsPatch(serde_json::json!({ "launchAtLogin": false }));
            let _ = self.base.store.update_settings(patch);
        }
        self.apply_hotkeys(Vec::new());
        let first_run = self.base.store.value(LAUNCHED_KEY) != Some(Value::Bool(true));
        if first_run {
            self.base
                .store
                .set_value(LAUNCHED_KEY, Some(Value::Bool(true)));
        }
        if let Some(shell) = self.shell()
            && (first_run || self.profile.show_panel)
        {
            // Without a window it would look as if Farscreen had not started.
            shell.show_panel();
        }
        self.start_http_task();
        let engine = self.engine.clone();
        spawn_logged("capture engine", async move {
            let can = engine.capabilities().await;
            if !can.video {
                tracing::warn!("this computer has no usable H.264 encoder");
            }
            Ok(())
        });
        let sources = self.sources.clone();
        spawn_logged("reading displays and windows", async move {
            sources.refresh().await;
            Ok(())
        });
        self.look_at_tools();
        #[cfg(target_os = "linux")]
        self.news.notify_one();
    }

    /// Tool detection and the virtual display, at the start and when the settings open.
    fn look_at_tools(&self) {
        let platform = self.platform.clone();
        spawn_logged("virtual display check", async move {
            platform.refresh_virtual_display().await;
            Ok(())
        });
        let media = self.media.clone();
        spawn_logged("tool detection", async move {
            media.refresh_tools().await;
            Ok(())
        });
    }

    /// Settings, network, sessions and the state, until the shutdown begins.
    fn listen(&self) {
        let mut leases = Vec::new();
        let mut settings = self.base.store.events().subscribe();
        let me = self.me.clone();
        leases.push(farscreen_core::spawn_scoped("settings", async move {
            while let Some(change) = settings.recv().await {
                let Some(app) = me.upgrade() else { break };
                app.settings_changed(&change.changed);
            }
            Ok(())
        }));
        let mut addresses = self.net.events().subscribe();
        let me = self.me.clone();
        leases.push(farscreen_core::spawn_scoped("network", async move {
            while addresses.recv().await.is_some() {
                let Some(app) = me.upgrade() else { break };
                app.base.state.invalidate();
                app.check_firewall();
            }
            Ok(())
        }));
        let mut sessions = self.sessions.events().subscribe();
        let me = self.me.clone();
        leases.push(farscreen_core::spawn_scoped("keep awake", async move {
            while sessions.recv().await.is_some() {
                let Some(app) = me.upgrade() else { break };
                let keep = app.base.store.settings().keep_awake;
                app.awake.update(&app.sessions.list(), keep);
                #[cfg(target_os = "linux")]
                app.news.notify_one();
            }
            Ok(())
        }));
        #[cfg(target_os = "linux")]
        {
            let (news, me) = (self.news.clone(), self.me.clone());
            let is_busy = move || {
                me.upgrade()
                    .is_some_and(|app| !app.sessions.list().is_empty())
            };
            leases.push(farscreen_core::spawn_scoped("memory", async move {
                crate::linux::give_memory_back(news, is_busy).await;
                Ok(())
            }));
        }
        let mut states = self.base.state.events().subscribe();
        let me = self.me.clone();
        leases.push(farscreen_core::spawn_scoped("state out", async move {
            while let Some(state) = states.recv().await {
                let Some(app) = me.upgrade() else { break };
                app.published(&state);
            }
            Ok(())
        }));
        self.leases.borrow_mut().extend(leases);
    }

    /// A new state went out: tell the shell and stdout, and notify what is new.
    fn published(&self, state: &AppState) {
        if self.profile.stdio {
            crate::stdio::print_state(state);
        }
        let Some(shell) = self.shell() else { return };
        shell.state_changed();
        let toasts = self.toasts.borrow_mut().next(state, shell.panel_visible());
        if state.settings.show_notifications {
            for toast in toasts {
                shell.notify(toast.title, toast.body);
            }
        }
    }

    fn settings_changed(&self, changed: &[SettingsKey]) {
        let settings = self.base.store.settings();
        if changed.contains(&SettingsKey::ServerPort)
            && let Some(changes) = &*self.port_changes.borrow()
        {
            let _ = changes.send(());
        }
        let chosen = self.chosen_shortcuts(changed);
        if !chosen.is_empty() {
            self.apply_hotkeys(chosen);
        }
        if changed.contains(&SettingsKey::LaunchAtLogin)
            && let Err(error) = self.platform.set_login_item(settings.launch_at_login)
        {
            tracing::warn!("could not change the sign-in entry: {error}");
            let text = if error.code == ErrorCode::Unsupported {
                error.message
            } else {
                LOGIN_ITEM_FAILED.into()
            };
            self.base.notices.add(NoticeLevel::Warning, text, None);
        }
        if changed.contains(&SettingsKey::KeepAwake) {
            self.awake
                .update(&self.sessions.list(), settings.keep_awake);
        }
        self.base.state.invalidate();
    }

    /// Of the shortcuts that changed those that the user has changed. The settings also follow the keys
    /// that a Wayland desktop has, and then there is nothing to ask it for.
    fn chosen_shortcuts(&self, changed: &[SettingsKey]) -> Vec<u16> {
        let settings = self.base.store.settings();
        let mut chosen = Vec::new();
        for (key, id, now) in [
            (
                SettingsKey::PanelShortcut,
                PANEL_HOTKEY,
                &settings.panel_shortcut,
            ),
            (
                SettingsKey::StopShortcut,
                STOP_HOTKEY,
                &settings.stop_shortcut,
            ),
        ] {
            if !changed.contains(&key) {
                continue;
            }
            if self.desktop_keys.borrow().get(&id) == Some(now) {
                continue;
            }
            self.desktop_keys.borrow_mut().remove(&id);
            if cfg!(target_os = "linux") {
                self.hotkey_answered(id, None);
                self.hotkey_idles(id, false);
            }
            chosen.push(id);
        }
        chosen
    }

    /// The user has just chosen those with the ids in `chosen`.
    fn apply_hotkeys(&self, chosen: Vec<u16>) {
        let Some(shell) = self.shell() else { return };
        let settings = self.base.store.settings();
        let mut keys = Vec::new();
        for (id, text) in [
            (PANEL_HOTKEY, &settings.panel_shortcut),
            (STOP_HOTKEY, &settings.stop_shortcut),
        ] {
            if text.is_empty() {
                continue;
            }
            match text.parse::<Hotkey>() {
                Ok(key) => keys.push((id, key)),
                Err(error) => {
                    tracing::warn!("shortcut {text} was refused: {error}");
                    self.hotkey_refused(id, None);
                }
            }
        }
        shell.choose_hotkeys(keys, chosen);
    }

    fn hotkey_refused(&self, id: u16, reason: Option<String>) {
        self.desktop_keys.borrow_mut().remove(&id);
        if reason.is_some() {
            self.hotkey_idles(id, true);
        }
        let (shown, what) = self.hotkey(id);
        let text = match reason {
            Some(reason) => format!("{shown} cannot {what}: {reason}"),
            None => format!(
                "Another app already uses {shown}. Pick a different shortcut to {what} in Settings."
            ),
        };
        let notice = self.base.notices.add(NoticeLevel::Warning, text, None);
        if cfg!(target_os = "linux") {
            self.hotkey_answered(id, Some(notice));
        }
    }

    /// The keys as the user reads them, and what they do.
    fn hotkey(&self, id: u16) -> (String, &'static str) {
        let settings = self.base.store.settings();
        let (keys, what) = match id {
            PANEL_HOTKEY => (&settings.panel_shortcut, "open Farscreen"),
            _ => (&settings.stop_shortcut, "stop sending"),
        };
        (keys.replace("CommandOrControl", "Ctrl"), what)
    }

    /// What was said before about this shortcut is not true any more.
    fn hotkey_answered(&self, id: u16, notice: Option<String>) {
        let old = match notice.clone() {
            Some(notice) => self.hotkey_notices.borrow_mut().insert(id, notice),
            None => self.hotkey_notices.borrow_mut().remove(&id),
        };
        if let Some(old) = old.filter(|old| Some(old) != notice.as_ref()) {
            self.base.notices.dismiss(&old);
        }
    }

    /// Settings say so next to its keys for as long as it is so.
    fn hotkey_idles(&self, id: u16, idles: bool) {
        let mut idle = self.idle_hotkeys.borrow_mut();
        let news = match idles {
            true => idle.insert(id),
            false => idle.remove(&id),
        };
        if news {
            self.base.state.invalidate();
        }
    }

    /// A press proves that it works, and is the only proof on a desktop that does not show its keys. When it
    /// worked already, what was said is about other keys, and stays.
    fn hotkey_pressed(&self, id: u16) {
        if self.idle_hotkeys.borrow().contains(&id) {
            self.hotkey_answered(id, None);
            self.hotkey_idles(id, false);
        }
    }

    fn hotkey_waits(&self, id: u16) {
        self.hotkey_idles(id, true);
        let (shown, what) = self.hotkey(id);
        let text = format!(
            "To {what} with {shown}, choose this shortcut in Settings. Your desktop then asks you to \
             allow it."
        );
        let notice = self.base.notices.add(NoticeLevel::Info, text, None);
        self.hotkey_answered(id, Some(notice));
    }

    fn hotkey_works(&self, id: u16, keys: &str) {
        self.hotkey_answered(id, None);
        self.follow_desktop(id, keys);
    }

    /// The settings take the keys that a Wayland desktop has.
    fn follow_desktop(&self, id: u16, keys: &str) {
        self.hotkey_idles(id, false);
        self.desktop_keys.borrow_mut().insert(id, keys.to_owned());
        let settings = self.base.store.settings();
        let (key, now) = match id {
            PANEL_HOTKEY => ("panelShortcut", &settings.panel_shortcut),
            _ => ("stopShortcut", &settings.stop_shortcut),
        };
        // The user may have picked other keys in the desktop. The same ones can be written in two ways.
        if now.parse::<Hotkey>().ok() != keys.parse().ok() {
            let patch = SettingsPatch(serde_json::json!({ key: keys }));
            if let Err(error) = self.base.store.update_settings(patch) {
                tracing::warn!(%error, "the settings do not take the keys of the desktop");
            }
        }
    }

    // ---- the server -------------------------------------------------------------------------------

    /// One task starts the server, then discovery, and applies port changes one after the other,
    /// always ending with the newest value.
    fn start_http_task(&self) {
        let (changes, mut changed) = mpsc::unbounded_channel();
        *self.port_changes.borrow_mut() = Some(changes);
        let me = self.me.clone();
        let lease = farscreen_core::spawn_scoped("server", async move {
            let Some(app) = me.upgrade() else {
                return Ok(());
            };
            app.start_http().await;
            if !app.stopping.get() {
                app.discovery.start();
            }
            drop(app);
            while changed.recv().await.is_some() {
                while changed.try_recv().is_ok() {}
                let Some(app) = me.upgrade() else { break };
                let wanted = app.base.store.settings().server_port;
                if app.stopping.get() || (wanted != 0 && wanted == app.http.port()) {
                    continue;
                }
                let reason = Some("The network port was changed.".to_owned());
                app.sessions.stop_all(reason).await;
                app.http.stop().await;
                app.start_http().await;
            }
            Ok(())
        });
        self.leases.borrow_mut().push(lease);
    }

    async fn start_http(&self) {
        if self.stopping.get() {
            return;
        }
        match self.http.start().await {
            Ok(()) => {
                tracing::info!("listening on port {}", self.http.port());
                self.check_firewall();
            }
            Err(error) => {
                tracing::error!("starting the server failed: {error}");
                if !self.stopping.get() {
                    self.base.notices.add(NoticeLevel::Error, PORT_FAILED, None);
                }
            }
        }
        self.base.state.invalidate();
    }

    /// Whether other devices can reach us. Only where we listen on the real networks.
    fn check_firewall(&self) {
        let port = self.http.port();
        if self.firewall_running.get() || port == 0 || !self.profile.bind.is_unspecified() {
            return;
        }
        self.firewall_running.set(true);
        self.firewall_checked.set(Some(Instant::now()));
        let me = self.me.clone();
        let check = self.platform.check_inbound_reachable(port);
        spawn_logged("firewall check", async move {
            let reachable = check.await;
            if let Some(app) = me.upgrade() {
                app.firewall_running.set(false);
                let unread = app.platform.unread_firewall();
                let news = app.firewall_unread.replace(unread) != unread;
                if app.firewall_blocked.replace(!reachable) == reachable || news {
                    app.base.state.invalidate();
                }
            }
            Ok(())
        });
    }

    fn provide_state(&self) {
        let me = self.me.clone();
        self.base.state.provide("server", move |state| {
            if let Some(app) = me.upgrade() {
                let addresses: Vec<_> = app.net.addresses().iter().map(|a| a.address).collect();
                let port = app.http.port();
                let blocked = app.firewall_blocked.get();
                fill_server_info(&mut state.server, port, &addresses, blocked);
                let unread = app.firewall_unread.get().filter(|_| port > 0);
                state.server.firewall_unread = unread.map(Into::into);
            }
        });
        let me = self.me.clone();
        self.base.state.provide("panelPinned", move |state| {
            if let Some(app) = me.upgrade() {
                state.panel_pinned = app.shell().map(ShellHandle::pinned);
            }
        });
        let me = self.me.clone();
        self.base.state.provide("idleShortcuts", move |state| {
            if let Some(app) = me.upgrade() {
                let idle = app.idle_hotkeys.borrow();
                let keys = idle.iter().map(|id| match *id {
                    PANEL_HOTKEY => SettingsKey::PanelShortcut,
                    _ => SettingsKey::StopShortcut,
                });
                state.idle_shortcuts = (!idle.is_empty()).then(|| keys.collect());
            }
        });
    }

    // ---- commands ---------------------------------------------------------------------------------

    /// Checks and runs a command; `answer` gets the result.
    pub fn command(&self, origin: CommandOrigin, command: Value, answer: Answer) {
        let command: Command = match serde_json::from_value(command) {
            Ok(command) => command,
            Err(error) => {
                tracing::debug!("a command was not understood: {error}");
                let text = "The request was not understood.";
                return answer(CommandResult::failed(ErrorCode::Invalid, text));
            }
        };
        let running = self.base.bus.execute(command, origin);
        let notices = self.base.notices.clone();
        spawn_logged("command", async move {
            let result = running.await;
            let failed = !result.ok && result.error_code != Some(ErrorCode::Cancelled);
            if origin == CommandOrigin::Tray && failed {
                let text = result.error.clone().unwrap_or("That did not work.".into());
                notices.add(NoticeLevel::Error, text, None);
            }
            answer(result);
            Ok(())
        });
    }

    fn register_commands(&self) {
        use CommandType as T;
        let me = self.me.clone();
        self.base.bus.register(
            &[
                T::SettingsUpdate,
                T::SettingsReset,
                T::NoticeDismiss,
                T::MediaBrowse,
                T::AppOpenSettings,
                T::AppOpenReceiverPage,
                T::AppOpenExternal,
                T::AppHidePanel,
                T::AppSetPanelPinned,
                T::AppQuit,
            ],
            move |command, origin| match me.upgrade() {
                Some(app) => app.own_command(command, origin),
                None => Box::pin(ready(Ok(()))),
            },
        );
    }

    fn own_command(&self, command: Command, origin: CommandOrigin) -> Task<Result<()>> {
        let done = |result| -> Task<Result<()>> { Box::pin(ready(result)) };
        match command {
            Command::SettingsUpdate { patch } => {
                let again = self.repeated_shortcuts(&patch);
                let updated = self.base.store.update_settings(patch);
                if cfg!(target_os = "linux") && !again.is_empty() && updated.is_ok() {
                    self.apply_hotkeys(again);
                }
                done(updated)
            }
            Command::SettingsReset => {
                self.base.store.reset_settings();
                done(Ok(()))
            }
            Command::NoticeDismiss { notice_id } => {
                self.base.notices.dismiss(&notice_id);
                done(Ok(()))
            }
            Command::MediaBrowse => self.browse(origin),
            Command::AppOpenSettings { section } => {
                if let Some(shell) = self.shell() {
                    shell.open_settings(section);
                }
                self.event(AppEvent::SettingsOpened);
                done(Ok(()))
            }
            Command::AppOpenReceiverPage => {
                let port = self.http.port();
                if port == 0 {
                    let text =
                        "The receiver page is not running. Check the port in Settings, Network.";
                    return done(Err(FarscreenError::new(ErrorCode::Internal, text)));
                }
                self.platform.open_url(&format!("http://127.0.0.1:{port}/"))
            }
            Command::AppOpenExternal { url } => match allowed_external_url(&url) {
                Some(url) => self.platform.open_url(&url),
                None => {
                    let text = "Farscreen does not open this link.";
                    done(Err(FarscreenError::new(ErrorCode::Invalid, text)))
                }
            },
            Command::AppHidePanel => {
                if let Some(shell) = self.shell() {
                    shell.hide_panel();
                }
                done(Ok(()))
            }
            Command::AppSetPanelPinned { pinned } => {
                if let Some(shell) = self.shell() {
                    shell.set_pinned(pinned, true);
                }
                done(Ok(()))
            }
            Command::AppQuit => {
                // The window that asked still gets its answer: the loop takes it later.
                self.quit();
                done(Ok(()))
            }
            _ => done(Ok(())),
        }
    }

    /// The shortcuts that somebody chose and that are set already. Nothing changes then, but a Wayland
    /// desktop is only asked for a shortcut that was chosen, and this is how to be asked again.
    fn repeated_shortcuts(&self, patch: &SettingsPatch) -> Vec<u16> {
        let settings = self.base.store.settings();
        let shortcuts = [
            (PANEL_HOTKEY, "panelShortcut", &settings.panel_shortcut),
            (STOP_HOTKEY, "stopShortcut", &settings.stop_shortcut),
        ];
        let same = |(_, key, now): &(u16, &str, &String)| !now.is_empty() && patch.0[*key] == **now;
        (shortcuts.iter().filter(|s| same(s)))
            .map(|(id, ..)| *id)
            .collect()
    }

    /// The file dialog, then `media.add`; from the tray it also selects the queue and opens the
    /// panel.
    fn browse(&self, origin: CommandOrigin) -> Task<Result<()>> {
        let window = match origin {
            CommandOrigin::Panel => Some(WindowKind::Panel),
            CommandOrigin::Settings => Some(WindowKind::Settings),
            _ => None,
        };
        let shell = self.shell().cloned();
        let owner = window.and_then(|w| shell.as_ref().and_then(|s| s.window(w)));
        let dialog = shell.as_ref().map(|s| s.dialog(window));
        let picking = self.platform.pick_media(owner);
        let bus = self.base.bus.clone();
        Box::pin(async move {
            let paths = picking.await;
            drop(dialog);
            let paths = paths?;
            if paths.is_empty() {
                let text = "No files were chosen.";
                return Err(FarscreenError::new(ErrorCode::Cancelled, text));
            }
            let paths = paths
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect();
            let add = Command::MediaAdd { paths, play: None };
            let added = bus.execute(add, CommandOrigin::Internal).await;
            if !added.ok {
                let code = added.error_code.unwrap_or(ErrorCode::Internal);
                let text = added.error.unwrap_or_default();
                return Err(FarscreenError::new(code, text));
            }
            if origin == CommandOrigin::Tray {
                let select = Command::SourceSelect {
                    source: SourceSpec::Media,
                };
                bus.execute(select, CommandOrigin::Internal).await;
                if let Some(shell) = shell {
                    shell.show_panel();
                }
            }
            Ok(())
        })
    }

    // ---- events of the shell ----------------------------------------------------------------------

    /// Handles what the shell saw.
    pub fn event(&self, event: AppEvent) {
        match event {
            AppEvent::PanelVisible(visible) => {
                self.panel_watch.set_watching(visible);
                #[cfg(target_os = "linux")]
                {
                    self.news.notify_one();
                    self.updater.watch_program(visible);
                }
                let stale = self
                    .firewall_checked
                    .get()
                    .is_none_or(|at| at.elapsed() > FIREWALL_RECHECK);
                if visible && (self.firewall_blocked.get() || stale) {
                    self.check_firewall();
                }
            }
            AppEvent::Pinned { pinned, remember } => {
                if remember {
                    self.base
                        .store
                        .set_value(PINNED_KEY, Some(Value::Bool(pinned)));
                }
                self.base.state.invalidate();
            }
            AppEvent::Hotkey(id) => {
                self.hotkey_pressed(id);
                if id == PANEL_HOTKEY {
                    if let Some(shell) = self.shell() {
                        shell.toggle_panel();
                    }
                    return;
                }
                let stop = self
                    .base
                    .bus
                    .execute(Command::SessionsStopAll, CommandOrigin::Internal);
                spawn_logged("stop shortcut", async move {
                    stop.await;
                    Ok(())
                });
            }
            AppEvent::HotkeyRefused { id, reason } => self.hotkey_refused(id, reason),
            AppEvent::HotkeyWaits(id) => self.hotkey_waits(id),
            AppEvent::HotkeyWorks { id, keys } => self.hotkey_works(id, &keys),
            AppEvent::HotkeyKept { id, keys } => self.follow_desktop(id, &keys),
            AppEvent::HotkeyOff(id) => self.hotkey_idles(id, true),
            AppEvent::SettingsOpened => {
                #[cfg(target_os = "linux")]
                self.updater.watch_program(true);
                self.look_at_tools();
            }
        }
    }

    // ---- standby ----------------------------------------------------------------------------------

    /// Stops everything before the computer sleeps (2.6). The first part runs before this
    /// returns; the task waits for sessions and engine, at most [`SUSPEND_LIMIT`].
    pub fn suspend(&self) -> Task<()> {
        if !self.ending.get() {
            let refusal =
                (self.base.bus).refuse(CommandOrigin::ALL, "The computer is going to sleep.");
            self.standby.replace(Some(refusal));
        }
        let sessions = (self.sessions).stop_all(Some("The computer went to sleep.".into()));
        let engine = self.engine.stop_all();
        Box::pin(async move {
            let both = async { tokio::join!(sessions, engine) };
            if tokio::time::timeout(SUSPEND_LIMIT, both).await.is_err() {
                tracing::warn!("sending had not stopped when the computer went to sleep");
            }
        })
    }

    /// Awake again: starts are allowed and receivers looked for. Sessions do not come back.
    pub fn resume(&self) {
        if self.ending.get() || self.stopping.get() {
            return;
        }
        self.engine.allow_start();
        drop(self.standby.take());
        let discovery = self.discovery.clone();
        spawn_logged("looking for devices", async move {
            discovery.rescan().await;
            Ok(())
        });
        let platform = self.platform.clone();
        spawn_logged("virtual display check", async move {
            platform.refresh_virtual_display().await;
            Ok(())
        });
    }

    /// The system ends the session or an installer ends us: save, then stop sending. Never undone.
    pub fn end_session(&self) -> Task<()> {
        self.ending.set(true);
        let refusal = (self.base.bus).refuse(CommandOrigin::ALL, "Farscreen is stopping.");
        self.standby.replace(Some(refusal));
        let flush = self.base.store.flush();
        let me = self.me.clone();
        Box::pin(async move {
            let started = Instant::now();
            let saved = within(Duration::from_secs(1), flush, || {
                FarscreenError::new(ErrorCode::Internal, "Saving took too long.")
            });
            if let Err(error) = saved.await {
                tracing::warn!("saving at the end of the session: {error}");
            }
            let Some(app) = me.upgrade() else { return };
            let sessions = app.sessions.stop_all(Some(SESSION_ENDS.into()));
            let engine = app.engine.stop_all();
            drop(app);
            let left = END_SESSION_LIMIT.saturating_sub(started.elapsed());
            let both = async { tokio::join!(sessions, engine) };
            let _ = tokio::time::timeout(left, both).await;
        })
    }

    // ---- shutdown ---------------------------------------------------------------------------------

    /// The steps of 2.7, each with its limit. Runs once; a second call returns at once.
    pub fn shutdown(&self) -> Task<()> {
        let Some(app) = self.me.upgrade().filter(|_| !self.stopping.replace(true)) else {
            return Box::pin(ready(()));
        };
        tracing::info!("shutting down");
        Box::pin(async move {
            let a = app.clone();
            let mut steps = vec![Step::new("listeners", 100, async move {
                let refusal = (a.base.bus).refuse(CommandOrigin::ALL, "Farscreen is stopping.");
                refusal.keep();
                drop(a.leases.take());
                drop(a.port_changes.take());
                a.updater.close();
                Ok(())
            })];
            let a = app.clone();
            steps.push(Step::new("settings", 1000, async move {
                a.base.store.flush().await
            }));
            let a = app.clone();
            steps.push(Step::new("shell", 500, async move {
                if let Some(shell) = a.shell() {
                    shell.hide_panel();
                    shell.set_hotkeys(Vec::new());
                }
                a.awake.stop();
                a.panel_watch.set_watching(false);
                Ok(())
            }));
            let a = app.clone();
            steps.push(Step::new("sessions", 3000, async move {
                a.sessions
                    .stop_all(Some("Farscreen was closed.".into()))
                    .await;
                Ok(())
            }));
            let a = app.clone();
            steps.push(Step::new("session manager", 1500, async move {
                a.sessions.close().await;
                Ok(())
            }));
            let a = app.clone();
            steps.push(Step::new("live streams", 200, async move {
                a.live.close().await;
                Ok(())
            }));
            let a = app.clone();
            steps.push(Step::new("media", 200, async move {
                a.media.close();
                Ok(())
            }));
            let a = app.clone();
            steps.push(Step::new("remotes", 200, async move {
                a.remote.close().await;
                Ok(())
            }));
            let a = app.clone();
            steps.push(Step::new("discovery", 1000, async move {
                a.discovery.stop().await;
                Ok(())
            }));
            let a = app.clone();
            steps.push(Step::new("drivers", 200, async move {
                for driver in a.drivers.all() {
                    driver.dispose();
                }
                Ok(())
            }));
            let a = app.clone();
            steps.push(Step::new("server", 1500, async move {
                a.http.stop().await;
                Ok(())
            }));
            let a = app.clone();
            steps.push(Step::new("engine", 500, async move {
                a.engine.stop_all().await;
                Ok(())
            }));
            let a = app.clone();
            steps.push(Step::new("platform", 500, async move {
                (a.close_platform)().await;
                Ok(())
            }));
            let a = app.clone();
            steps.push(Step::new("store", 1000, async move {
                let saved = a.base.store.flush().await;
                if let Some(lock) = a.lock.take() {
                    lock.release();
                }
                saved
            }));
            drop(app);
            run_steps(steps).await;
            tracing::info!("shut down");
        })
    }

    /// Whether an installer was downloaded, so the end needs the installer's budget (2.7). Never on
    /// Linux, where `Ready` only means that a newer version is available.
    pub fn update_ready(&self) -> bool {
        cfg!(windows) && self.updater.info().status == UpdateStatus::Ready
    }

    /// After the shutdown: starts the installer of a downloaded update, or on Linux the new program
    /// after "Restart Farscreen". True when it did.
    pub fn finish_quit(&self) -> bool {
        self.updater.finish_quit()
    }

    /// The shell, to end its message loop.
    pub fn shell_handle(&self) -> Option<ShellHandle> {
        self.shell().cloned()
    }
}

#[cfg(test)]
mod tests;
