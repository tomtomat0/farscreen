//! Driver for browser pages that act as a receiver.
//!
//! A device that opens the receiver page says hello over the WebSocket hub and becomes a receiver
//! while the page is open. Files play in the page's own player; the screen goes there over WebRTC,
//! with the signaling relayed through the same socket.

#![forbid(unsafe_code)]
#![deny(clippy::await_holding_refcell_ref)]

mod connection;
mod device;
mod driver;
mod formats;

pub use driver::{
    BrowserDeps, BrowserDriver, BrowserLimits, BrowserTimings, RegistryRef, browser_receiver_id,
    guess_kind,
};
pub use formats::{browser_media_support, probes};
