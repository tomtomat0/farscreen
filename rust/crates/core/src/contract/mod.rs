//! The traits and types through which the crates of Farscreen know each other.
//!
//! Services are used as `Rc<dyn Trait>` on the core thread. Only the writers and packets of
//! `engine.rs` go to other threads. Changes to a signature go through the coordinator.

mod basics;
mod engine;
mod http;
mod platform;
mod receivers;
mod streams;

pub use basics::*;
pub use engine::*;
pub use http::*;
pub use platform::*;
pub use receivers::*;
pub use streams::*;

use farscreen_model::{PlaybackState, PlaybackStatus};

/// Whether `new` makes the waiting report `old` pointless. Every change of the state is kept, so
/// that nobody misses the end of a file.
fn same_phase(
    (new, new_error): (PlaybackState, &Option<String>),
    (old, old_error): (PlaybackState, &Option<String>),
) -> bool {
    new == old && new_error == old_error && new != PlaybackState::Ended
}

fn newer_playback(new: &PlaybackStatus, old: &PlaybackStatus) -> bool {
    same_phase((new.state, &new.error), (old.state, &old.error))
}

fn newer_player(new: &PlayerStatus, old: &PlayerStatus) -> bool {
    same_phase((new.state, &new.error), (old.state, &old.error))
}
