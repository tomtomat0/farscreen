//! Waiting for "something happened" or a precise moment, whichever comes first.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
pub(crate) use self::linux::{FineTimer, PreciseTimer, Signal, raise_priority};
#[cfg(windows)]
pub(crate) use self::windows::{FineTimer, PreciseTimer, Signal, raise_priority};
