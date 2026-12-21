//! AirPlay receivers: Apple TV, AirPlay TVs, Kodi and other AirPlay 1 receivers, and speakers.
//!
//! - [`AirplayDriver`]: core's `ReceiverDriver`. One receiver per device, merged from
//!   `_airplay._tcp` and `_raop._tcp`; `probe` asks `/info` (RTSP) and `/server-info`.
//! - [`connection`]: the control connection and URL playback (AirPlay 1 HTTP, AirPlay 2 `/play` or
//!   the play queue), photos, volume, live sound through the RAOP client.
//! - [`pairing`]: AirPlay 1 device verification, HomeKit pair-setup and pair-verify, transient.
//! - [`mirroring`]: the seam where screen mirroring (package 12, `mirror`) plugs in.
//! - [`wire`], [`plist`], [`tlv8`], [`profile`]: the wire formats and what a TXT record means.
//!
//! Everything runs on the core thread; SRP runs on the blocking pool.

#![forbid(unsafe_code)]
#![deny(clippy::await_holding_refcell_ref)]

pub mod ap2;
pub mod connection;
pub mod driver;
mod mirror;
pub mod mirroring;
pub mod pairing;
pub mod plist;
pub mod profile;
pub mod tlv8;
pub mod util;
pub mod wire;

pub use connection::Timings;
pub use driver::{
    AIRPLAY_TYPE, AirplayDeps, AirplayDriver, AirplayOptions, RAOP_TYPE, build_draft, info_to_txt,
};
