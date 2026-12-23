//! Scales pictures and turns them into NV12: on the graphics card on Windows, on the processor on
//! Linux.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
pub(crate) use self::linux::{Converter, Still, nv12_info};
#[cfg(windows)]
pub(crate) use self::windows::{Converter, Still};

/// Where converted pictures must end up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Memory {
    #[cfg(windows)]
    Gpu,
    /// For the software encoder, and for every encoder on Linux.
    Cpu,
}
