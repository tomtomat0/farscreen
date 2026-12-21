//! One trait per thing that touches the computer, so tests can run the service with fakes.

use crate::input::InputTiming;
use crate::input::worker::Sink;
use crate::scripts::ScriptRunner;
use crate::vdd::VddLink;
use farscreen_core::Task;
use farscreen_model::FarscreenError;
use std::any::Any;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Elevated {
    Ok,
    Cancelled,
    Failed,
}

/// Exit code of an elevated program: 0 and 3010 (restart needed) are success, 1223 is a declined
/// prompt. `None` when it did not run to its end.
pub(crate) fn elevated_outcome(code: Option<i64>) -> Elevated {
    match code {
        Some(0 | 3010) => Elevated::Ok,
        Some(1223) => Elevated::Cancelled,
        _ => Elevated::Failed,
    }
}

/// Runs one program as administrator, only ever on an explicit action of the user.
pub(crate) trait Elevator {
    fn run(&self, program: String, arguments: String) -> Task<Elevated>;
}

pub(crate) trait Launcher {
    /// Whether Windows knows a handler for the URI scheme.
    fn scheme_registered(&self, scheme: &str) -> bool;
    /// Opens a URI or URL with its default program.
    fn open(&self, target: String) -> Task<io::Result<()>>;
}

pub(crate) trait Power {
    /// Keeps the computer (and with `display` the screen) awake until the result is dropped.
    fn request(&self, display: bool) -> io::Result<Box<dyn Any>>;
}

/// The value `Farscreen` in the per-user Run key and its state in the Task Manager.
pub(crate) trait LoginStore {
    fn command_line(&self) -> io::Result<Option<String>>;
    /// The `StartupApproved` bytes; an odd first byte means switched off in the Task Manager.
    fn approval(&self) -> io::Result<Option<Vec<u8>>>;
    /// `None` removes the value.
    fn set_command_line(&self, command: Option<&str>) -> io::Result<()>;
    fn clear_approval(&self) -> io::Result<()>;
}

pub(crate) trait Picker {
    /// Empty when the user cancelled.
    fn pick(&self, owner: Option<isize>) -> Task<Result<Vec<PathBuf>, FarscreenError>>;
}

/// Everything the service uses that is not pure.
pub(crate) struct Seams {
    pub scripts: Rc<dyn ScriptRunner>,
    pub elevator: Rc<dyn Elevator>,
    pub vdd: Rc<dyn VddLink>,
    pub launcher: Rc<dyn Launcher>,
    pub power: Rc<dyn Power>,
    pub login: Rc<dyn LoginStore>,
    pub picker: Rc<dyn Picker>,
    pub sink: Arc<dyn Sink>,
    /// Our program, for the firewall rules and the sign-in entry.
    pub exe: PathBuf,
    pub input: InputTiming,
    /// Waiting for a switched virtual display: in total, and between looks.
    pub switch_wait: Duration,
    pub switch_poll: Duration,
}

/// The sign-in command line: the quoted program and `--hidden`.
pub(crate) fn login_command(exe: &Path) -> String {
    format!("\"{}\" --hidden", exe.display())
}

/// The program of a command line, quoted or not (Electron wrote it without quotes).
pub(crate) fn program_of(command: &str) -> &str {
    let command = command.trim_start();
    if let Some(rest) = command.strip_prefix('"') {
        return rest.split('"').next().unwrap_or_default();
    }
    let lower = command.to_ascii_lowercase();
    match lower.find(".exe") {
        Some(end) => &command[..end + 4],
        None => command.split(' ').next().unwrap_or_default(),
    }
}
