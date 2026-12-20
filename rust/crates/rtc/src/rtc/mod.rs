//! The sending end of a WebRTC connection to one receiver page.

pub mod h264;
mod net;
mod peer;
mod recovery;
mod signal;
#[cfg(test)]
pub(crate) mod testing;

pub use net::{LocalAddress, local_addresses};
pub use peer::{
    AudioPacket, KeyFrameReason, MediaKinds, MediaSender, RtcEvent, RtcOptions, RtcPeer, RtcStats,
    VideoFrame,
};
pub use recovery::RtcState;
pub use signal::RtcSignal;
