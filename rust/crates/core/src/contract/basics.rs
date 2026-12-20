//! Results, tasks, the basic services, settings and the network.

use crate::{CommandBus, Event, EventStream, Events, Notices, StateHub, empty_state, spawn_logged};
use farscreen_model::{ErrorCode, FarscreenError, Receiver, Settings, SettingsKey, SettingsPatch};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt;
use std::future::{Future, ready};
use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::pin::Pin;
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

pub type Result<T, E = FarscreenError> = std::result::Result<T, E>;

/// Lazy like every Rust future, owns everything it needs and stays on its thread. Dropping it
/// cancels the operation.
pub type Task<T> = Pin<Box<dyn Future<Output = T> + 'static>>;

/// An object with exactly one listener. The queue exists before the object starts, so no event
/// is lost. The compiler needs `let handle: Rc<dyn Trait> = Rc::new(...)` on the way in.
pub struct Opened<T: ?Sized, E: Event> {
    pub handle: Rc<T>,
    pub events: EventStream<E>,
}

/// The answer of everything that a receiver or device cannot do.
pub fn unsupported<T: 'static>() -> Task<Result<T>> {
    let text = "This is not supported by the receiver.";
    Box::pin(ready(Err(FarscreenError::new(
        ErrorCode::Unsupported,
        text,
    ))))
}

/// What every service is made with.
#[derive(Clone)]
pub struct BaseDeps {
    pub app: Rc<AppInfo>,
    pub store: Rc<dyn Store>,
    pub state: Rc<StateHub>,
    pub bus: Rc<CommandBus>,
    pub notices: Rc<Notices>,
    pub clock: Rc<dyn WallClock>,
}

impl BaseDeps {
    /// Makes the hub, the bus and the notices, and keeps settings and notices in the state.
    pub fn new(app: AppInfo, store: Rc<dyn Store>, clock: Rc<dyn WallClock>) -> Self {
        let state = StateHub::new(empty_state(&app.version));
        let notices = Notices::new(clock.clone());
        let bus = CommandBus::new({
            let store = store.clone();
            move || store.settings()
        });
        state.provide("settings", {
            let store = store.clone();
            move |state| state.settings = (*store.settings()).clone()
        });
        state.provide("notices", {
            let notices = notices.clone();
            move |state| state.notices = notices.list()
        });
        invalidate_on(store.events(), &state);
        invalidate_on(notices.events(), &state);
        Self {
            app: Rc::new(app),
            store,
            state,
            bus,
            notices,
            clock,
        }
    }

    /// The name other devices see: `Settings::device_name`, or without one that of the computer.
    /// It can change, so ask when it is needed.
    pub fn device_name(&self) -> String {
        let settings = self.store.settings();
        if settings.device_name.is_empty() {
            self.app.computer_name.clone()
        } else {
            settings.device_name.clone()
        }
    }
}

fn invalidate_on<E: Event + Clone>(events: &Events<E>, state: &Rc<StateHub>) {
    let (mut events, state) = (events.subscribe(), Rc::downgrade(state));
    spawn_logged("state updates", async move {
        while events.recv().await.is_some() {
            let Some(state) = state.upgrade() else { break };
            state.invalidate();
        }
        Ok(())
    });
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppInfo {
    pub version: String,
    pub data_dir: PathBuf,
    /// Not a release build: own data folder, port and name.
    pub dev: bool,
    /// What is shown to others is [`BaseDeps::device_name`].
    pub computer_name: String,
}

/// Dates for the state and for files. Durations use `tokio::time::Instant`.
pub trait WallClock {
    /// Milliseconds since 1970.
    fn now_ms(&self) -> u64;
}

pub struct SystemClock;

impl WallClock for SystemClock {
    fn now_ms(&self) -> u64 {
        let since = SystemTime::now().duration_since(UNIX_EPOCH);
        since.map_or(0, |d| d.as_millis() as u64)
    }
}

// ---- settings and secrets ---------------------------------------------------------------------------

/// What a receiver asked for once and gets again by itself.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct StoredCredential {
    pub password: Option<String>,
    /// Keys made by pairing. Their meaning belongs to the driver.
    pub pairing: Option<BTreeMap<String, String>>,
}

impl fmt::Debug for StoredCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredCredential")
            .field("password", &self.password.as_ref().map(|_| "***"))
            .field("pairing", &self.pairing.as_ref().map(|_| "***"))
            .finish()
    }
}

/// Receivers the user added by address.
#[derive(Debug, Clone, PartialEq)]
pub struct PinnedReceiver {
    pub address: String,
    pub receivers: Vec<Receiver>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SettingsChanged {
    pub settings: Rc<Settings>,
    pub changed: Rc<[SettingsKey]>,
}

impl Event for SettingsChanged {}

/// Everything that outlives the process. Changes are saved a little later; only
/// [`flush`](Store::flush) waits for the disk.
pub trait Store {
    fn settings(&self) -> Rc<Settings>;
    /// Changes nothing when a value is not usable.
    fn update_settings(&self, patch: SettingsPatch) -> Result<()>;
    fn reset_settings(&self);
    fn credential(&self, receiver_id: &str) -> Option<StoredCredential>;
    fn set_credential(&self, receiver_id: &str, credential: Option<StoredCredential>);
    fn pinned(&self) -> Vec<PinnedReceiver>;
    fn set_pinned(&self, pinned: Vec<PinnedReceiver>);
    fn value(&self, key: &str) -> Option<Value>;
    /// `None` removes the value from the file.
    fn set_value(&self, key: &str, value: Option<Value>);
    fn flush(&self) -> Task<Result<()>>;
    fn events(&self) -> &Events<SettingsChanged>;
}

// ---- network ------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanAddress {
    pub address: Ipv4Addr,
    pub prefix: u8,
    pub interface: String,
    /// Belongs to a virtual machine, a VPN or the like.
    pub is_virtual: bool,
}

/// The whole list, so only the newest counts.
impl Event for Vec<LanAddress> {
    fn replaces(&self, _older: &Self) -> bool {
        true
    }
}

pub trait NetworkInfo {
    /// Usable addresses, best first.
    fn addresses(&self) -> Vec<LanAddress>;
    /// The address of ours that `remote` can reach. Without one, the best of all.
    fn local_address_for(&self, remote: Option<IpAddr>) -> Ipv4Addr;
    fn events(&self) -> &Events<Vec<LanAddress>>;
}
