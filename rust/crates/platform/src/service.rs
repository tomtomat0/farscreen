//! The platform service: virtual display, Cast panel, firewall check, remote input, keep-awake,
//! sign-in entry, URLs and the file dialog. What only one system does is in `system`.

#[cfg(target_os = "linux")]
#[path = "service/linux.rs"]
mod system;
#[cfg(windows)]
#[path = "service/windows.rs"]
mod system;

#[cfg(all(test, windows))]
pub(crate) use system::{CAST_FALLBACK_URI, CAST_URI};

use crate::input::Input;
use crate::seams::Seams;
use farscreen_core::{
    BaseDeps, Events, HoldPanel, Lease, PlatformService, Result, Task, spawn_logged, spawn_scoped,
    within,
};
use farscreen_model::{
    Command, CommandType, ErrorCode, FarscreenError, SettingsKey, VirtualDisplayInfo,
};
use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::Instant;
use url::{Host, Url};

const FIREWALL_CACHE: Duration = Duration::from_secs(60);
const MAX_URL: usize = 2048;
/// Opening a URI may wait on the system; the caller gives up after this.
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

/// The system services of Farscreen. Registers `virtualDisplay.*`, `app.openSystemCast` and
/// `input.*`, and provides the `virtualDisplay` state slice.
pub struct Platform {
    me: Weak<Self>,
    base: BaseDeps,
    hold: HoldPanel,
    seams: Seams,
    login_allowed: bool,
    info: RefCell<VirtualDisplayInfo>,
    #[cfg(windows)]
    machine: system::Machine,
    refreshing: Joined<VirtualDisplayInfo>,
    switching: Cell<bool>,
    firewall: RefCell<Option<(Instant, system::Firewall)>>,
    firewall_run: Joined<system::Firewall>,
    input: Rc<Input>,
    awake: RefCell<BTreeMap<u64, Box<dyn Any>>>,
    awake_next: Cell<u64>,
    events: Events<VirtualDisplayInfo>,
    closed: Cell<bool>,
    _settings: Lease,
}

impl Platform {
    /// The service with the real system calls.
    pub fn new(deps: PlatformDeps) -> Rc<Self> {
        let login_allowed = !deps.base.app.dev;
        let seams = crate::real_seams(&deps.base.app);
        Self::with_seams(deps, seams, login_allowed)
    }

    pub(crate) fn with_seams(deps: PlatformDeps, seams: Seams, login_allowed: bool) -> Rc<Self> {
        let PlatformDeps { base, hold } = deps;
        let input = Input::new(seams.sink.clone(), seams.input, base.notices.clone());
        seams.power.report_to(base.notices.clone());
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
            #[cfg(windows)]
            machine: system::Machine::default(),
            refreshing: Joined::new(),
            switching: Cell::new(false),
            firewall: RefCell::default(),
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
    pub fn close(&self) -> Task<()> {
        self.closed.set(true);
        let input = self.input.close();
        let awake = std::mem::take(&mut *self.awake.borrow_mut());
        drop(awake);
        self.end_helpers();
        input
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
            Box::pin(system::do_refresh(work))
        });
        let me = me.clone();
        async move { wait.await.unwrap_or_else(|| me.virtual_display()) }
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

fn watch_settings(base: &BaseDeps, input: Weak<Input>) -> Lease {
    let mut changes = base.store.events().subscribe();
    spawn_scoped("remote input setting", async move {
        while let Some(change) = changes.recv().await {
            let switched = change.changed.contains(&SettingsKey::RemoteInputEnabled);
            if switched {
                let Some(input) = input.upgrade() else { break };
                match change.settings.remote_input_enabled {
                    true => input.switched_on(),
                    false => input.stop(),
                }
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
        !name.is_empty() && self.is_virtual_name(name)
    }

    fn open_system_cast(&self) -> Task<Result<()>> {
        let Some(me) = self.rc() else {
            return Box::pin(ready(Ok(())));
        };
        Box::pin(Self::open_cast(me))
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
            let known = me.firewall.borrow().clone();
            if let Some((at, firewall)) = known
                && at.elapsed() < FIREWALL_CACHE
            {
                return firewall.reachable(port);
            }
            let work = me.clone();
            let wait = me.firewall_run.join("firewall check", move || {
                Box::pin(async move {
                    let firewall = Self::read_firewall(work.clone()).await;
                    *work.firewall.borrow_mut() = Some((Instant::now(), firewall.clone()));
                    firewall
                })
            });
            wait.await.is_none_or(|firewall| firewall.reachable(port))
        })
    }

    #[cfg(target_os = "linux")]
    fn unread_firewall(&self) -> Option<&'static str> {
        let known = self.firewall.borrow();
        known.as_ref().and_then(|(_, firewall)| firewall.unread)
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
                tracing::warn!(
                    "{} did not take the request to stay awake: {e}",
                    system::NAME
                );
                Lease::none()
            }
        }
    }

    fn login_item(&self) -> Option<bool> {
        if !self.login_allowed {
            return Some(false);
        }
        self.login_entry()
    }

    fn set_login_item(&self, on: bool) -> Result<()> {
        if !self.login_allowed {
            let text = "Development copies of Farscreen do not start at sign-in.";
            return Err(FarscreenError::new(ErrorCode::Unsupported, text));
        }
        self.write_login_entry(on).map_err(|e| {
            tracing::warn!("could not change the sign-in entry: {e}");
            let text = system::LOGIN_REFUSED;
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
                let text = system::LINK_NOT_OPENED;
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
