//! Sessions with receivers, recovery and queue playback.

#![forbid(unsafe_code)]
#![deny(clippy::await_holding_refcell_ref)]

mod manager;
mod plan;
mod queue;
mod session;
mod shared;

pub use manager::{SessionDeps, Sessions, valid_source};
pub use plan::{LIVE_SETTINGS, LivePlan, NO_LIMITS, PlanArgs, PlanSource, plan_live, same_shape};
pub use queue::current_position;
pub use session::SessionTimeouts;
pub use shared::{Holder, SharedStreams, StreamLease};

#[cfg(test)]
mod tests;
