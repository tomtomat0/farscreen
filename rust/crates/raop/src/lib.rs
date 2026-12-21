//! AirPlay 1 sound (RAOP) and ALAC framing.
//!
//! - [`Raop`]: core's `RaopClient`. Opens a session: RTSP (with digest passwords), then sound as
//!   ALAC or L16 over RTP/UDP, clear or with the `et=1` RSA and AES scheme.
//! - [`packets`]: the wire formats, pure functions. The sound of mirroring uses them too.
//! - [`plan`]: what a receiver accepts, judged from its mDNS record.
//!
//! A session starts its sound clock at once and sends silence until samples arrive and whenever
//! the input runs dry, so the receiver keeps it. The writer's `flush` drops what waits here and at
//! the receiver (RTSP FLUSH) and goes on. `closed` hears only of an end that the receiver or the
//! network caused, never of our own `close()`.
//!
//! Threads: the RTSP connection, the session and timing answers run on the core thread; one pacer
//! thread per session sends the sound, sync packets and retransmissions.

#![forbid(unsafe_code)]
#![deny(clippy::await_holding_refcell_ref)]

pub mod jitter;
pub mod pacer;
pub mod packets;
pub mod plan;
pub mod rtsp;
mod session;

pub use pacer::StreamStats;
pub use session::{OpenedSession, Raop, RaopOptions, Session, parse_transport};
