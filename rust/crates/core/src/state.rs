use crate::{Event, Events};
use farscreen_model::{
    AppState, MediaQueueState, Platform, PlaybackStatus, RepeatMode, ServerInfo, Settings,
    ToolsInfo, VirtualDisplayInfo,
};
use parking_lot::Mutex;
use std::cell::{Cell, RefCell};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

/// Minimum gap between two pushes of the state to windows and phones.
const PUSH_GAP: Duration = Duration::from_millis(66);

/// Only the newest state counts, so at most one waits for a listener.
impl Event for Arc<AppState> {
    fn replaces(&self, _older: &Self) -> bool {
        true
    }
}

/// The state before any service has filled in its part.
pub fn empty_state(version: &str) -> AppState {
    AppState {
        app_version: version.to_owned(),
        platform: Platform::OWN,
        settings: Settings::default(),
        selected_source: None,
        sources: Vec::new(),
        receivers: Vec::new(),
        sessions: Vec::new(),
        queue: MediaQueueState {
            items: Vec::new(),
            current_id: None,
            repeat: RepeatMode::Off,
            shuffle: false,
            subtitle_id: None,
            playback: PlaybackStatus::IDLE,
        },
        server: ServerInfo {
            port: 0,
            base_urls: Vec::new(),
            receiver_url: String::new(),
            remote_url: String::new(),
            remote_code: String::new(),
            local_key: String::new(),
            firewall_blocked: false,
            firewall_unread: None,
        },
        virtual_display: VirtualDisplayInfo {
            driver_installed: false,
            driver_name: None,
            controllable: false,
            active: false,
            hint: None,
        },
        tools: ToolsInfo::default(),
        notices: Vec::new(),
        auth_prompt: None,
        remotes: 0,
        scanning: false,
        bluetooth: None,
        panel_pinned: None,
        idle_shortcuts: None,
        update: None,
    }
}

/// Puts the app state together from the parts of its owners and publishes it, at most 15 times a
/// second and only when it differs.
pub struct StateHub {
    me: Weak<Self>,
    providers: RefCell<Vec<Provider>>,
    /// Newest state built, the one the next build starts from.
    last: RefCell<Arc<AppState>>,
    /// What listeners got last.
    pushed: RefCell<Arc<AppState>>,
    /// Something changed since `last` was built.
    stale: Cell<bool>,
    scheduled: Cell<bool>,
    last_push: Cell<Option<Instant>>,
    published: PublishedState,
    events: Events<Arc<AppState>>,
}

#[derive(Clone)]
struct Provider {
    name: &'static str,
    fill: Rc<dyn Fn(&mut AppState)>,
    /// Failed the last time, so that a lasting failure is logged once.
    failing: Rc<Cell<bool>>,
}

impl StateHub {
    pub fn new(base: AppState) -> Rc<Self> {
        let base = Arc::new(base);
        Rc::new_cyclic(|me| Self {
            me: me.clone(),
            providers: RefCell::default(),
            last: RefCell::new(base.clone()),
            pushed: RefCell::new(base.clone()),
            stale: Cell::new(false),
            scheduled: Cell::new(false),
            last_push: Cell::new(None),
            published: PublishedState(Arc::new(Mutex::new(base))),
            events: Events::new(),
        })
    }

    /// `fill` writes the parts of the state that belong to one service. It runs on every build
    /// and must not call the hub. When it panics, its parts keep their last value.
    pub fn provide(&self, name: &'static str, fill: impl Fn(&mut AppState) + 'static) {
        self.providers.borrow_mut().push(Provider {
            name,
            fill: Rc::new(fill),
            failing: Rc::default(),
        });
        self.invalidate();
    }

    /// To be called by the owner whenever its part changed. Listeners hear of it within 66 ms.
    pub fn invalidate(&self) {
        self.stale.set(true);
        if self.scheduled.replace(true) {
            return;
        }
        let wait = self
            .last_push
            .get()
            .map_or(Duration::ZERO, |at| PUSH_GAP.saturating_sub(at.elapsed()));
        let me = self.me.clone();
        tokio::task::spawn_local(async move {
            tokio::time::sleep(wait).await;
            if let Some(hub) = me.upgrade() {
                hub.push();
            }
        });
    }

    /// The state as of now. Built again when something was invalidated.
    pub fn snapshot(&self) -> Arc<AppState> {
        if self.stale.replace(false) {
            self.build();
        }
        self.last.borrow().clone()
    }

    /// The last state pushed, for other threads. See [`PublishedState`] for how old it can be.
    pub fn published(&self) -> PublishedState {
        self.published.clone()
    }

    pub fn events(&self) -> &Events<Arc<AppState>> {
        &self.events
    }

    fn push(&self) {
        self.scheduled.set(false);
        self.last_push.set(Some(Instant::now()));
        let state = self.snapshot();
        if same(&self.pushed.borrow(), &state) {
            return;
        }
        *self.pushed.borrow_mut() = state.clone();
        *self.published.0.lock() = state.clone();
        self.events.emit(state);
    }

    fn build(&self) {
        let providers = self.providers.borrow().clone();
        let last = self.last.borrow().clone();
        let mut broken = vec![false; providers.len()];
        // A provider that panics may have written half of its part, so the build starts over
        // without it. Every round loses one provider or is the last.
        let next = 'again: loop {
            let mut next = AppState::clone(&last);
            for (i, provider) in providers.iter().enumerate() {
                if broken[i] {
                    continue;
                }
                if catch_unwind(AssertUnwindSafe(|| (provider.fill)(&mut next))).is_err() {
                    broken[i] = true;
                    continue 'again;
                }
            }
            break next;
        };
        for (provider, broken) in providers.iter().zip(broken) {
            if broken && !provider.failing.replace(broken) {
                tracing::error!("the state of {} is out of date: it broke", provider.name);
            }
            provider.failing.set(broken);
        }
        *self.last.borrow_mut() = Arc::new(next);
    }
}

/// Equal as JSON, which is what listeners get. A number that is NaN differs from itself, and one
/// of those in the state must not cause a push on every call.
fn same(old: &AppState, new: &AppState) -> bool {
    let has_nan = |state: &AppState| !state.eq(state);
    let json = |state| serde_json::to_value(state).ok();
    old == new || (has_nan(old) && has_nan(new) && json(old) == json(new))
}

/// The last state pushed, readable from any thread. The shell takes it for its windows and the
/// tray.
///
/// It holds [`empty_state`] until the first push and then may be up to 66 ms behind
/// [`StateHub::snapshot`], which only the core thread can call. A window that opens early must
/// expect that and take the pushes that follow.
#[derive(Clone)]
pub struct PublishedState(Arc<Mutex<Arc<AppState>>>);

impl PublishedState {
    pub fn get(&self) -> Arc<AppState> {
        self.0.lock().clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{drain, settle};
    use tokio::time::sleep;

    fn hub() -> (Rc<StateHub>, Rc<Cell<u32>>) {
        let hub = StateHub::new(empty_state("1.2.3"));
        let remotes = Rc::new(Cell::new(0));
        hub.provide("test", {
            let remotes = remotes.clone();
            move |state| state.remotes = remotes.get()
        });
        (hub, remotes)
    }

    #[tokio::test(flavor = "local", start_paused = true)]
    async fn state_hub_coalesces_invalidations_into_one_push() {
        let (hub, remotes) = hub();
        let mut pushes = hub.events().subscribe();
        remotes.set(1);
        for _ in 0..20 {
            hub.invalidate();
        }
        sleep(Duration::from_millis(200)).await;
        assert_eq!(pushes.recv().await.unwrap().remotes, 1);
        assert_eq!(drain(&mut pushes).len(), 0);
        assert_eq!(hub.snapshot().remotes, 1);
        assert_eq!(hub.snapshot().app_version, "1.2.3");
    }

    #[tokio::test(flavor = "local", start_paused = true)]
    async fn pushes_keep_their_distance() {
        let (hub, remotes) = hub();
        let mut pushes = hub.events().subscribe();
        let start = Instant::now();
        let mut times = Vec::new();
        for n in 1..=3 {
            remotes.set(n);
            hub.invalidate();
            assert_eq!(pushes.recv().await.unwrap().remotes, n);
            times.push(start.elapsed().as_millis());
        }
        assert!(
            times[1] - times[0] >= 66 && times[2] - times[1] >= 66,
            "{times:?}"
        );
        assert!(times[2] < 150, "{times:?}");
    }

    #[tokio::test(flavor = "local", start_paused = true)]
    async fn an_unchanged_state_is_not_pushed() {
        let (hub, _) = hub();
        settle().await;
        let mut pushes = hub.events().subscribe();
        hub.invalidate();
        sleep(Duration::from_secs(1)).await;
        assert_eq!(drain(&mut pushes).len(), 0);
    }

    #[tokio::test(flavor = "local", start_paused = true)]
    async fn a_state_with_nan_is_pushed_only_when_it_changes() {
        let (hub, remotes) = hub();
        hub.provide("nan", |state| state.queue.playback.position_sec = f64::NAN);
        let mut pushes = hub.events().subscribe();
        let mut pushed = Vec::new();
        for n in [0, 0, 0, 1, 1] {
            remotes.set(n);
            hub.invalidate();
            sleep(Duration::from_millis(100)).await;
            pushed.extend(drain(&mut pushes).iter().map(|state| state.remotes));
        }
        assert_eq!(pushed, [0, 1]);
    }

    #[tokio::test(flavor = "local", start_paused = true)]
    async fn a_provider_may_call_the_hub() {
        let (hub, _) = hub();
        let me = Rc::downgrade(&hub);
        hub.provide("rude", move |state| {
            if let Some(hub) = me.upgrade() {
                state.scanning = hub.snapshot().scanning || hub.published().get().remotes == 0;
                hub.invalidate();
            }
        });
        sleep(Duration::from_secs(1)).await;
        assert!(hub.snapshot().scanning);
    }

    #[tokio::test(flavor = "local", start_paused = true)]
    async fn a_snapshot_is_current_before_the_push() {
        let (hub, remotes) = hub();
        sleep(Duration::from_secs(1)).await;
        let mut pushes = hub.events().subscribe();
        remotes.set(4);
        hub.invalidate();
        assert_eq!(hub.snapshot().remotes, 4);
        assert_eq!(hub.published().get().remotes, 0);
        sleep(Duration::from_secs(1)).await;
        assert_eq!(drain(&mut pushes).len(), 1);
        let published = hub.published();
        let remotes = std::thread::spawn(move || published.get().remotes);
        assert_eq!(remotes.join().unwrap(), 4);
    }

    #[tokio::test(flavor = "local", start_paused = true)]
    async fn a_part_that_breaks_keeps_its_last_value() {
        let (hub, remotes) = hub();
        let broken = Rc::new(Cell::new(false));
        hub.provide("breaks", {
            let broken = broken.clone();
            move |state| {
                state.scanning = !broken.get();
                assert!(!broken.get(), "boom");
                state.panel_pinned = Some(true);
            }
        });
        assert!(hub.snapshot().scanning);
        broken.set(true);
        remotes.set(9);
        hub.invalidate();
        let state = hub.snapshot();
        assert_eq!(
            (state.remotes, state.scanning, state.panel_pinned),
            (9, true, Some(true))
        );
    }
}
