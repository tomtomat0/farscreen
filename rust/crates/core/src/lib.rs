//! What the parts of Farscreen agree on, and the small services that all of them use.
//!
//! - [`contract`]: the traits and types between the crates. `rust/ARCHITECTURE.md` explains them.
//! - [`Events`], [`events()`] and [`Lease`]: how services tell each other that something happened.
//! - [`StateHub`], [`CommandBus`] and [`Notices`]: state out, commands in, messages for the user.
//! - [`mod@log`], [`ids`], tasks and shutdown helpers.
//! - `testing` (feature): a fake for every trait, and time that tests control.
//!
//! Everything except the media types lives on one thread. Anything that starts a task must run
//! inside the runtime of [`local_runtime`], or in a test with `flavor = "local"`.

#![forbid(unsafe_code)]
#![deny(clippy::await_holding_refcell_ref)]

mod bus;
pub mod contract;
mod dlna_features;
mod events;
pub mod ids;
pub mod log;
mod notices;
mod redact;
mod shutdown;
mod state;
mod tasks;
#[cfg(any(test, feature = "testing"))]
pub mod testing;

pub use bus::CommandBus;
pub use contract::*;
pub use dlna_features::DlnaFeatures;
pub use events::{Event, EventSender, EventStream, Events, Lease, events};
pub use notices::Notices;
pub use redact::redact;
pub use shutdown::{Step, Watchdog, run_steps};
pub use state::{PublishedState, StateHub, empty_state};
pub use tasks::{blocking, local_runtime, spawn_logged, spawn_scoped, supervise, within};
