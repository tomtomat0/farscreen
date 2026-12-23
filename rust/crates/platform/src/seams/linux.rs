//! The seams that only Linux has: the autostart file, the firewalls and the ScreenCast portal.

use super::{Launcher, Picker, Power};
use crate::input::InputTiming;
use crate::input::worker::Sink;
use crate::linux::firewall::Rules;
use farscreen_core::Task;
use std::io;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

/// Our file in the autostart folder.
pub(crate) trait LoginStore {
    fn read(&self) -> io::Result<Option<String>>;
    /// `None` removes the file.
    fn write(&self, entry: Option<&str>) -> io::Result<()>;
}

pub(crate) trait FirewallReader {
    /// What can be read without root.
    fn read(&self) -> Task<Rules>;
}

/// What the desktop does about a screen that exists only on the receiver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExtraScreen {
    /// X11 has nothing like it.
    X11,
    /// The ScreenCast portal offers one; it is made when "Extra screen" is sent.
    Portal,
    /// The portal is there and has none.
    NotOffered,
    /// The portal did not answer.
    Unknown,
}

pub(crate) trait Screens {
    fn extra_screen(&self) -> Task<ExtraScreen>;
}

/// Everything the service uses that is not pure.
pub(crate) struct Seams {
    pub launcher: Rc<dyn Launcher>,
    pub power: Rc<dyn Power>,
    pub login: Rc<dyn LoginStore>,
    pub picker: Rc<dyn Picker>,
    pub firewall: Rc<dyn FirewallReader>,
    pub screens: Rc<dyn Screens>,
    pub sink: Arc<dyn Sink>,
    /// Our program, for the sign-in entry.
    pub exe: PathBuf,
    pub input: InputTiming,
}
