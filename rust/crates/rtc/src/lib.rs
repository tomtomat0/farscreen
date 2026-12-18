//! WebRTC sending and computer sound capture.
//!
//! [`rtc::RtcPeer`] is the sending end of one connection to a receiver page. It takes encoded
//! pictures and Opus packets, always makes the offers and repairs the connection by itself.
//! [`audio::SystemAudio`] delivers what the computer plays as an unbroken real-time stream, and
//! [`sound::SoundTrack`] joins the two.

pub mod audio;
mod error;
pub mod rtc;
pub mod sound;
mod wait;

pub use error::{AudioError, RtcError};
