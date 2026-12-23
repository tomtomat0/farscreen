//! One running copy per name: a second start asks the first one to show its panel.

use std::time::Duration;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
pub use self::linux::{InstanceGuard, acquire_instance};
#[cfg(target_os = "linux")]
pub(crate) use self::linux::{Listening, listener};
#[cfg(windows)]
pub use self::windows::{InstanceGuard, acquire_instance};
#[cfg(windows)]
pub(crate) use self::windows::{WM_SHOW_REQUEST, control_class};

/// How long the first copy may take until it can be asked.
const FIRST_COPY_START: Duration = Duration::from_secs(5);

pub enum Instance {
    /// This is the only copy for as long as the guard lives.
    First(InstanceGuard),
    /// Another copy runs; `asked` tells whether it was asked to show its panel.
    Second { asked: bool },
}
