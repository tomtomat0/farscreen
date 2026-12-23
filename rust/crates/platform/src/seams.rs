//! One trait per thing that touches the computer, so tests can run the service with fakes.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
pub(crate) use linux::*;
#[cfg(windows)]
pub(crate) use windows::*;

use farscreen_core::{Notices, Task};
use farscreen_model::FarscreenError;
use std::any::Any;
use std::io;
use std::path::PathBuf;
use std::rc::Rc;

pub(crate) trait Launcher {
    /// Whether Windows knows a handler for the URI scheme.
    #[cfg(windows)]
    fn scheme_registered(&self, scheme: &str) -> bool;
    /// Opens a URI or URL with its default program.
    fn open(&self, target: String) -> Task<io::Result<()>>;
}

pub(crate) trait Power {
    /// Keeps the computer (and with `display` the screen) awake until the result is dropped.
    fn request(&self, display: bool) -> io::Result<Box<dyn Any>>;
    /// Where to say what the user should know about it.
    fn report_to(&self, _: Rc<Notices>) {}
}

pub(crate) trait Picker {
    /// Empty when the user cancelled.
    fn pick(&self, owner: Option<isize>) -> Task<Result<Vec<PathBuf>, FarscreenError>>;
}
