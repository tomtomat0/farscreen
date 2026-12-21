//! HTTP server, WebSocket hub, pages, published files and phone remote.
//!
//! [`HttpServer`] is the `HttpService` of the contract and owns the [`SocketHub`], the
//! `WebHub`. Everything runs on the core thread; only the socket under a connection is `Send`,
//! because hyper wants that for upgrades.
//!
//! Header names go out as Node wrote them ([`spelling`]), and the headers that Node added by
//! itself are added here ([`wire`]), so receivers see the same bytes as before.

#![forbid(unsafe_code)]
#![deny(clippy::await_holding_refcell_ref)]

mod files;
mod hub;
pub mod origin;
mod pages;
mod pairing;
pub mod range;
mod remote;
mod server;
mod socket;
pub mod spelling;
pub mod wire;

#[cfg(test)]
mod tests;

pub use hub::{HubLimits, SocketHub};
pub use pages::{Asset, Assets, FolderAssets, StaticAssets, etag_of};
pub use remote::{PairingInfo, RemoteDeps, RemoteService};
pub use server::{FIRST_PORT, HttpLimits, HttpServer, PORT_ATTEMPTS, ServerDeps, ServerOptions};
