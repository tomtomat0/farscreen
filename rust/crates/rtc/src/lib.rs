//! WebRTC sending, computer sound capture and Opus.
//!
//! [`rtc::RtcPeer`] is the sending end of one connection to a receiver page. It takes encoded
//! pictures and Opus packets, always makes the offers and repairs the connection by itself.
//! [`audio::SystemAudio`] delivers what the computer plays as an unbroken real-time stream,
//! [`audio::PcmFeed`] does the same with the sound of a file, and [`sound::SoundTrack`] joins one
//! of them to the connection.

pub mod audio;
mod error;
pub mod rtc;
pub mod sound;
mod wait;

pub use error::{AudioError, RtcError};
