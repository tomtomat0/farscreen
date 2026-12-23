//! Addresses, HTTP client, TLS settings and the precise timer.
//!
//! - [`address`]: ranking the addresses of this computer, pure functions.
//! - [`network::LanNetwork`]: core's `NetworkInfo` for this computer.
//! - [`http::Client`]: requests with limits, redirects and TLS.
//! - [`tls`]: the one crypto provider, verified and self-signed client settings.
//! - [`timer::PreciseTimer`]: sleeps to the moment, for pacing threads.

// Only the adapter list and the precise timer need `unsafe`.
#![deny(unsafe_code)]
#![deny(clippy::await_holding_refcell_ref)]

#[allow(unsafe_code)]
mod adapters;
pub mod address;
pub mod http;
pub mod network;
#[allow(unsafe_code)]
pub mod timer;
pub mod tls;

pub use address::{Interface, Kind};
pub use http::{Client, HttpError, Request, Response, Streaming};
pub use network::{LanNetwork, Probes, SystemProbes};
pub use timer::PreciseTimer;

/// The default route of this computer, read from the routing table without sending anything.
pub fn default_route() -> Option<std::net::Ipv4Addr> {
    adapters::default_route()
}
