//! [`NetworkInfo`] of this computer: the ranked addresses, refreshed by a 5 s poll that starts on
//! first use, and an event whenever the list changes.

use crate::adapters;
use crate::address::{self, Interface};
use farscreen_core::{Events, LanAddress, Lease, NetworkInfo, spawn_scoped};
use std::cell::RefCell;
use std::io;
use std::net::{IpAddr, Ipv4Addr};
use std::rc::{Rc, Weak};
use std::time::Duration;
use tokio::time::Instant;

const POLL: Duration = Duration::from_secs(5);
/// Answers within this time come from the last reading.
const CACHE: Duration = Duration::from_millis(1500);

/// Where the addresses come from, so tests can give their own.
pub trait Probes {
    /// Every IPv4 address of every adapter that is up.
    fn interfaces(&self) -> io::Result<Vec<Interface>>;
    /// The address of ours that the system would use to reach the internet.
    fn default_route(&self) -> Option<Ipv4Addr>;
}

/// The adapters and routes of the system.
pub struct SystemProbes;

impl Probes for SystemProbes {
    fn interfaces(&self) -> io::Result<Vec<Interface>> {
        adapters::interfaces()
    }
    fn default_route(&self) -> Option<Ipv4Addr> {
        adapters::default_route()
    }
}

#[derive(Default)]
struct State {
    list: Vec<LanAddress>,
    /// `None` before the first reading, which is not a change.
    read_at: Option<Instant>,
    route: Option<Ipv4Addr>,
}

/// The network of this computer, as other devices see it. Lives on the core thread.
pub struct LanNetwork {
    me: Weak<Self>,
    probes: Box<dyn Probes>,
    state: RefCell<State>,
    events: Events<Vec<LanAddress>>,
    poll: RefCell<Option<Lease>>,
}

impl LanNetwork {
    /// Reads the system.
    pub fn new() -> Rc<Self> {
        Self::with_probes(SystemProbes)
    }

    /// Reads `probes` instead of the system.
    pub fn with_probes(probes: impl Probes + 'static) -> Rc<Self> {
        Rc::new_cyclic(|me| Self {
            me: me.clone(),
            probes: Box::new(probes),
            state: RefCell::default(),
            events: Events::new(),
            poll: RefCell::new(None),
        })
    }

    /// Reads the default route and the adapters now. Emits when the list differs.
    pub fn refresh(&self) {
        let route = self.probes.default_route();
        self.state.borrow_mut().route = route;
        self.read();
    }

    /// Starts the poll on first use. Outside a tokio runtime there is no poll, and every answer
    /// older than the cache reads again.
    fn watch(&self) {
        if self.poll.borrow().is_some() || tokio::runtime::Handle::try_current().is_err() {
            if self.state.borrow().read_at.is_none() {
                self.refresh();
            }
            return;
        }
        let me = self.me.clone();
        let lease = spawn_scoped("network poll", async move {
            loop {
                tokio::time::sleep(POLL).await;
                let Some(me) = me.upgrade() else { break };
                me.refresh();
            }
            Ok(())
        });
        *self.poll.borrow_mut() = Some(lease);
        self.refresh();
    }

    fn read(&self) {
        let next = match self.probes.interfaces() {
            Ok(found) => address::rank(&found, self.state.borrow().route),
            Err(error) => {
                tracing::warn!("could not read the network interfaces: {error}");
                return;
            }
        };
        let mut state = self.state.borrow_mut();
        let first = state.read_at.is_none();
        state.read_at = Some(Instant::now());
        if state.list == next {
            return;
        }
        state.list = next.clone();
        drop(state);
        if first {
            return;
        }
        let shown: Vec<String> = next.iter().map(|a| a.address.to_string()).collect();
        let shown = if shown.is_empty() {
            "none".to_string()
        } else {
            shown.join(", ")
        };
        tracing::info!("addresses: {shown}");
        self.events.emit(next);
    }

    fn current(&self) -> (Vec<LanAddress>, Option<Ipv4Addr>) {
        self.watch();
        let stale = self
            .state
            .borrow()
            .read_at
            .is_none_or(|at| at.elapsed() > CACHE);
        if stale {
            self.read();
        }
        let state = self.state.borrow();
        (state.list.clone(), state.route)
    }
}

impl NetworkInfo for LanNetwork {
    fn addresses(&self) -> Vec<LanAddress> {
        self.current().0
    }

    fn local_address_for(&self, remote: Option<IpAddr>) -> Ipv4Addr {
        let (list, route) = self.current();
        address::local_address_for(&list, route, remote)
    }

    fn events(&self) -> &Events<Vec<LanAddress>> {
        self.watch();
        &self.events
    }
}
