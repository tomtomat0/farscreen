//! The adapter list and the default route, read from the system. Reading only: no packet is sent.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
pub use self::linux::{default_route, interfaces};
#[cfg(windows)]
pub use self::windows::{default_route, interfaces};
