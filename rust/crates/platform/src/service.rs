//! The platform service: virtual display, Cast panel, firewall check, remote input, keep-awake,
//! sign-in entry, URLs and the file dialog.

use crate::classify::{
    DriverKind, INVENTORY_SCRIPT, Inventory, VDD_NAME, derive_info, is_virtual_label,
    parse_inventory, virtual_adapters, virtual_monitor_names,
};
use crate::firewall::{Verdict, firewall_script, parse_facts, verdict};
use crate::input::Input;
use crate::scripts::last_json_line;
use crate::seams::{Elevated, Seams, login_command, program_of};
use crate::system_root;
use farscreen_core::{
    BaseDeps, Events, HoldPanel, Lease, PlatformService, Result, Task, spawn_logged, spawn_scoped,
    within,
};
use farscreen_model::{
    Command, CommandOrigin, CommandType, ErrorCode, FarscreenError, SettingsKey, VirtualDisplayInfo,
};
use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::future::{Future, ready};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::Instant;
use url::{Host, Url};

/// Undocumented but long-standing URI of the "Connect to a wireless display" flyout (Win+K).
pub(crate) const CAST_URI: &str = "ms-settings-connectabledevices:devicediscovery";
pub(crate) const CAST_FALLBACK_URI: &str = "ms-settings:display";
const CAST_SCHEME: &str = "ms-settings-connectabledevices";

const INVENTORY_LIMIT: Duration = Duration::from_secs(30);
const FIREWALL_LIMIT: Duration = Duration::from_secs(20);
const FIREWALL_CACHE: Duration = Duration::from_secs(60);
const MAX_URL: usize = 2048;
/// Opening a URI may wait on Windows; the caller gives up after this.
const OPEN_LIMIT: Duration = Duration::from_secs(10);

/// What [`Platform`] is made with.
pub struct PlatformDeps {
    pub base: BaseDeps,
    /// Keeps the panel open during the administrator prompt and the file dialog.
    pub hold: HoldPanel,
}

/// One run that several callers wait for. It runs as a task of its own, so a caller that gives
/// up does not cancel it for the others.
struct Joined<T>(Rc<RefCell<Option<watch::Receiver<Option<T>>>>>);

impl<T: Clone + 'static> Joined<T> {
    fn new() -> Self {
        Self(Rc::default())
    }

    /// Waits for the running work, or starts `work`. `None` when the work broke.
    fn join(
        &self,
        what: &'static str,
        work: impl FnOnce() -> Task<T>,
    ) -> impl Future<Output = Option<T>> + 'static {
        let running = self.0.borrow().clone();
        let mut rx = running.unwrap_or_else(|| {
            let (tx, rx) = watch::channel(None);
            *self.0.borrow_mut() = Some(rx.clone());
            let (slot, work) = (self.0.clone(), work());
            spawn_logged(what, async move {
                // Also after a panic, so the next caller starts a new run.
                let clear = Lease::new(move || drop(slot.borrow_mut().take()));
                let value = work.await;
                drop(clear);
                let _ = tx.send(Some(value));
                Ok(())
            });
            rx
        });
        async move {
            rx.wait_for(Option::is_some)
                .await
                .ok()
                .and_then(|v| v.clone())
        }
    }
}

/// The Windows services of Farscreen. Registers `virtualDisplay.*`, `app.openSystemCast` and
/// `input.*`, and provides the `virtualDisplay` state slice.
pub struct Platform {
    me: Weak<Self>,
    base: BaseDeps,
    hold: HoldPanel,
    seams: Seams,
    login_allowed: bool,
    info: RefCell<VirtualDisplayInfo>,
    inventory: RefCell<Option<Inventory>>,
    names: RefCell<BTreeSet<String>>,
    refreshing: Joined<VirtualDisplayInfo>,
    switching: Cell<bool>,
    firewall: Cell<Option<(Instant, bool)>>,
    firewall_run: Joined<bool>,
    input: Rc<Input>,
    awake: RefCell<BTreeMap<u64, Box<dyn Any>>>,
    awake_next: Cell<u64>,
    events: Events<VirtualDisplayInfo>,
    closed: Cell<bool>,
    _settings: Lease,
}

impl Platform {
    /// The service with the real Windows calls.
    pub fn new(deps: PlatformDeps) -> Rc<Self> {
        let login_allowed = !deps.base.app.dev;
        Self::with_seams(deps, crate::real_seams(), login_allowed)
    }

    pub(crate) fn with_seams(deps: PlatformDeps, seams: Seams, login_allowed: bool) -> Rc<Self> {
        let PlatformDeps { base, hold } = deps;
        let input = Input::new(seams.sink.clone(), seams.input, base.notices.clone());
        let settings = watch_settings(&base, Rc::downgrade(&input));
        let me = Rc::new_cyclic(|me| Self {
            me: me.clone(),
            base,
            hold,
            seams,
            login_allowed,
            info: RefCell::new(VirtualDisplayInfo {
                driver_installed: false,
                driver_name: None,
                controllable: false,
                active: false,
                hint: None,
            }),
            inventory: RefCell::new(None),
            names: RefCell::default(),
            refreshing: Joined::new(),
            switching: Cell::new(false),
            firewall: Cell::new(None),
            firewall_run: Joined::new(),
            input,
            awake: RefCell::default(),
            awake_next: Cell::new(0),
            events: Events::new(),
            closed: Cell::new(false),
            _settings: settings,
        });
        me.base.state.provide("virtualDisplay", {
            let me = Rc::downgrade(&me);
            move |state| {
                if let Some(me) = me.upgrade() {
                    state.virtual_display = me.virtual_display();
                }
            }
        });
        register(&me);
        me
    }

    /// Shutdown: ends the input thread, power requests and helper programs. Idempotent.
    pub fn close(&self) {
        self.closed.set(true);
        self.input.close();
        let awake = std::mem::take(&mut *self.awake.borrow_mut());
        drop(awake);
        self.seams.scripts.end_all();
    }

    fn rc(&self) -> Option<Rc<Self>> {
        self.me.upgrade()
    }

    fn set_info(&self, next: VirtualDisplayInfo) {
        if *self.info.borrow() == next {
            return;
        }
        *self.info.borrow_mut() = next.clone();
        self.base.state.invalidate();
        self.events.emit(next);
    }

    fn refresh(me: &Rc<Self>) -> impl Future<Output = VirtualDisplayInfo> + 'static {
        let work = me.clone();
        let wait = me.refreshing.join("virtual display refresh", move || {
            Box::pin(do_refresh(work))
        });
        let me = me.clone();
        async move { wait.await.unwrap_or_else(|| me.virtual_display()) }
    }

    async fn switch(me: Rc<Self>, enabled: bool) -> Result<VirtualDisplayInfo> {
        let info = Self::refresh(&me).await;
        if info.active == enabled {
            return Ok(info);
        }
        let adapter = me.inventory.borrow().as_ref().and_then(|inv| {
            let mut adapters = virtual_adapters(inv).into_iter();
            adapters.find(|a| a.kind == DriverKind::Vdd)
        });
        if !info.driver_installed
            || !info.controllable
            || info.driver_name.as_deref() != Some(VDD_NAME)
        {
            let text = info.hint.unwrap_or_else(|| {
                "No virtual display driver that Farscreen can switch is installed.".into()
            });
            return Err(FarscreenError::new(ErrorCode::Unsupported, text));
        }
        if enabled {
            match adapter {
                Some(a) if !a.enabled => me.set_adapter(&a.instance_id, true).await?,
                // The adapter runs but shows no monitor: re-initialise it (at least one screen).
                _ => me.seams.vdd.reload().await.map_err(|e| {
                    let text = "The Virtual Display Driver did not respond. Restart it in Device Manager and try again.";
                    FarscreenError::new(ErrorCode::Unreachable, text).with_source(e)
                })?,
            }
        } else {
            // The driver always keeps one screen, so off means switching the adapter off.
            let Some(a) = adapter else {
                let text = "Windows did not report the Virtual Display Driver adapter, so it cannot be switched off from here.";
                return Err(FarscreenError::new(ErrorCode::Unsupported, text));
            };
            me.set_adapter(&a.instance_id, false).await?;
        }
        Self::wait_for_active(me, enabled).await
    }

    /// `pnputil /enable-device` or `/disable-device`, through the administrator prompt.
    async fn set_adapter(&self, instance_id: &str, on: bool) -> Result<()> {
        if !safe_instance_id(instance_id) {
            let text = "The display adapter has an unexpected name.";
            return Err(FarscreenError::new(ErrorCode::Internal, text));
        }
        let program = format!("{}\\System32\\pnputil.exe", system_root());
        let verb = if on {
            "/enable-device"
        } else {
            "/disable-device"
        };
        let state = if on { "on" } else { "off" };
        match self
            .seams
            .elevator
            .run(program, format!("{verb} \"{instance_id}\""))
            .await
        {
            Elevated::Ok => Ok(()),
            Elevated::Cancelled => Err(FarscreenError::new(
                ErrorCode::Cancelled,
                format!(
                    "The virtual display was not switched {state} because Windows did not get administrator permission."
                ),
            )),
            Elevated::Failed => Err(FarscreenError::new(
                ErrorCode::Rejected,
                format!(
                    "Windows could not switch the virtual display {state}. Try it in Device Manager under Display adapters."
                ),
            )),
        }
    }

    async fn wait_for_active(me: Rc<Self>, enabled: bool) -> Result<VirtualDisplayInfo> {
        let deadline = Instant::now() + me.seams.switch_wait;
        loop {
            tokio::time::sleep(me.seams.switch_poll).await;
            if me.closed.get() {
                return Ok(me.virtual_display());
            }
            let info = Self::refresh(&me).await;
            if info.active == enabled {
                return Ok(info);
            }
            if Instant::now() >= deadline {
                let text = if enabled {
                    "The virtual display did not appear. Check the Virtual Display Driver in Device Manager."
                } else {
                    "The virtual display is still attached. Check the Virtual Display Driver in Device Manager."
                };
                return Err(FarscreenError::new(ErrorCode::Unreachable, text));
            }
        }
    }

    async fn read_firewall(me: Rc<Self>) -> bool {
        let exe = me.seams.exe.display().to_string();
        let result = me
            .seams
            .scripts
            .run(firewall_script(&exe), FIREWALL_LIMIT)
            .await;
        let facts = last_json_line(&result.stdout)
            .as_ref()
            .and_then(parse_facts);
        // Unknown means "do not alarm the user".
        let verdict = facts.as_ref().map_or(Verdict::Undecided, verdict);
        if verdict == Verdict::Blocked {
            tracing::info!(
                "Windows Firewall has a rule that blocks incoming connections to Farscreen"
            );
        }
        let reachable = verdict != Verdict::Blocked;
        me.firewall.set(Some((Instant::now(), reachable)));
        reachable
    }

    async fn open(&self, target: &str) -> bool {
        let opened = within(
            OPEN_LIMIT,
            async {
                let task = self.seams.launcher.open(target.to_owned());
                task.await
                    .map_err(|e| FarscreenError::new(ErrorCode::Internal, e.to_string()))
            },
            || FarscreenError::new(ErrorCode::Internal, "timed out"),
        );
        match opened.await {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!("could not open {target}: {}", e.message);
                false
            }
        }
    }
}

async fn do_refresh(me: Rc<Platform>) -> VirtualDisplayInfo {
    if me.closed.get() {
        return me.virtual_display();
    }
    let ping = me.seams.vdd.ping();
    let script = me
        .seams
        .scripts
        .run(INVENTORY_SCRIPT.into(), INVENTORY_LIMIT);
    let (pipe, result) = tokio::join!(ping, script);
    if me.closed.get() {
        return me.virtual_display();
    }
    match last_json_line(&result.stdout)
        .as_ref()
        .and_then(parse_inventory)
    {
        Some(inventory) => *me.inventory.borrow_mut() = Some(inventory),
        None => {
            let late = if result.timed_out { " (timed out)" } else { "" };
            tracing::warn!("display inventory unavailable{late}");
        }
    }
    let names = me.inventory.borrow().as_ref().map(virtual_monitor_names);
    let names = names.unwrap_or_default();
    let changed = *me.names.borrow() != names;
    *me.names.borrow_mut() = names;
    let info = derive_info(me.inventory.borrow().as_ref(), pipe);
    me.set_info(info);
    if changed {
        // Sources classify screens with these names. The command starts now; nobody waits.
        drop(
            me.base
                .bus
                .execute(Command::SourcesRefresh, CommandOrigin::Internal),
        );
    }
    me.virtual_display()
}

/// Characters of a PnP instance id; anything else never reaches the command line.
fn safe_instance_id(id: &str) -> bool {
    (1..=200).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"\\&_.#{}-".contains(&b))
}

/// https anywhere, or http on this computer only. No user names or passwords in it.
pub(crate) fn allowed_url(url: &str) -> Option<String> {
    if url.len() > MAX_URL {
        return None;
    }
    let parsed = Url::parse(url).ok()?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    let loopback = match parsed.host() {
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        Some(Host::Domain(name)) => name.eq_ignore_ascii_case("localhost"),
        None => false,
    };
    match parsed.scheme() {
        "https" if parsed.host().is_some() => Some(parsed.into()),
        "http" if loopback => Some(parsed.into()),
        _ => None,
    }
}

fn same_program(a: &str, b: &Path) -> bool {
    let norm = |s: &str| s.trim().replace('/', "\\").to_lowercase();
    !a.trim().is_empty() && norm(a) == norm(&b.display().to_string())
}

fn watch_settings(base: &BaseDeps, input: Weak<Input>) -> Lease {
    let mut changes = base.store.events().subscribe();
    spawn_scoped("remote input setting", async move {
        while let Some(change) = changes.recv().await {
            let switched = change.changed.contains(&SettingsKey::RemoteInputEnabled);
            if switched && !change.settings.remote_input_enabled {
                let Some(input) = input.upgrade() else { break };
                input.stop();
            }
        }
        Ok(())
    })
}

fn register(me: &Rc<Platform>) {
    let types = [
        CommandType::VirtualDisplayRefresh,
        CommandType::VirtualDisplayEnable,
        CommandType::VirtualDisplayDisable,
        CommandType::AppOpenSystemCast,
        CommandType::InputPointerMove,
        CommandType::InputPointerButton,
        CommandType::InputScroll,
        CommandType::InputText,
        CommandType::InputKey,
    ];
    let weak = Rc::downgrade(me);
    me.base.bus.register(&types, move |command, _origin| {
        let Some(me) = weak.upgrade() else {
            return Box::pin(ready(Ok(())));
        };
        match command {
            Command::VirtualDisplayRefresh => {
                let task = me.refresh_virtual_display();
                Box::pin(async move {
                    task.await;
                    Ok(())
                })
            }
            Command::VirtualDisplayEnable | Command::VirtualDisplayDisable => {
                let task = me.set_virtual_display(command == Command::VirtualDisplayEnable);
                Box::pin(async move { task.await.map(drop) })
            }
            Command::AppOpenSystemCast => me.open_system_cast(),
            other => {
                me.input(&other);
                Box::pin(ready(Ok(())))
            }
        }
    });
}

impl PlatformService for Platform {
    fn virtual_display(&self) -> VirtualDisplayInfo {
        self.info.borrow().clone()
    }

    fn refresh_virtual_display(&self) -> Task<VirtualDisplayInfo> {
        let Some(me) = self.rc() else {
            return Box::pin(ready(self.virtual_display()));
        };
        Box::pin(async move { Self::refresh(&me).await })
    }

    fn set_virtual_display(&self, enabled: bool) -> Task<Result<VirtualDisplayInfo>> {
        let Some(me) = self.rc() else {
            return Box::pin(ready(Err(FarscreenError::new(
                ErrorCode::Internal,
                "Farscreen is closing.",
            ))));
        };
        Box::pin(async move {
            if me.switching.get() {
                let text =
                    "The virtual display is already being switched. Wait a moment and try again.";
                return Err(FarscreenError::new(ErrorCode::Busy, text));
            }
            me.switching.set(true);
            let _switching = Lease::new({
                let me = me.clone();
                move || me.switching.set(false)
            });
            // The administrator prompt takes the focus; the panel must not hide meanwhile.
            let _hold = (me.hold)();
            Self::switch(me.clone(), enabled).await
        })
    }

    fn is_virtual_monitor_name(&self, name: &str) -> bool {
        !name.is_empty()
            && (is_virtual_label(name) || self.names.borrow().contains(&name.trim().to_lowercase()))
    }

    fn open_system_cast(&self) -> Task<Result<()>> {
        let Some(me) = self.rc() else {
            return Box::pin(ready(Ok(())));
        };
        Box::pin(async move {
            // Explorer opens even an unknown scheme, with a "find an app" dialog: check first.
            if me.seams.launcher.scheme_registered(CAST_SCHEME) && me.open(CAST_URI).await {
                return Ok(());
            }
            if me.open(CAST_FALLBACK_URI).await {
                return Ok(());
            }
            let text = "Windows did not open the Cast panel. Press Windows+K to open it.";
            Err(FarscreenError::new(ErrorCode::Internal, text))
        })
    }

    fn input(&self, command: &Command) {
        if !self.closed.get() {
            self.input.handle(command);
        }
    }

    fn check_inbound_reachable(&self, port: u16) -> Task<bool> {
        let Some(me) = self.rc() else {
            return Box::pin(ready(true));
        };
        Box::pin(async move {
            if me.closed.get() || port == 0 {
                return true;
            }
            if let Some((at, reachable)) = me.firewall.get()
                && at.elapsed() < FIREWALL_CACHE
            {
                return reachable;
            }
            let work = me.clone();
            let wait = me.firewall_run.join("firewall check", move || {
                Box::pin(Self::read_firewall(work))
            });
            wait.await.unwrap_or(true)
        })
    }

    fn keep_awake(&self, display: bool) -> Lease {
        if self.closed.get() {
            return Lease::none();
        }
        match self.seams.power.request(display) {
            Ok(request) => {
                let id = self.awake_next.get();
                self.awake_next.set(id + 1);
                self.awake.borrow_mut().insert(id, request);
                let me = self.me.clone();
                Lease::new(move || {
                    let Some(me) = me.upgrade() else { return };
                    let request = me.awake.borrow_mut().remove(&id);
                    drop(request);
                })
            }
            Err(e) => {
                tracing::warn!("Windows did not take the request to stay awake: {e}");
                Lease::none()
            }
        }
    }

    fn login_item(&self) -> Option<bool> {
        if !self.login_allowed {
            return Some(false);
        }
        let command = match self.seams.login.command_line() {
            Ok(Some(command)) => command,
            Ok(None) => return Some(false),
            Err(e) => {
                tracing::warn!("could not read the sign-in entry: {e}");
                return Some(false);
            }
        };
        if !same_program(program_of(&command), &self.seams.exe) {
            return Some(false);
        }
        match self.seams.login.approval() {
            // People can switch start-up apps off in the Task Manager.
            Ok(Some(bytes)) if bytes.first().is_some_and(|b| b & 1 == 1) => None,
            _ => Some(true),
        }
    }

    fn set_login_item(&self, on: bool) -> Result<()> {
        if !self.login_allowed {
            let text = "Development copies of Farscreen do not start at sign-in.";
            return Err(FarscreenError::new(ErrorCode::Unsupported, text));
        }
        let login = &self.seams.login;
        let result = if on {
            let command = login_command(&self.seams.exe);
            login
                .set_command_line(Some(&command))
                .and_then(|()| login.clear_approval())
        } else {
            login.clear_approval().and(login.set_command_line(None))
        };
        result.map_err(|e| {
            tracing::warn!("could not change the sign-in entry: {e}");
            let text = "Windows did not let Farscreen change whether it starts at sign-in.";
            FarscreenError::new(ErrorCode::Internal, text).with_source(e)
        })
    }

    fn open_url(&self, url: &str) -> Task<Result<()>> {
        let (Some(me), Some(target)) = (self.rc(), allowed_url(url)) else {
            let text = "Farscreen does not open this link.";
            return Box::pin(ready(Err(FarscreenError::new(ErrorCode::Invalid, text))));
        };
        Box::pin(async move {
            if me.open(&target).await {
                Ok(())
            } else {
                let text = "Windows did not open the link.";
                Err(FarscreenError::new(ErrorCode::Internal, text))
            }
        })
    }

    fn pick_media(&self, owner: Option<isize>) -> Task<Result<Vec<PathBuf>>> {
        let Some(me) = self.rc() else {
            return Box::pin(ready(Ok(Vec::new())));
        };
        Box::pin(async move {
            // The dialog takes the focus; the panel must not hide meanwhile.
            let _hold = (me.hold)();
            me.seams.picker.pick(owner).await
        })
    }

    fn events(&self) -> &Events<VirtualDisplayInfo> {
        &self.events
    }
}
