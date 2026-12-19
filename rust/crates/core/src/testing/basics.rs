use super::Answers;
use crate::{
    AppInfo, BaseDeps, Events, LanAddress, NetworkInfo, PinnedReceiver, Result, SettingsChanged,
    Store, StoredCredential, Task, WallClock, ids,
};
use farscreen_model::{Settings, SettingsPatch};
use serde_json::Value;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fs;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use tokio::time::Instant;

/// Basic services with a fake store and clock.
pub fn fake_deps() -> (BaseDeps, Rc<FakeStore>, Rc<FakeClock>) {
    let (store, clock) = (FakeStore::new(), FakeClock::new(1_800_000_000_000));
    let app = AppInfo {
        version: "1.2.3".into(),
        data_dir: PathBuf::from("C:/farscreen-test-data"),
        dev: true,
        computer_name: "Study PC".into(),
    };
    let deps = BaseDeps::new(app, store.clone(), clock.clone());
    (deps, store, clock)
}

/// Moves on with the time of tokio, so it stands still in tests with paused time.
pub struct FakeClock(Cell<(u64, Instant)>);

impl FakeClock {
    pub fn new(now_ms: u64) -> Rc<Self> {
        Rc::new(Self(Cell::new((now_ms, Instant::now()))))
    }

    pub fn set(&self, now_ms: u64) {
        self.0.set((now_ms, Instant::now()));
    }
}

impl WallClock for FakeClock {
    fn now_ms(&self) -> u64 {
        let (start, at) = self.0.get();
        start + at.elapsed().as_millis() as u64
    }
}

/// Keeps everything in memory. Settings follow the same rules as in the real store.
#[derive(Default)]
pub struct FakeStore {
    pub settings: RefCell<Rc<Settings>>,
    pub credentials: RefCell<BTreeMap<String, StoredCredential>>,
    pub pinned: RefCell<Vec<PinnedReceiver>>,
    pub values: RefCell<BTreeMap<String, Value>>,
    pub flushes: Rc<Cell<u32>>,
    pub flush_answers: Answers,
    events: Events<SettingsChanged>,
}

impl FakeStore {
    pub fn new() -> Rc<Self> {
        Rc::default()
    }

    /// Changes settings as if the user had done it.
    pub fn change(&self, change: impl FnOnce(&mut Settings)) {
        let mut settings = (*self.settings()).clone();
        change(&mut settings);
        self.replace(settings);
    }

    fn replace(&self, next: Settings) {
        let changed = self.settings().changed_keys(&next);
        if changed.is_empty() {
            return;
        }
        let settings = Rc::new(next);
        self.settings.replace(settings.clone());
        self.events.emit(SettingsChanged {
            settings,
            changed: changed.into(),
        });
    }
}

impl Store for FakeStore {
    fn settings(&self) -> Rc<Settings> {
        self.settings.borrow().clone()
    }
    fn update_settings(&self, patch: SettingsPatch) -> Result<()> {
        patch.check()?;
        self.replace(self.settings().merged(&patch.0));
        Ok(())
    }
    fn reset_settings(&self) {
        self.replace(self.settings().reset());
    }
    fn credential(&self, receiver_id: &str) -> Option<StoredCredential> {
        self.credentials.borrow().get(receiver_id).cloned()
    }
    fn set_credential(&self, receiver_id: &str, credential: Option<StoredCredential>) {
        let mut all = self.credentials.borrow_mut();
        match credential {
            Some(credential) => all.insert(receiver_id.to_owned(), credential),
            None => all.remove(receiver_id),
        };
    }
    fn pinned(&self) -> Vec<PinnedReceiver> {
        self.pinned.borrow().clone()
    }
    fn set_pinned(&self, pinned: Vec<PinnedReceiver>) {
        *self.pinned.borrow_mut() = pinned;
    }
    fn value(&self, key: &str) -> Option<Value> {
        self.values.borrow().get(key).cloned()
    }
    fn set_value(&self, key: &str, value: Option<Value>) {
        let mut all = self.values.borrow_mut();
        match value {
            Some(value) => all.insert(key.to_owned(), value),
            None => all.remove(key),
        };
    }
    fn flush(&self) -> Task<Result<()>> {
        let (flushes, answers) = (self.flushes.clone(), self.flush_answers.clone());
        Box::pin(async move {
            flushes.set(flushes.get() + 1);
            answers.next().await
        })
    }
    fn events(&self) -> &Events<SettingsChanged> {
        &self.events
    }
}

/// One address, 127.0.0.1, until the test sets others.
pub struct FakeNet {
    addresses: RefCell<Vec<LanAddress>>,
    events: Events<Vec<LanAddress>>,
}

impl FakeNet {
    pub fn new() -> Rc<Self> {
        Rc::new(Self {
            addresses: RefCell::new(vec![lan_address([127, 0, 0, 1], 8)]),
            events: Events::new(),
        })
    }

    pub fn set(&self, addresses: Vec<LanAddress>) {
        *self.addresses.borrow_mut() = addresses.clone();
        self.events.emit(addresses);
    }
}

pub fn lan_address(address: [u8; 4], prefix: u8) -> LanAddress {
    LanAddress {
        address: address.into(),
        prefix,
        interface: "test".into(),
        is_virtual: false,
    }
}

impl NetworkInfo for FakeNet {
    fn addresses(&self) -> Vec<LanAddress> {
        self.addresses.borrow().clone()
    }
    fn local_address_for(&self, remote: Option<IpAddr>) -> Ipv4Addr {
        let all = self.addresses.borrow();
        let near = all.iter().find(|a| match remote {
            Some(IpAddr::V4(remote)) => {
                let mask = u32::MAX.checked_shl(32 - u32::from(a.prefix)).unwrap_or(0);
                u32::from(remote) & mask == u32::from(a.address) & mask
            }
            _ => false,
        });
        near.or(all.first())
            .map_or(Ipv4Addr::LOCALHOST, |a| a.address)
    }
    fn events(&self) -> &Events<Vec<LanAddress>> {
        &self.events
    }
}

/// A new folder in the temp folder of the system, deleted with everything in it when dropped.
pub struct TempFolder(PathBuf);

impl TempFolder {
    /// # Panics
    /// When the folder cannot be made.
    #[expect(clippy::new_without_default, reason = "it creates something")]
    pub fn new() -> Self {
        let path = std::env::temp_dir().join(format!("farscreen-test-{}", ids::random_id(9)));
        fs::create_dir(&path).expect("the temp folder can be written");
        Self(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempFolder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
