//! All known receivers with their bookkeeping: online state, ageing, pinning and use by sessions.

use farscreen_core::{
    Events, Lease, ReceiverDraft, ReceiverRegistry, RegistryEvent, StateHub, Store, WallClock,
    spawn_scoped,
};
use farscreen_model::{DiscoverySource, Receiver, ReceiverFamily, Settings};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::rc::{Rc, Weak};
use std::time::Duration;

/// Offline receivers stay visible this long: they may just be restarting.
pub const DROP_AFTER: Duration = Duration::from_secs(60);
/// Browser pages (source `web`) go much sooner: the browser driver reports them gone only after
/// its own grace time for reloads, and a closed tab does not come back by itself.
pub const WEB_DROP_AFTER: Duration = Duration::from_secs(3);

/// Whether the settings let discovery look for this family. Browser pages are always welcome.
pub fn family_enabled(settings: &Settings, family: ReceiverFamily) -> bool {
    match family {
        ReceiverFamily::Browser => true,
        ReceiverFamily::Cast => settings.enable_cast,
        ReceiverFamily::Dlna => settings.enable_dlna,
        ReceiverFamily::Airplay => settings.enable_airplay,
    }
}

/// What the registry is made with.
#[derive(Clone)]
pub struct RegistryDeps {
    pub store: Rc<dyn Store>,
    pub state: Rc<StateHub>,
    pub clock: Rc<dyn WallClock>,
    /// [`DROP_AFTER`] in the app.
    pub drop_after: Duration,
    /// [`WEB_DROP_AFTER`] in the app; never longer than `drop_after`.
    pub web_drop_after: Duration,
}

#[derive(Default)]
struct Entries {
    receivers: BTreeMap<String, Receiver>,
    in_use: BTreeSet<String>,
    pinned: BTreeSet<String>,
    drops: HashMap<String, Lease>,
}

/// The receiver list of the app. Lives on the core thread; every method returns at once.
pub struct Registry {
    me: Weak<Self>,
    deps: RegistryDeps,
    entries: RefCell<Entries>,
    events: Events<RegistryEvent>,
}

/// Everything users or drivers can notice: all but `last_seen`.
fn differs(old: &Receiver, new: &Receiver) -> bool {
    Receiver {
        last_seen: new.last_seen,
        ..old.clone()
    } != *new
}

impl Registry {
    /// An empty list.
    pub fn new(deps: RegistryDeps) -> Rc<Self> {
        let web_drop_after = deps.web_drop_after.min(deps.drop_after);
        let deps = RegistryDeps {
            web_drop_after,
            ..deps
        };
        Rc::new_cyclic(|me| Self {
            me: me.clone(),
            deps,
            entries: RefCell::default(),
            events: Events::new(),
        })
    }

    /// Whether a session uses the receiver.
    pub fn is_in_use(&self, id: &str) -> bool {
        self.entries.borrow().in_use.contains(id)
    }

    /// A pinned receiver remembered from an earlier run: shown offline until it answers.
    pub fn restore(&self, receiver: &Receiver) {
        let paired = self.has_credential(&receiver.id);
        let mut entries = self.entries.borrow_mut();
        entries.pinned.insert(receiver.id.clone());
        let base = entries
            .receivers
            .get(&receiver.id)
            .cloned()
            .unwrap_or_else(|| Receiver {
                online: false,
                source: DiscoverySource::Manual,
                ..receiver.clone()
            });
        let next = Receiver {
            pinned: Some(true),
            paired,
            ..base
        };
        entries.receivers.insert(receiver.id.clone(), next);
        let cancelled = entries.drops.remove(&receiver.id);
        drop(entries);
        drop(cancelled);
        self.changed();
    }

    /// The receiver answered again without any news.
    pub fn touch(&self, id: &str) {
        let now = self.deps.clock.now_ms();
        if let Some(r) = self.entries.borrow_mut().receivers.get_mut(id) {
            r.last_seen = now;
        }
    }

    /// Added by address, so kept across restarts and while offline.
    pub fn set_pinned(&self, id: &str, pinned: bool) {
        let mut entries = self.entries.borrow_mut();
        if pinned {
            entries.pinned.insert(id.to_owned());
        } else {
            entries.pinned.remove(id);
        }
        let Some(r) = entries.receivers.get_mut(id) else {
            return;
        };
        if r.pinned.unwrap_or(false) == pinned {
            return;
        }
        r.pinned = pinned.then_some(true);
        let online = r.online;
        let cancelled = if pinned {
            entries.drops.remove(id)
        } else {
            None
        };
        drop(entries);
        drop(cancelled);
        if !pinned && !online {
            self.schedule_drop(id);
        }
        self.changed();
    }

    /// Stops the timers that remove offline receivers.
    pub fn dispose(&self) {
        let drops = std::mem::take(&mut self.entries.borrow_mut().drops);
        drop(drops);
    }

    fn has_credential(&self, id: &str) -> bool {
        self.deps.store.credential(id).is_some_and(|c| {
            c.password.is_some() || c.pairing.as_ref().is_some_and(|p| !p.is_empty())
        })
    }

    fn schedule_drop(&self, id: &str) {
        let entries = self.entries.borrow();
        let blocked = entries.drops.contains_key(id)
            || entries.in_use.contains(id)
            || entries.pinned.contains(id);
        let web = entries
            .receivers
            .get(id)
            .is_some_and(|r| r.source == DiscoverySource::Web);
        drop(entries);
        if blocked {
            return;
        }
        let wait = if web {
            self.deps.web_drop_after
        } else {
            self.deps.drop_after
        };
        let (me, key) = (self.me.clone(), id.to_owned());
        let lease = spawn_scoped("dropping a receiver", async move {
            tokio::time::sleep(wait).await;
            if let Some(registry) = me.upgrade() {
                registry.drop_due(&key);
            }
            Ok(())
        });
        let mut entries = self.entries.borrow_mut();
        entries.drops.insert(id.to_owned(), lease);
    }

    fn drop_due(&self, id: &str) {
        let mut entries = self.entries.borrow_mut();
        // The lease belongs to the task that runs now. Aborting it is harmless: it does not wait
        // again before it ends.
        let own = entries.drops.remove(id);
        let gone = !entries.in_use.contains(id)
            && !entries.pinned.contains(id)
            && entries.receivers.get(id).is_some_and(|r| !r.online);
        drop(entries);
        drop(own);
        if gone {
            self.remove(id);
        }
    }

    fn cancel_drop(&self, id: &str) {
        let lease = self.entries.borrow_mut().drops.remove(id);
        drop(lease);
    }

    fn changed(&self) {
        self.events.emit(RegistryEvent::Changed);
        self.deps.state.invalidate();
    }
}

impl ReceiverRegistry for Registry {
    /// By name without regard to case, then by id.
    fn list(&self) -> Vec<Receiver> {
        let mut all: Vec<Receiver> = self.entries.borrow().receivers.values().cloned().collect();
        all.sort_by(|a, b| {
            let names = a.name.to_lowercase().cmp(&b.name.to_lowercase());
            names
                .then_with(|| a.name.cmp(&b.name))
                .then_with(|| a.id.cmp(&b.id))
        });
        all
    }

    fn get(&self, id: &str) -> Option<Receiver> {
        self.entries.borrow().receivers.get(id).cloned()
    }

    fn upsert(&self, draft: ReceiverDraft, source: DiscoverySource) -> Receiver {
        let paired = self.has_credential(&draft.id);
        let now = self.deps.clock.now_ms();
        let mut entries = self.entries.borrow_mut();
        let pinned = entries.pinned.contains(&draft.id).then_some(true);
        // Bluetooth is the weakest witness: it never replaces a source that keeps the receiver
        // online, and a receiver added by address stays one.
        let source = match entries.receivers.get(&draft.id) {
            _ if source != DiscoverySource::Bluetooth => source,
            _ if pinned.is_some() => DiscoverySource::Manual,
            Some(old) if old.online => old.source,
            _ => source,
        };
        let next = Receiver {
            id: draft.id,
            family: draft.family,
            name: draft.name,
            kind: draft.kind,
            model: draft.model,
            manufacturer: draft.manufacturer,
            host: draft.host,
            port: draft.port,
            capabilities: draft.capabilities,
            auth: draft.auth,
            note: draft.note,
            paired,
            source,
            online: true,
            last_seen: now,
            pinned,
            meta: draft.meta,
        };
        let previous = entries.receivers.insert(next.id.clone(), next.clone());
        let cancelled = entries.drops.remove(&next.id);
        drop(entries);
        drop(cancelled);
        if previous.as_ref().is_none_or(|p| differs(p, &next)) {
            self.changed();
        }
        if !previous.is_some_and(|p| p.online) {
            self.events
                .emit(RegistryEvent::Online(Rc::new(next.clone())));
        }
        next
    }

    fn mark_offline(&self, id: &str) {
        let mut entries = self.entries.borrow_mut();
        let Some(r) = entries.receivers.get_mut(id) else {
            return;
        };
        let went = r.online;
        r.online = false;
        let offline = r.clone();
        drop(entries);
        if went {
            self.changed();
            self.events.emit(RegistryEvent::Offline(Rc::new(offline)));
        }
        self.schedule_drop(id);
    }

    fn remove(&self, id: &str) {
        self.cancel_drop(id);
        let Some(mut r) = self.entries.borrow_mut().receivers.remove(id) else {
            return;
        };
        self.changed();
        if r.online {
            r.online = false;
            self.events.emit(RegistryEvent::Offline(Rc::new(r)));
        }
    }

    fn refresh_paired(&self, id: &str) {
        let paired = self.has_credential(id);
        let mut entries = self.entries.borrow_mut();
        let Some(r) = entries.receivers.get_mut(id).filter(|r| r.paired != paired) else {
            return;
        };
        r.paired = paired;
        drop(entries);
        self.changed();
    }

    fn set_in_use(&self, id: &str, in_use: bool) {
        if in_use {
            self.entries.borrow_mut().in_use.insert(id.to_owned());
            self.cancel_drop(id);
            return;
        }
        let mut entries = self.entries.borrow_mut();
        if !entries.in_use.remove(id) {
            return;
        }
        let receiver = entries.receivers.get(id).map(|r| (r.online, r.family));
        drop(entries);
        let Some((online, family)) = receiver else {
            return;
        };
        // Its family was switched off while a session used it.
        if !family_enabled(&self.deps.store.settings(), family) {
            self.remove(id);
        } else if !online {
            self.schedule_drop(id);
        }
    }

    fn events(&self) -> &Events<RegistryEvent> {
        &self.events
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use farscreen_core::StoredCredential;
    use farscreen_core::testing::{FakeStore, drain, fake_deps, receiver_draft};

    fn registry(drop_after: Duration) -> (Rc<Registry>, Rc<FakeStore>) {
        let (deps, store, clock) = fake_deps();
        let registry = Registry::new(RegistryDeps {
            store: store.clone(),
            state: deps.state,
            clock,
            drop_after,
            web_drop_after: WEB_DROP_AFTER,
        });
        (registry, store)
    }

    fn draft(id: &str) -> ReceiverDraft {
        receiver_draft(id, ReceiverFamily::Cast)
    }

    fn sleep(ms: u64) -> tokio::time::Sleep {
        tokio::time::sleep(Duration::from_millis(ms))
    }

    fn names(events: Vec<RegistryEvent>) -> Vec<String> {
        let name = |e: RegistryEvent| match e {
            RegistryEvent::Changed => "change".to_owned(),
            RegistryEvent::Online(r) => format!("online {}", r.id),
            RegistryEvent::Offline(r) => format!("offline {}", r.id),
        };
        events.into_iter().map(name).collect()
    }

    #[tokio::test(flavor = "local", start_paused = true)]
    async fn registry_events_ageing_use_and_pinning() {
        let (reg, store) = registry(Duration::from_millis(15));
        let mut events = reg.events().subscribe();
        reg.upsert(draft("a"), DiscoverySource::Mdns);
        reg.upsert(draft("a"), DiscoverySource::Mdns);
        assert_eq!(names(drain(&mut events)), ["change", "online a"]);
        let renamed = ReceiverDraft {
            name: "New".into(),
            ..draft("a")
        };
        reg.upsert(renamed, DiscoverySource::Mdns);
        assert_eq!(names(drain(&mut events)), ["change"]);
        reg.set_in_use("a", true);
        reg.mark_offline("a");
        sleep(30).await;
        assert_eq!(reg.get("a").map(|r| r.online), Some(false));
        reg.set_in_use("a", false);
        sleep(30).await;
        assert_eq!(reg.get("a"), None);
        reg.upsert(draft("b"), DiscoverySource::Manual);
        reg.set_pinned("b", true);
        reg.mark_offline("b");
        sleep(30).await;
        assert_eq!(reg.get("b").and_then(|r| r.pinned), Some(true));
        reg.set_pinned("b", false);
        sleep(30).await;
        assert_eq!(reg.get("b"), None);
        reg.upsert(draft("c"), DiscoverySource::Web);
        let password = StoredCredential {
            password: Some("x".into()),
            pairing: None,
        };
        store.set_credential("c", Some(password));
        reg.refresh_paired("c");
        assert_eq!(reg.get("c").map(|r| r.paired), Some(true));
    }

    #[tokio::test(flavor = "local", start_paused = true)]
    async fn browser_pages_that_are_gone_leave_the_list_within_seconds_other_receivers_after_a_minute()
     {
        let (reg, _store) = registry(DROP_AFTER);
        let ms = |d: Duration| d.as_millis() as u64;
        reg.upsert(draft("page"), DiscoverySource::Web);
        reg.upsert(draft("tv"), DiscoverySource::Mdns);
        reg.mark_offline("page");
        reg.mark_offline("tv");
        sleep(ms(WEB_DROP_AFTER) + 1).await;
        assert_eq!(reg.get("page"), None, "the page is removed");
        let tv = reg.get("tv").map(|r| r.online);
        assert_eq!(tv, Some(false), "the TV may just be restarting");
        sleep(ms(DROP_AFTER)).await;
        assert_eq!(reg.get("tv"), None);
        // A page that is still in use stays until its session lets go.
        reg.upsert(draft("page"), DiscoverySource::Web);
        reg.set_in_use("page", true);
        reg.mark_offline("page");
        sleep(ms(DROP_AFTER)).await;
        assert_eq!(reg.get("page").map(|r| r.online), Some(false));
        reg.set_in_use("page", false);
        sleep(ms(WEB_DROP_AFTER) + 1).await;
        assert_eq!(reg.get("page"), None);
        assert!(WEB_DROP_AFTER <= Duration::from_secs(5));
        reg.dispose();
    }

    #[tokio::test(flavor = "local", start_paused = true)]
    async fn a_receiver_that_comes_back_is_not_dropped_and_dispose_stops_the_timers() {
        let (reg, _store) = registry(Duration::from_millis(15));
        reg.upsert(draft("a"), DiscoverySource::Mdns);
        reg.mark_offline("a");
        reg.upsert(draft("a"), DiscoverySource::Mdns);
        sleep(30).await;
        assert_eq!(reg.get("a").map(|r| r.online), Some(true));
        reg.mark_offline("a");
        reg.dispose();
        sleep(30).await;
        assert!(reg.get("a").is_some());
    }

    #[tokio::test(flavor = "local", start_paused = true)]
    async fn bluetooth_never_downgrades_a_receiver_and_every_other_source_upgrades_it() {
        let (reg, _store) = registry(DROP_AFTER);
        let source = |id: &str| reg.get(id).map(|r| r.source);
        reg.upsert(draft("a"), DiscoverySource::Mdns);
        reg.upsert(draft("a"), DiscoverySource::Bluetooth);
        assert_eq!(source("a"), Some(DiscoverySource::Mdns));
        // Gone from mDNS but still heard over Bluetooth.
        reg.mark_offline("a");
        reg.upsert(draft("a"), DiscoverySource::Bluetooth);
        assert_eq!(source("a"), Some(DiscoverySource::Bluetooth));
        for other in [
            DiscoverySource::Ssdp,
            DiscoverySource::Mdns,
            DiscoverySource::Manual,
        ] {
            reg.upsert(draft("a"), other);
            assert_eq!(source("a"), Some(other));
            reg.upsert(draft("a"), DiscoverySource::Bluetooth);
            assert_eq!(source("a"), Some(other));
        }
        // Added by address: stays so, also while offline.
        reg.upsert(draft("p"), DiscoverySource::Bluetooth);
        reg.set_pinned("p", true);
        reg.mark_offline("p");
        reg.upsert(draft("p"), DiscoverySource::Bluetooth);
        assert_eq!(source("p"), Some(DiscoverySource::Manual));
        reg.dispose();
    }

    #[tokio::test(flavor = "local", start_paused = true)]
    async fn the_list_is_sorted_by_name() {
        let (deps, store, clock) = fake_deps();
        let reg = Registry::new(RegistryDeps {
            store,
            state: deps.state.clone(),
            clock,
            drop_after: DROP_AFTER,
            web_drop_after: WEB_DROP_AFTER,
        });
        for (id, name) in [("1", "kitchen"), ("2", "Bedroom"), ("3", "attic")] {
            let named = ReceiverDraft {
                name: name.into(),
                ..draft(id)
            };
            reg.upsert(named, DiscoverySource::Mdns);
        }
        let order: Vec<String> = reg.list().into_iter().map(|r| r.name).collect();
        assert_eq!(order, ["attic", "Bedroom", "kitchen"]);
    }
}
