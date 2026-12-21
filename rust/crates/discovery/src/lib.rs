//! mDNS, SSDP, the receiver registry and pinned receivers.
//!
//! - [`Registry`]: the receiver list of the app. Made first, because drivers need it too.
//! - [`Discovery`]: finds receivers with mDNS and SSDP, probes typed addresses, keeps pins.
//! - [`bluetooth`]: listens for AirPlay receivers that announce their address over Bluetooth LE.
//! - [`dns`], [`mdns_cache`], [`ssdp`]: the protocols, free of sockets and timers.

#![forbid(unsafe_code)]
#![deny(clippy::await_holding_refcell_ref)]

mod address;
pub mod bluetooth;
mod discovery;
pub mod dns;
pub mod mdns_cache;
mod registry;
mod sockets;
pub mod ssdp;

pub use address::parse_address;
pub use bluetooth::{BleEvent, BleSink, BluetoothSource, RadioSink};
pub use discovery::{Discovery, DiscoveryDeps, DiscoveryOptions, ResolveHost, other_network_hint};
pub use registry::{DROP_AFTER, Registry, RegistryDeps, WEB_DROP_AFTER, family_enabled};
pub use sockets::SocketOptions;

#[cfg(test)]
mod tests;
