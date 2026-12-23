//! Sleeping to the moment, for threads that pace media.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
pub use self::linux::{PreciseTimer, raise_thread_priority};
#[cfg(windows)]
pub use self::windows::{PreciseTimer, raise_thread_priority};
