//! Driver for DLNA televisions and players.

#![forbid(unsafe_code)]
#![deny(clippy::await_holding_refcell_ref)]

mod connection;
mod describe;
mod driver;
mod formats;
mod soap;
mod xml;

pub use driver::DlnaDriver;

#[cfg(test)]
mod tests;
