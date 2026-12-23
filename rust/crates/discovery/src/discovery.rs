//! Finds receivers: wires mDNS, SSDP, Bluetooth, typed addresses and the family settings to the
//! registry.
//!
//! Everything with a life (sockets, record cache, SSDP devices, sweeps) belongs to one task with a
//! mailbox. The registry and the store are services of their own; pins and typed addresses are
//! applied to them directly, without an `await` between reading and writing.

use crate::address::parse_address;
use crate::bluetooth::{
    BleEvent, BleSink, BluetoothSource, MAX_PROBES, Next, RadioSink, Targets, default_source,
    may_probe,
};
use crate::dns::{DnsQuestion, kind, split_name};
use crate::mdns_cache::{CacheEvent, MdnsCache};
use crate::registry::{Registry, family_enabled};
use crate::sockets::{Deliver, Packet, SocketOptions, Sockets, adapter_index};
use crate::ssdp::{SsdpKind, SsdpMessage, usn_device};
use farscreen_core::{
    BaseDeps, Drivers, Event, EventSender, EventStream, LanAddress, Lease, MdnsService,
    NetworkInfo, ReceiverDraft, ReceiverDriver, ReceiverRegistry, Result, SettingsChanged,
    SsdpDevice, Task, events, spawn_logged, within,
};
use farscreen_model::{
    BluetoothState, Command, CommandType, DiscoverySource, ErrorCode, FarscreenError, Receiver,
    ReceiverFamily, SettingsKey,
};
use farscreen_net::address::same_subnet;
use futures_util::stream::FuturesUnordered;
use futures_util::{FutureExt, StreamExt};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::future::ready;
use std::net::{IpAddr, Ipv4Addr};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{Instant, sleep_until};
use tokio_util::sync::CancellationToken;

/// Looks up the addresses of a host name.
pub type ResolveHost = Rc<dyn Fn(String) -> Task<Result<Vec<IpAddr>>>>;

/// Times and sockets. The defaults are those of the app.
#[derive(Clone)]
pub struct DiscoveryOptions {
    /// How long a rescan shows "scanning".
    pub sweep: Duration,
    /// How long drivers may look at a typed address.
    pub probe_timeout: Duration,
    /// Background SSDP search and check of pinned addresses.
    pub interval: Duration,
    /// Off, loopback only, or every address: chosen by the profile of the app.
    pub sockets: SocketOptions,
    /// Host names of typed addresses. Called with a limit of `probe_timeout`.
    pub resolve_host: ResolveHost,
    /// Listens for AirPlay receivers over Bluetooth LE while AirPlay is enabled and the radio is
    /// on. `None` turns that off (tests, development copies); the release profile has it on.
    pub bluetooth: Option<Rc<dyn BluetoothSource>>,
}

impl Default for DiscoveryOptions {
    fn default() -> Self {
        Self {
            sweep: Duration::from_secs(4),
            probe_timeout: Duration::from_secs(6),
            interval: Duration::from_secs(60),
            sockets: SocketOptions::default(),
            resolve_host: Rc::new(|host| Box::pin(lookup(host))),
            bluetooth: default_source(),
        }
    }
}

/// The resolver of the system, IPv4 first. It runs on tokio's blocking pool; callers set a limit.
async fn lookup(host: String) -> Result<Vec<IpAddr>> {
    let found = tokio::net::lookup_host((host.as_str(), 0))
        .await
        .map_err(|error| {
            FarscreenError::new(ErrorCode::Unreachable, "The name was not found.")
                .with_source(error)
        })?;
    let mut addresses: Vec<IpAddr> = found.map(|a| a.ip()).collect();
    addresses.sort_by_key(IpAddr::is_ipv6);
    addresses.dedup();
    Ok(addresses)
}

/// What discovery is made with. The registry is made first, because drivers need it too.
#[derive(Clone)]
pub struct DiscoveryDeps {
    pub base: BaseDeps,
    pub net: Rc<dyn NetworkInfo>,
    pub drivers: Drivers,
    pub registry: Rc<Registry>,
}

/// Pauses between mDNS queries after a start; the last one repeats.
const SCHEDULE_MS: [u64; 6] = [0, 1000, 3000, 9000, 27000, 60000];
/// Answers to our own port cap their TTLs at ten seconds.
const LEGACY_TTL_SEC: u32 = 150;
/// A device that answered searches but stays silent for this many intervals is gone.
const MISSED_INTERVALS: f64 = 3.5;
const SSDP_FETCH_TIMEOUT: Duration = Duration::from_secs(6);
const SSDP_RETRY_MS: u64 = 20_000;
const SSDP_REFETCH_MS: u64 = 300_000;
const MAX_SSDP_DEVICES: usize = 300;
const MAX_SSDP_FETCHES: usize = 6;
/// Adapters come and go in bursts (docking, VPN, resume from sleep).
const NET_SETTLE: Duration = Duration::from_millis(500);
/// Bluetooth listens in windows, not all the time. An Apple TV announces itself about 0.7 times a
/// second (measured: 20 of them for 45 s), so a window of t seconds misses one with a chance of
/// e^(-0.7 t): 10 s, 0.1 %; 6 s, 1.5 %. A sweep (start, rescan, network change) listens 10 s, and
/// every background interval 6 s, a tenth of the time, so the tray costs little battery. A
/// receiver goes offline only when several background windows in a row missed it.
pub(crate) const BT_SWEEP_WINDOW: Duration = Duration::from_secs(10);
pub(crate) const BT_BACKGROUND_WINDOW: Duration = Duration::from_secs(6);
/// Adverts waiting for the owner task; more are dropped by the callback.
const BT_QUEUE: usize = 64;
const FAMILY_KEYS: [SettingsKey; 3] = [
    SettingsKey::EnableCast,
    SettingsKey::EnableDlna,
    SettingsKey::EnableAirplay,
];

struct Ctx {
    deps: DiscoveryDeps,
    options: DiscoveryOptions,
    scanning: Cell<bool>,
    /// The radio, while discovery runs with a Bluetooth source and has heard of it.
    bluetooth: Cell<Option<BluetoothState>>,
}

impl Ctx {
    fn registry(&self) -> &Registry {
        &self.deps.registry
    }

    fn enabled(&self, family: ReceiverFamily) -> bool {
        family_enabled(&self.deps.base.store.settings(), family)
    }

    fn drivers(&self) -> Vec<Rc<dyn ReceiverDriver>> {
        let settings = self.deps.base.store.settings();
        let all = self.deps.drivers.all().into_iter();
        all.filter(|d| family_enabled(&settings, d.family()))
            .cloned()
            .collect()
    }

    /// Every change is announced, so the state never shows an old value.
    fn set_scanning(&self, scanning: bool) {
        if self.scanning.replace(scanning) != scanning {
            self.deps.base.state.invalidate();
        }
    }

    /// True when it changed.
    fn set_bluetooth(&self, state: Option<BluetoothState>) -> bool {
        let changed = self.bluetooth.replace(state) != state;
        if changed {
            self.deps.base.state.invalidate();
        }
        changed
    }

    fn restore_pins(&self) {
        for pin in self.deps.base.store.pinned() {
            for r in pin.receivers.iter().filter(|r| self.enabled(r.family)) {
                if self.registry().get(&r.id).is_none() {
                    self.registry().restore(r);
                }
            }
        }
    }

    /// Remembers the current name and address of a pinned receiver for the next start.
    fn save_pinned(&self, id: &str) {
        let Some(now) = self.registry().get(id).filter(|r| r.pinned == Some(true)) else {
            return;
        };
        let store = &self.deps.base.store;
        let mut pins = store.pinned();
        let old = pins.iter().flat_map(|p| &p.receivers).find(|r| r.id == id);
        let Some(old) = old else { return };
        if old.name == now.name && old.host == now.host && old.port == now.port {
            return;
        }
        for r in pins.iter_mut().flat_map(|p| &mut p.receivers) {
            if r.id == id {
                *r = now.clone();
            }
        }
        store.set_pinned(pins);
    }

    fn unpin(&self, id: &str) {
        let store = &self.deps.base.store;
        let mut pins = store.pinned();
        if !pins.iter().any(|p| p.receivers.iter().any(|r| r.id == id)) {
            return;
        }
        for pin in &mut pins {
            pin.receivers.retain(|r| r.id != id);
        }
        pins.retain(|p| !p.receivers.is_empty());
        store.set_pinned(pins);
        let registry = self.registry();
        registry.set_pinned(id, false);
        let Some(r) = registry.get(id) else { return };
        let unwatched = !r.online || r.source == DiscoverySource::Manual;
        if unwatched && !registry.is_in_use(id) {
            registry.remove(id);
        }
    }
}

/// Asks every enabled driver about an address. Fails only when the name cannot be resolved.
async fn probe(ctx: Rc<Ctx>, address: String) -> Result<Vec<ReceiverDraft>> {
    let host = parse_address(&address)?;
    let limit = ctx.options.probe_timeout;
    let hosts = if host.parse::<IpAddr>().is_ok() {
        vec![host]
    } else {
        let resolve = (ctx.options.resolve_host)(host.clone());
        let late =
            || FarscreenError::new(ErrorCode::Unreachable, "The name was not found in time.");
        let found = within(limit, resolve, late).await.unwrap_or_default();
        if found.is_empty() {
            let text = format!("No device named \"{host}\" was found on the network.");
            return Err(FarscreenError::new(ErrorCode::Unreachable, text));
        }
        found.iter().take(3).map(ToString::to_string).collect()
    };
    let asks = ctx.drivers().into_iter().map(|driver| {
        let hosts = hosts.clone();
        let ask = async move {
            for host in hosts {
                let family = driver.family();
                let Ok(task) = catch_unwind(AssertUnwindSafe(|| driver.probe(host.clone()))) else {
                    tracing::error!("{family}: the driver broke while it looked at {host}");
                    continue;
                };
                match AssertUnwindSafe(task).catch_unwind().await {
                    Ok(Ok(drafts)) if !drafts.is_empty() => return drafts,
                    Ok(Ok(_)) => {}
                    Ok(Err(error)) => tracing::debug!("{family}: nothing at {host}: {error}"),
                    Err(_) => {
                        tracing::error!("{family}: the driver broke while it looked at {host}")
                    }
                }
            }
            Vec::new()
        };
        // Dropping the probe of a driver that takes too long cancels it.
        tokio::time::timeout(limit, ask).map(Result::unwrap_or_default)
    });
    let found = futures_util::future::join_all(asks).await;
    Ok(found.into_iter().flatten().collect())
}

/// Pinned receivers that nothing else keeps an eye on are probed at their address.
async fn check_pinned(ctx: Rc<Ctx>) {
    let watched = |ctx: &Ctx, id: &str| {
        let r = ctx.registry().get(id);
        r.is_some_and(|r| r.online && r.source != DiscoverySource::Manual)
    };
    let checks = ctx.deps.base.store.pinned().into_iter().map(|pin| {
        let ctx = ctx.clone();
        async move {
            let ids: Vec<String> = (pin.receivers.iter())
                .filter(|r| ctx.enabled(r.family))
                .map(|r| r.id.clone())
                .collect();
            if ids.iter().all(|id| watched(&ctx, id)) {
                return;
            }
            let found = probe(ctx.clone(), pin.address).await.unwrap_or_default();
            for draft in &found {
                if !ids.contains(&draft.id) || watched(&ctx, &draft.id) {
                    continue;
                }
                ctx.registry()
                    .upsert(draft.clone(), DiscoverySource::Manual);
                ctx.save_pinned(&draft.id);
            }
            for id in &ids {
                // While a session runs, its own connection is the better witness.
                let seen = found.iter().any(|d| &d.id == id);
                if !seen && !watched(&ctx, id) && !ctx.registry().is_in_use(id) {
                    ctx.registry().mark_offline(id);
                }
            }
        }
    });
    futures_util::future::join_all(checks).await;
}

/// When nothing answered at an IPv4 address that is on none of this computer's networks, says
/// so: receivers are only found on the network they are on, so the likely fix is to change
/// networks. `None` when the address is on one of them, or when no real network is known.
pub fn other_network_hint(host: Ipv4Addr, lan: &[LanAddress]) -> Option<String> {
    if lan.iter().any(|a| same_subnet(a.address, host, a.prefix)) {
        return None;
    }
    let here = lan.iter().find(|a| !a.is_virtual)?;
    let mask = u32::MAX
        .checked_shl(32 - u32::from(here.prefix.min(32)))
        .unwrap_or(0);
    let network = Ipv4Addr::from(u32::from(here.address) & mask);
    Some(format!(
        "No supported receiver answered at {host}. That address is not on the network this PC is connected to \
         ({}, {network}/{}), so the device is probably on another network. Connect this PC to \
         the same network as the device, then try again.",
        here.interface, here.prefix
    ))
}

/// The service that finds receivers. Commands: `discovery.rescan`, `receiver.addByAddress`,
/// `receiver.forget`. State: `receivers` and `scanning`.
pub struct Discovery {
    ctx: Rc<Ctx>,
    running: RefCell<Option<Running>>,
}

struct Running {
    mailbox: EventSender<Msg>,
    stop: CancellationToken,
    /// Closed when the task has ended.
    ended: oneshot::Receiver<()>,
}

impl Discovery {
    /// Registers the commands and the state slices. Nothing is opened before [`start`](Self::start).
    pub fn new(deps: DiscoveryDeps, options: DiscoveryOptions) -> Rc<Self> {
        let ctx = Rc::new(Ctx {
            deps,
            options,
            scanning: Cell::new(false),
            bluetooth: Cell::new(None),
        });
        let me = Rc::new(Self {
            ctx: ctx.clone(),
            running: RefCell::new(None),
        });
        let base = &ctx.deps.base;
        base.state.provide("receivers", {
            let registry = Rc::downgrade(&ctx.deps.registry);
            move |state| {
                if let Some(registry) = registry.upgrade() {
                    state.receivers = registry.list();
                }
            }
        });
        base.state.provide("scanning", {
            let ctx = Rc::downgrade(&ctx);
            move |state| state.scanning = ctx.upgrade().is_some_and(|c| c.scanning.get())
        });
        base.state.provide("bluetooth", {
            let ctx = Rc::downgrade(&ctx);
            move |state| state.bluetooth = ctx.upgrade().and_then(|c| c.bluetooth.get())
        });
        let weak = Rc::downgrade(&me);
        let types = [
            CommandType::DiscoveryRescan,
            CommandType::ReceiverAddByAddress,
            CommandType::ReceiverForget,
        ];
        base.bus.register(&types, move |command, _origin| {
            let Some(me) = weak.upgrade() else {
                return Box::pin(ready(Ok(())));
            };
            match command {
                Command::DiscoveryRescan => {
                    // Progress shows through `scanning`; the sweep begins now, in order.
                    me.send(Msg::Rescan(None));
                    Box::pin(ready(Ok(())))
                }
                Command::ReceiverAddByAddress { address } => {
                    let task = me.add_by_address(address);
                    Box::pin(async move { task.await.map(drop) })
                }
                Command::ReceiverForget { receiver_id } => {
                    me.forget(&receiver_id);
                    Box::pin(ready(Ok(())))
                }
                _ => Box::pin(ready(Ok(()))),
            }
        });
        me
    }

    /// The registry, for the services that need it.
    pub fn registry(&self) -> Rc<Registry> {
        self.ctx.deps.registry.clone()
    }

    /// A sweep is running.
    pub fn scanning(&self) -> bool {
        self.ctx.scanning.get()
    }

    /// Restores pinned receivers, opens the sockets and starts a sweep. Does nothing when running.
    pub fn start(&self) {
        if self.running.borrow().is_some() {
            return;
        }
        let ctx = self.ctx.clone();
        ctx.restore_pins();
        ctx.set_scanning(true);
        let (mailbox, inbox) = events();
        let stop = CancellationToken::new();
        let (done, ended) = oneshot::channel();
        let owner = Owner::new(ctx.clone(), mailbox.clone());
        let settings = ctx.deps.base.store.events().subscribe();
        let net = ctx.deps.net.events().subscribe();
        let task = owner.run(inbox, stop.clone(), settings, net, done);
        let owner_ctx = ctx.clone();
        spawn_logged("discovery", async move {
            // A broken task must not leave "scanning" on for good.
            if let Err(panic) = AssertUnwindSafe(task).catch_unwind().await {
                owner_ctx.set_scanning(false);
                std::panic::resume_unwind(panic);
            }
            Ok(())
        });
        *self.running.borrow_mut() = Some(Running {
            mailbox,
            stop,
            ended,
        });
    }

    /// Ends the sweep and the task at once, also when the returned task is dropped. Awaiting it
    /// waits until the sockets are closed. Late answers are ignored.
    pub fn stop(&self) -> Task<()> {
        let running = self.running.borrow_mut().take();
        let Some(running) = running else {
            return Box::pin(ready(()));
        };
        running.stop.cancel();
        self.ctx.set_scanning(false);
        // Nobody watches the radio any more.
        self.ctx.set_bluetooth(None);
        let ctx = self.ctx.clone();
        Box::pin(async move {
            let _ = running.ended.await;
            ctx.registry().dispose();
        })
    }

    /// Asks again at once. The task ends with the sweep; without discovery running, at once.
    pub fn rescan(&self) -> Task<()> {
        let (reply, done) = oneshot::channel();
        if !self.send(Msg::Rescan(Some(reply))) {
            return Box::pin(ready(()));
        }
        Box::pin(async move {
            let _ = done.await;
        })
    }

    /// Asks every enabled driver about the address, then lists and pins what answered.
    pub fn add_by_address(&self, address: String) -> Task<Result<Vec<Receiver>>> {
        let ctx = self.ctx.clone();
        Box::pin(async move {
            let host = parse_address(&address)?;
            let drafts = probe(ctx.clone(), address.clone()).await?;
            if drafts.is_empty() {
                let elsewhere = host
                    .parse::<Ipv4Addr>()
                    .ok()
                    .and_then(|ip| other_network_hint(ip, &ctx.deps.net.addresses()));
                let text = elsewhere.unwrap_or_else(|| {
                    format!(
                        "No supported receiver answered at {host}. Check the address and that \
                         the device is switched on and on the same network."
                    )
                });
                return Err(FarscreenError::new(ErrorCode::Unreachable, text));
            }
            let registry = ctx.registry();
            let mut receivers = Vec::new();
            for draft in drafts {
                // Keep the live source when discovery already tracks this receiver. Bluetooth
                // alone does not count: the receiver was added by address now.
                let known = (registry.get(&draft.id))
                    .filter(|r| r.online && r.source != DiscoverySource::Bluetooth);
                let source = known.map_or(DiscoverySource::Manual, |r| r.source);
                let id = draft.id.clone();
                registry.upsert(draft, source);
                registry.set_pinned(&id, true);
                receivers.extend(registry.get(&id));
            }
            let address = address.trim().to_owned();
            let store = &ctx.deps.base.store;
            let mut pins = store.pinned();
            for pin in &mut pins {
                pin.receivers
                    .retain(|r| !receivers.iter().any(|n| n.id == r.id));
            }
            pins.retain(|p| !p.receivers.is_empty());
            match pins.iter_mut().find(|p| p.address == address) {
                Some(same) => same.receivers.extend(receivers.iter().cloned()),
                None => pins.push(farscreen_core::PinnedReceiver {
                    address,
                    receivers: receivers.clone(),
                }),
            }
            store.set_pinned(pins);
            Ok(receivers)
        })
    }

    /// Unpins a receiver added by address and forgets its password or pairing.
    pub fn forget(&self, receiver_id: &str) {
        self.ctx.unpin(receiver_id);
        self.ctx.deps.base.store.set_credential(receiver_id, None);
        self.ctx.registry().refresh_paired(receiver_id);
    }

    /// False when discovery is not running.
    fn send(&self, message: Msg) -> bool {
        let running = self.running.borrow();
        running.as_ref().is_some_and(|r| r.mailbox.send(message))
    }

    /// For tests: what the sockets or the record cache would report.
    #[cfg(test)]
    pub(crate) fn inject(&self, message: Msg) -> bool {
        self.send(message)
    }
}

impl Drop for Discovery {
    /// Dropped without [`stop`](Discovery::stop): the task ends anyway, so no scanner, radio
    /// watch or probe outlives the handle.
    fn drop(&mut self) {
        // Dropping the stop task cancels at once; nobody is left to await it.
        drop(self.stop());
    }
}

pub(crate) enum Msg {
    Packet(Packet),
    Rescan(Option<oneshot::Sender<()>>),
    #[cfg(test)]
    Cache(CacheEvent),
    /// Where the open sockets are bound, and their multicast interface.
    #[cfg(test)]
    Sockets(oneshot::Sender<Vec<(std::net::SocketAddr, Ipv4Addr)>>),
}

impl Event for Msg {}

// ---- the task ---------------------------------------------------------------------------------------------

struct SsdpEntry {
    /// Tells a fetch whether its entry is still the same one.
    serial: u64,
    location: String,
    family: ReceiverFamily,
    device: String,
    /// The last description; `None`: not a receiver, or not known yet.
    draft: Option<ReceiverDraft>,
    fetched_at: u64,
    busy: bool,
    /// Gone without news by then.
    expires: u64,
    online: bool,
}

struct Fetch {
    key: String,
    serial: u64,
    driver: Rc<dyn ReceiverDriver>,
    device: SsdpDevice,
}

struct Fetched {
    key: String,
    serial: u64,
    location: String,
    family: ReceiverFamily,
    result: std::result::Result<Result<Option<ReceiverDraft>>, &'static str>,
}

struct Sweep {
    serial: u64,
    until: Instant,
    pinned_done: bool,
    waiters: Vec<oneshot::Sender<()>>,
}

/// The radio's state, as the Bluetooth source reports it.
struct RadioWatch {
    _lease: Lease,
    states: watch::Receiver<Option<BluetoothState>>,
}

/// A Bluetooth scan window. Dropping it stops and drops the scanner first, then the queue.
struct Scan {
    _lease: Lease,
    events: mpsc::Receiver<BleEvent>,
    until: Instant,
}

struct BtProbed {
    address: Ipv4Addr,
    drafts: Vec<ReceiverDraft>,
}

/// The next advert of the open window; `None` when the source ended the scan.
async fn next_advert(scan: &mut Option<Scan>) -> Option<BleEvent> {
    match scan {
        Some(scan) => scan.events.recv().await,
        None => std::future::pending().await,
    }
}

/// The radio's new state; `None` when the source let go of the radio.
async fn next_radio(radio: &mut Option<RadioWatch>) -> Option<Option<BluetoothState>> {
    let Some(radio) = radio else {
        return std::future::pending().await;
    };
    radio.states.changed().await.ok()?;
    Some(*radio.states.borrow_and_update())
}

struct Owner {
    ctx: Rc<Ctx>,
    deliver: Deliver,
    epoch: Instant,
    serial: u64,
    sockets: Option<Sockets>,
    interfaces: Option<String>,
    /// The adapters behind the open sockets, with the numbers they had then.
    adapters: Vec<(String, u32)>,
    net_settle: Option<Instant>,
    background_at: Instant,
    cache: MdnsCache,
    cache_tick_at: Instant,
    mdns_types: Vec<String>,
    query_step: usize,
    query_at: Option<Instant>,
    ssdp_targets: Vec<String>,
    search_again_at: Option<Instant>,
    /// Which advertised services make up a receiver; it is offline when the last one is gone.
    mdns_owners: HashMap<String, (String, ReceiverFamily)>,
    ssdp_entries: HashMap<String, SsdpEntry>,
    ssdp_queue: VecDeque<Fetch>,
    fetches: FuturesUnordered<Task<Fetched>>,
    sweep: Option<Sweep>,
    /// Checks of pinned addresses, with the serial of their sweep.
    checks: FuturesUnordered<Task<Option<u64>>>,
    radio: Option<RadioWatch>,
    scan: Option<Scan>,
    /// Addresses heard over Bluetooth, and the limits on probing them.
    targets: Targets,
    bt_queue: VecDeque<Ipv4Addr>,
    bt_probes: FuturesUnordered<Task<BtProbed>>,
    /// The local addresses that Bluetooth's probe results hold for, sorted.
    bt_net: Vec<Ipv4Addr>,
    /// "Bluetooth is unavailable" was logged since it last worked.
    bt_quiet: bool,
}

impl Owner {
    fn new(ctx: Rc<Ctx>, mailbox: EventSender<Msg>) -> Self {
        let now = Instant::now();
        let interval = ctx.options.interval;
        Self {
            ctx,
            deliver: Rc::new(move |packet| mailbox.send(Msg::Packet(packet))),
            epoch: now,
            serial: 0,
            sockets: None,
            interfaces: None,
            adapters: Vec::new(),
            net_settle: None,
            background_at: now + interval,
            cache: MdnsCache::default(),
            cache_tick_at: now + Duration::from_secs(1),
            mdns_types: Vec::new(),
            query_step: 0,
            query_at: None,
            ssdp_targets: Vec::new(),
            search_again_at: None,
            mdns_owners: HashMap::new(),
            ssdp_entries: HashMap::new(),
            ssdp_queue: VecDeque::new(),
            fetches: FuturesUnordered::new(),
            sweep: None,
            checks: FuturesUnordered::new(),
            radio: None,
            scan: None,
            targets: Targets::default(),
            bt_queue: VecDeque::new(),
            bt_probes: FuturesUnordered::new(),
            bt_net: Vec::new(),
            bt_quiet: false,
        }
    }

    async fn run(
        mut self,
        mut inbox: EventStream<Msg>,
        stop: CancellationToken,
        mut settings: EventStream<SettingsChanged>,
        mut net: EventStream<Vec<LanAddress>>,
        _done: oneshot::Sender<()>,
    ) {
        // Stopped before the task ever ran: open nothing.
        if stop.is_cancelled() {
            return;
        }
        self.watch_radio();
        self.bt_net_changed();
        self.apply_types();
        self.open_sockets(true);
        self.start_sweep(None);
        loop {
            let wake = self.next_wake();
            tokio::select! {
                biased;
                () = stop.cancelled() => break,
                Some(message) = inbox.recv() => self.handle(message),
                Some(change) = settings.recv() => {
                    if change.changed.iter().any(|k| FAMILY_KEYS.contains(k)) {
                        self.apply_families();
                    }
                }
                Some(_) = net.recv() => self.net_settle = Some(Instant::now() + NET_SETTLE),
                Some(done) = self.fetches.next(), if !self.fetches.is_empty() => self.fetched(done),
                Some(sweep) = self.checks.next(), if !self.checks.is_empty() => self.checked(sweep),
                // Before adverts, so that a flood of them cannot hold the end of a window, a
                // radio change or a finished probe back. Those are few: at most MAX_PROBES
                // probes run, and radio states are coalesced.
                () = sleep_until(wake) => self.on_timers(),
                state = next_radio(&mut self.radio) => self.on_radio(state),
                Some(done) = self.bt_probes.next(), if !self.bt_probes.is_empty() => {
                    self.bt_probed(done);
                }
                event = next_advert(&mut self.scan) => self.on_advert(event),
            }
        }
    }

    fn now_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }

    fn next_serial(&mut self) -> u64 {
        self.serial += 1;
        self.serial
    }

    fn next_wake(&self) -> Instant {
        let sweep = self.sweep.as_ref().filter(|s| Instant::now() < s.until);
        [
            self.query_at,
            self.search_again_at,
            self.net_settle,
            sweep.map(|s| s.until),
            self.scan.as_ref().map(|s| s.until),
        ]
        .into_iter()
        .flatten()
        .fold(self.background_at.min(self.cache_tick_at), Instant::min)
    }

    fn handle(&mut self, message: Msg) {
        match message {
            Msg::Packet(Packet::Mdns { message, legacy }) => {
                let min_ttl = if legacy { LEGACY_TTL_SEC } else { 0 };
                self.cache.handle(&message, self.now_ms(), min_ttl);
                self.cache_events();
            }
            Msg::Packet(Packet::Ssdp(message)) => self.on_ssdp(message),
            Msg::Rescan(reply) => {
                // Asked for by the user or after standby, when adapters like to start anew.
                if self.adapters_replaced() {
                    self.open_sockets(false);
                }
                self.start_sweep(reply);
            }
            #[cfg(test)]
            Msg::Cache(event) => self.on_cache_event(event),
            #[cfg(test)]
            Msg::Sockets(reply) => {
                let opened = self.sockets.as_ref().map(Sockets::opened);
                let _ = reply.send(opened.unwrap_or_default());
            }
        }
    }

    fn on_timers(&mut self) {
        let now = Instant::now();
        if self.query_at.is_some_and(|at| at <= now) {
            let questions: Vec<DnsQuestion> = (self.mdns_types.iter())
                .map(|t| DnsQuestion {
                    name: split_name(t),
                    kind: kind::PTR,
                    unicast: false,
                })
                .collect();
            self.send_questions(&questions);
            self.schedule_query(now);
        }
        if self.cache_tick_at <= now {
            self.cache_tick_at = now + Duration::from_secs(1);
            let questions = self.cache.tick(self.now_ms());
            self.send_questions(&questions);
            self.cache_events();
            if self.net_settle.is_none() && self.adapters_replaced() {
                self.net_settle = Some(now + NET_SETTLE);
            }
        }
        if self.search_again_at.is_some_and(|at| at <= now) {
            self.search_again_at = None;
            self.send_search();
        }
        if self.net_settle.is_some_and(|at| at <= now) {
            self.net_settle = None;
            if self.open_sockets(false) {
                self.start_sweep(None);
            }
            self.bt_net_changed();
        }
        if self.scan.as_ref().is_some_and(|s| s.until <= now) {
            self.end_scan();
        }
        if self.background_at <= now {
            self.background_at = now + self.ctx.options.interval;
            self.background();
        }
        self.finish_sweep();
    }

    // ---- sockets and schedules ----------------------------------------------------------------

    /// An adapter went away, or came back so fast that the list of addresses never changed.
    fn adapters_replaced(&self) -> bool {
        (self.adapters.iter()).any(|(name, index)| adapter_index(name) != *index)
    }

    /// (Re)opens sockets when the set of local addresses or an adapter changed. True when it did.
    fn open_sockets(&mut self, force: bool) -> bool {
        let options = &self.ctx.options.sockets;
        if !options.enabled {
            return false;
        }
        let mut list: Vec<Ipv4Addr> = Vec::new();
        let mut adapters: Vec<(String, u32)> = Vec::new();
        for a in self.ctx.deps.net.addresses() {
            if !list.contains(&a.address) {
                list.push(a.address);
                let index = adapter_index(&a.interface);
                adapters.push((a.interface, index));
            }
        }
        let key: Vec<String> = list.iter().map(ToString::to_string).collect();
        let key = key.join(" ");
        let same = self.interfaces.as_ref() == Some(&key) && !self.adapters_replaced();
        if !force && same {
            return false;
        }
        let shown = if key.is_empty() { "no network" } else { &key };
        tracing::info!("looking for receivers on {shown}");
        self.interfaces = Some(key);
        self.adapters = adapters;
        self.sockets = None;
        self.sockets = Some(Sockets::open(&list, options, &self.deliver));
        self.burst();
        true
    }

    fn apply_types(&mut self) {
        let drivers = self.ctx.drivers();
        let mut types: Vec<String> = Vec::new();
        let mut targets: Vec<String> = Vec::new();
        for driver in &drivers {
            for t in driver.mdns_types() {
                let t = t.to_lowercase();
                if !types.contains(&t) {
                    types.push(t);
                }
            }
            for t in driver.ssdp_targets() {
                if !targets.iter().any(|x| x == t) {
                    targets.push((*t).to_owned());
                }
            }
        }
        self.cache.set_types(&types);
        self.mdns_types = types;
        self.ssdp_targets = targets;
        self.cache_events();
        if self.sockets.is_some() {
            self.burst();
        }
    }

    /// Starts the query schedule over: several questions within the next seconds.
    fn burst(&mut self) {
        self.query_step = 0;
        self.schedule_query(Instant::now());
    }

    fn schedule_query(&mut self, now: Instant) {
        let wait = SCHEDULE_MS[self.query_step.min(SCHEDULE_MS.len() - 1)];
        self.query_step += 1;
        self.query_at = Some(now + Duration::from_millis(wait));
    }

    fn send_questions(&self, questions: &[DnsQuestion]) {
        if let Some(sockets) = &self.sockets {
            sockets.query(questions);
        }
    }

    /// Every search goes out twice, because UDP gets lost. Answers come within about 2 s.
    fn search(&mut self) {
        self.send_search();
        self.search_again_at = Some(Instant::now() + Duration::from_millis(700));
    }

    fn send_search(&self) {
        if let Some(sockets) = &self.sockets {
            sockets.search(&self.ssdp_targets);
        }
    }

    fn apply_families(&mut self) {
        let ctx = self.ctx.clone();
        if !ctx.enabled(ReceiverFamily::Airplay) {
            self.bt_clear();
        }
        // Owners first: withdrawn services must not mark receivers offline that a session uses.
        self.mdns_owners
            .retain(|_, (_, family)| ctx.enabled(*family));
        self.ssdp_entries.retain(|_, e| ctx.enabled(e.family));
        let registry = ctx.registry();
        for r in registry.list() {
            if !ctx.enabled(r.family) && !registry.is_in_use(&r.id) {
                registry.remove(&r.id);
            }
        }
        ctx.restore_pins();
        self.apply_types();
        self.start_sweep(None);
    }

    // ---- sweeps ---------------------------------------------------------------------------------

    fn start_sweep(&mut self, waiter: Option<oneshot::Sender<()>>) {
        // Also when a sweep runs already: AirPlay may just have been switched on.
        self.bt_window(BT_SWEEP_WINDOW);
        if let Some(sweep) = &mut self.sweep {
            sweep.waiters.extend(waiter);
            return;
        }
        self.burst();
        self.search();
        let serial = self.next_serial();
        self.sweep = Some(Sweep {
            serial,
            until: Instant::now() + self.ctx.options.sweep,
            pinned_done: false,
            waiters: waiter.into_iter().collect(),
        });
        let check = check_pinned(self.ctx.clone());
        self.checks
            .push(Box::pin(check.map(move |()| Some(serial))));
        self.ctx.set_scanning(true);
    }

    fn checked(&mut self, sweep: Option<u64>) {
        if let Some(current) = &mut self.sweep
            && Some(current.serial) == sweep
        {
            current.pinned_done = true;
        }
        self.finish_sweep();
    }

    fn finish_sweep(&mut self) {
        let done =
            (self.sweep.as_ref()).is_some_and(|s| s.pinned_done && Instant::now() >= s.until);
        if !done {
            return;
        }
        let Some(sweep) = self.sweep.take() else {
            return;
        };
        self.ctx.set_scanning(false);
        for waiter in sweep.waiters {
            let _ = waiter.send(());
        }
    }

    fn background(&mut self) {
        let now = self.now_ms();
        let gone: Vec<String> = (self.ssdp_entries.iter())
            .filter(|(_, e)| e.expires <= now && !e.busy)
            .map(|(key, _)| key.clone())
            .collect();
        for key in gone {
            if let Some(mut entry) = self.ssdp_entries.remove(&key) {
                self.ssdp_offline(&mut entry);
            }
        }
        self.search();
        let check = check_pinned(self.ctx.clone());
        self.checks.push(Box::pin(check.map(|()| None)));
        // A radio that was missing or could not be read may be there now (a dongle, a late
        // driver, resume from sleep).
        if self.radio.is_none() {
            self.watch_radio();
        }
        self.bt_age();
        self.bt_window(BT_BACKGROUND_WINDOW);
    }

    // ---- mDNS -----------------------------------------------------------------------------------

    fn cache_events(&mut self) {
        for event in self.cache.take_events() {
            self.on_cache_event(event);
        }
    }

    fn on_cache_event(&mut self, event: CacheEvent) {
        match event {
            CacheEvent::Up(service) => self.on_mdns_up(&service),
            CacheEvent::Down { kind, name } => self.on_mdns_down(&kind, &name),
        }
    }

    fn on_mdns_up(&mut self, service: &MdnsService) {
        let key = format!("{}\n{}", service.kind, service.name);
        let ctx = self.ctx.clone();
        let registry = ctx.registry();
        for driver in ctx.drivers() {
            let family = driver.family();
            let wanted = driver.mdns_types().iter();
            if !wanted
                .clone()
                .any(|t| t.eq_ignore_ascii_case(&service.kind))
            {
                continue;
            }
            let read = |existing: Option<&Receiver>| {
                let call = AssertUnwindSafe(|| driver.draft_from_mdns(service, existing));
                catch_unwind(call).unwrap_or_else(|_| {
                    let name = &service.name;
                    tracing::warn!("{family}: cannot read the advertisement of \"{name}\"");
                    None
                })
            };
            let own_id = (driver.id_from_mdns(&service.kind, &service.name))
                .or_else(|| self.mdns_owners.get(&key).map(|(id, _)| id.clone()));
            let existing = own_id.as_deref().and_then(|id| registry.get(id));
            let Some(mut draft) = read(existing.as_ref()) else {
                self.on_mdns_down(&service.kind, &service.name);
                continue;
            };
            // The id was not known before: let the driver merge with what another service said.
            if own_id.as_deref() != Some(draft.id.as_str())
                && let Some(existing) = registry.get(&draft.id)
            {
                draft = read(Some(&existing)).unwrap_or(draft);
            }
            let previous = self.mdns_owners.get(&key).map(|(id, _)| id.clone());
            if previous.is_some_and(|id| id != draft.id) {
                self.on_mdns_down(&service.kind, &service.name);
            }
            let id = draft.id.clone();
            self.mdns_owners.insert(key.clone(), (id.clone(), family));
            registry.upsert(draft, DiscoverySource::Mdns);
            ctx.save_pinned(&id);
        }
    }

    fn on_mdns_down(&mut self, kind: &str, name: &str) {
        let Some((id, _)) = self.mdns_owners.remove(&format!("{kind}\n{name}")) else {
            return;
        };
        if !self.mdns_owners.values().any(|(other, _)| *other == id) {
            self.ctx.registry().mark_offline(&id);
        }
    }

    // ---- SSDP -----------------------------------------------------------------------------------

    fn on_ssdp(&mut self, message: SsdpMessage) {
        let device = usn_device(&message.device.usn);
        let registry = self.ctx.deps.registry.clone();
        if message.kind == SsdpKind::Byebye {
            let keys: Vec<String> = (self.ssdp_entries.iter())
                .filter(|(_, e)| e.device == device)
                .map(|(key, _)| key.clone())
                .collect();
            for key in keys {
                if let Some(mut entry) = self.ssdp_entries.remove(&key) {
                    self.ssdp_offline(&mut entry);
                    self.ssdp_entries.insert(key, entry);
                }
            }
            return;
        }
        let now = self.now_ms();
        let interval = self.ctx.options.interval.as_millis() as f64;
        for driver in self.ctx.drivers() {
            let family = driver.family();
            let target = &message.device.target;
            if !driver
                .ssdp_targets()
                .iter()
                .any(|t| t.eq_ignore_ascii_case(target))
            {
                continue;
            }
            let key = format!("{family}\n{device}");
            if !self.ssdp_entries.contains_key(&key) {
                if self.ssdp_entries.len() >= MAX_SSDP_DEVICES {
                    continue;
                }
                let serial = self.next_serial();
                let entry = SsdpEntry {
                    serial,
                    location: String::new(),
                    family,
                    device: device.clone(),
                    draft: None,
                    fetched_at: 0,
                    busy: false,
                    expires: 0,
                    online: false,
                };
                self.ssdp_entries.insert(key.clone(), entry);
            }
            let Some(entry) = self.ssdp_entries.get_mut(&key) else {
                continue;
            };
            // Devices that answer searches are checked every interval; pure announcers get their
            // max-age.
            entry.expires = if message.searched {
                now + (interval * MISSED_INTERVALS) as u64
            } else {
                entry.expires.max(now + message.max_age_sec * 1000)
            };
            if entry.busy {
                continue;
            }
            if entry.location == message.device.location {
                let age = now.saturating_sub(entry.fetched_at);
                if let Some(draft) = &entry.draft {
                    if entry.online {
                        registry.touch(&draft.id);
                    } else {
                        entry.online = true;
                        registry.upsert(draft.clone(), DiscoverySource::Ssdp);
                    }
                    // Names change rarely: no need to read the description on every answer.
                    if age < SSDP_REFETCH_MS {
                        continue;
                    }
                } else if age < SSDP_RETRY_MS {
                    continue;
                }
            }
            entry.busy = true;
            entry.location = message.device.location.clone();
            let serial = entry.serial;
            let device = message.device.clone();
            self.ssdp_queue.push_back(Fetch {
                key,
                serial,
                driver,
                device,
            });
            self.pump();
        }
    }

    fn pump(&mut self) {
        while self.fetches.len() < MAX_SSDP_FETCHES {
            let Some(job) = self.ssdp_queue.pop_front() else {
                return;
            };
            let Fetch {
                key,
                serial,
                driver,
                device,
            } = job;
            let (location, family) = (device.location.clone(), driver.family());
            let task = catch_unwind(AssertUnwindSafe(|| driver.draft_from_ssdp(device)));
            self.fetches.push(Box::pin(async move {
                let result = match task {
                    Err(_) => Err("the driver broke"),
                    Ok(task) => {
                        let caught = AssertUnwindSafe(task).catch_unwind();
                        match tokio::time::timeout(SSDP_FETCH_TIMEOUT, caught).await {
                            Ok(Ok(result)) => Ok(result),
                            Ok(Err(_)) => Err("the driver broke"),
                            Err(_) => Err("no answer in time"),
                        }
                    }
                };
                Fetched {
                    key,
                    serial,
                    location,
                    family,
                    result,
                }
            }));
        }
    }

    fn fetched(&mut self, done: Fetched) {
        let now = self.now_ms();
        let registry = self.ctx.deps.registry.clone();
        // Discovery stopped, or the family was switched off meanwhile.
        if let Some(mut entry) = self.ssdp_entries.remove(&done.key) {
            if entry.serial == done.serial {
                entry.busy = false;
                entry.fetched_at = now;
                match done.result {
                    Ok(Ok(draft)) => {
                        let same =
                            entry.draft.as_ref().map(|d| &d.id) == draft.as_ref().map(|d| &d.id);
                        if entry.draft.is_some() && !same {
                            self.ssdp_offline(&mut entry);
                        }
                        entry.draft = draft.clone();
                        if let Some(draft) = draft {
                            entry.online = true;
                            let id = draft.id.clone();
                            registry.upsert(draft, DiscoverySource::Ssdp);
                            self.ctx.save_pinned(&id);
                        }
                    }
                    Ok(Err(error)) => {
                        let (family, location) = (done.family, &done.location);
                        tracing::debug!("{family}: no description from {location}: {error}");
                    }
                    Err(why) => {
                        let (family, location) = (done.family, &done.location);
                        tracing::debug!("{family}: no description from {location}: {why}");
                    }
                }
            }
            self.ssdp_entries.insert(done.key, entry);
        }
        self.pump();
    }

    fn ssdp_offline(&self, entry: &mut SsdpEntry) {
        if !entry.online {
            return;
        }
        entry.online = false;
        if let Some(draft) = &entry.draft {
            self.ctx.registry().mark_offline(&draft.id);
        }
    }

    // ---- Bluetooth ------------------------------------------------------------------------------

    fn watch_radio(&mut self) {
        let Some(source) = self.ctx.options.bluetooth.clone() else {
            return;
        };
        let (sink, states) = RadioSink::channel();
        let lease = source.watch_radio(sink);
        self.radio = Some(RadioWatch {
            _lease: lease,
            states,
        });
    }

    fn on_radio(&mut self, state: Option<Option<BluetoothState>>) {
        let Some(state) = state else {
            // The source let go of the radio: keep the last state until the next background
            // round looks again.
            self.radio = None;
            return;
        };
        if !self.ctx.set_bluetooth(state) {
            return;
        }
        if state == Some(BluetoothState::On) {
            self.bt_quiet = false;
            self.bt_window(BT_SWEEP_WINDOW);
        } else {
            self.end_scan();
        }
    }

    /// Listens over Bluetooth for `length`, or keeps an open window open that long. Only with a
    /// source, with AirPlay enabled and the radio on.
    fn bt_window(&mut self, length: Duration) {
        let Some(source) = self.ctx.options.bluetooth.clone() else {
            return;
        };
        let on = self.ctx.bluetooth.get() == Some(BluetoothState::On);
        if !on || !self.ctx.enabled(ReceiverFamily::Airplay) {
            return;
        }
        let until = Instant::now() + length;
        if let Some(scan) = &mut self.scan {
            scan.until = scan.until.max(until);
            return;
        }
        let (sink, events) = BleSink::channel(BT_QUEUE);
        let lease = source.scan(sink);
        self.targets.new_window();
        self.scan = Some(Scan {
            _lease: lease,
            events,
            until,
        });
    }

    /// Stops and drops the scanner; adverts still queued are dropped with it.
    fn end_scan(&mut self) {
        self.scan = None;
    }

    /// Forgets everything heard over Bluetooth and cancels its probes.
    fn bt_clear(&mut self) {
        self.end_scan();
        self.targets = Targets::default();
        self.bt_queue.clear();
        self.bt_probes = FuturesUnordered::new();
    }

    fn on_advert(&mut self, event: Option<BleEvent>) {
        let (address, _rssi) = match event {
            Some(BleEvent::Target { address, rssi }) => (address, rssi),
            Some(BleEvent::Unavailable) => {
                // Bluetooth is off, missing or busy: nothing for the user to see.
                if !self.bt_quiet {
                    tracing::debug!(
                        "bluetooth: cannot listen now; trying again at the next window"
                    );
                    self.bt_quiet = true;
                }
                self.end_scan();
                return;
            }
            // The source ended the scan by itself.
            None => {
                self.end_scan();
                return;
            }
        };
        self.bt_quiet = false;
        // Anyone nearby can announce any address.
        if !may_probe(address, &self.ctx.deps.net.addresses()) {
            return;
        }
        let now = Instant::now();
        match self.targets.heard(address, now) {
            // Checked here too, so that the window gets the probe back at once.
            Next::Probe if self.known_elsewhere(address) => self.targets.skipped(address, now),
            Next::Probe => {
                self.bt_queue.push_back(address);
                self.bt_pump();
            }
            Next::Seen(draft) => self.bt_found(&draft, false),
            Next::Nothing => {}
        }
    }

    /// Whether an AirPlay receiver at the address is online through another source already.
    fn known_elsewhere(&self, address: Ipv4Addr) -> bool {
        let host = address.to_string();
        self.ctx.registry().list().iter().any(|r| {
            r.online
                && r.family == ReceiverFamily::Airplay
                && r.host == host
                && r.source != DiscoverySource::Bluetooth
        })
    }

    /// Probes queued addresses with the AirPlay driver only: a read-only look that shows nothing
    /// on the TV.
    fn bt_pump(&mut self) {
        while self.bt_probes.len() < MAX_PROBES {
            let Some(address) = self.bt_queue.pop_front() else {
                return;
            };
            if self.known_elsewhere(address) {
                self.targets.skipped(address, Instant::now());
                continue;
            }
            let driver = self.ctx.deps.drivers.airplay.clone();
            let limit = self.ctx.options.probe_timeout;
            let task = catch_unwind(AssertUnwindSafe(|| driver.probe(address.to_string())));
            self.bt_probes.push(Box::pin(async move {
                let broke =
                    || tracing::error!("airplay: the driver broke while it looked at {address}");
                let drafts = match task {
                    Ok(task) => {
                        let caught = AssertUnwindSafe(task).catch_unwind();
                        // Dropping a probe that takes too long cancels it.
                        match tokio::time::timeout(limit, caught).await {
                            Ok(Ok(Ok(drafts))) => drafts,
                            Ok(Ok(Err(error))) => {
                                tracing::debug!("airplay: nothing at {address}: {error}");
                                Vec::new()
                            }
                            Ok(Err(_)) => {
                                broke();
                                Vec::new()
                            }
                            Err(_) => Vec::new(),
                        }
                    }
                    Err(_) => {
                        broke();
                        Vec::new()
                    }
                };
                BtProbed { address, drafts }
            }));
        }
    }

    fn bt_probed(&mut self, done: BtProbed) {
        let quiet = self.bt_quiet_after();
        let (found, lost) = (self.targets).probed(done.address, done.drafts, Instant::now(), quiet);
        if let Some(id) = lost {
            // Still heard, but no longer reachable from here (another network, say).
            self.bt_offline(&id);
        }
        if let Some(draft) = found {
            self.bt_found(&draft, true);
        }
        self.bt_pump();
    }

    /// Marks a receiver offline that only Bluetooth keeps online. False when it is not ours.
    fn bt_offline(&self, id: &str) -> bool {
        let registry = self.ctx.registry();
        let ours = registry.get(id);
        if !ours.is_some_and(|r| r.online && r.source == DiscoverySource::Bluetooth) {
            return false;
        }
        // While a session runs, its own connection is the better witness.
        if !registry.is_in_use(id) {
            registry.mark_offline(id);
        }
        true
    }

    /// Receivers on routed networks become reachable or not with the local addresses, which
    /// the socket code may not look at (it can be off).
    fn bt_net_changed(&mut self) {
        let mut key: Vec<Ipv4Addr> = self
            .ctx
            .deps
            .net
            .addresses()
            .iter()
            .map(|a| a.address)
            .collect();
        key.sort();
        if self.bt_net == key {
            return;
        }
        self.bt_net = key;
        self.targets.network_changed(Instant::now());
        self.bt_window(BT_SWEEP_WINDOW);
    }

    /// How long a receiver known only over Bluetooth may stay silent before it goes offline.
    fn bt_quiet_after(&self) -> Duration {
        self.ctx.options.interval.mul_f64(MISSED_INTERVALS)
    }

    /// A receiver heard over Bluetooth is there. `fresh`: straight from a probe, with any news.
    fn bt_found(&self, draft: &ReceiverDraft, fresh: bool) {
        let registry = self.ctx.registry();
        let (now, quiet) = (Instant::now(), self.bt_quiet_after());
        // The address it is listed at keeps it while that address is heard and answers, so a
        // machine that answers as this receiver cannot take it over. Otherwise it moved.
        let held = |host: &str| {
            let address = host.parse::<Ipv4Addr>().ok();
            address.is_some_and(|a| self.targets.holds(a, &draft.id, now, quiet))
        };
        match registry.get(&draft.id).filter(|r| r.online) {
            // Another source keeps it online and knows more (mDNS merges several services).
            Some(r) if r.source != DiscoverySource::Bluetooth => registry.touch(&r.id),
            Some(r) if r.host != draft.host && held(&r.host) => registry.touch(&r.id),
            // Only an advert came: say it is still there.
            Some(r) if r.host == draft.host && !fresh => registry.touch(&r.id),
            _ => {
                registry.upsert(draft.clone(), DiscoverySource::Bluetooth);
                self.ctx.save_pinned(&draft.id);
            }
        }
    }

    /// Receivers known only over Bluetooth go offline when their adverts stop, like silent SSDP
    /// devices; the registry drops them a little later.
    fn bt_age(&mut self) {
        let quiet = self.bt_quiet_after();
        let mut targets = std::mem::take(&mut self.targets);
        // A receiver in use stays online, and so does its address.
        targets.age(Instant::now(), quiet, |id| {
            self.bt_offline(id) && self.ctx.registry().is_in_use(id)
        });
        self.targets = targets;
    }
}
