//! The calls that touch the desktop on Linux: D-Bus services, portals, the autostart folder,
//! `xdg-open`. Tests replace each of them with a fake or give it a bus and a folder of their own
//! (see `Seams`); only `Platform::new` uses the real ones.

pub(crate) mod awake;
pub(crate) mod bus;
pub(crate) mod firewall;
pub(crate) mod lock;
pub(crate) mod login;
pub(crate) mod open;
pub(crate) mod picker;
pub(crate) mod screens;

use crate::input::InputTiming;
use crate::input::linux::caps::{self, CapsLock};
use crate::input::linux::kwin;
use crate::input::linux::portal::{PortalSink, PortalTiming};
use crate::input::linux::x11::X11Sink;
use crate::input::worker::Sink;
use crate::seams::Seams;
use bus::Bus;
use farscreen_core::AppInfo;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

/// Where the desktop's permission for remote input is kept, in the data folder.
const INPUT_TOKEN: &str = "input-portal.token";

/// Whether the desktop is a Wayland session, by the variables every session sets.
fn is_wayland(session_type: Option<&str>, wayland_display: Option<&str>) -> bool {
    session_type.is_some_and(|t| t.eq_ignore_ascii_case("wayland"))
        || wayland_display.is_some_and(|d| !d.is_empty())
}

/// Where KDE looks for the settings of the keyboard: those of the user, then those of the system.
fn keyboard_files() -> Vec<PathBuf> {
    let folders = std::env::var_os("XDG_CONFIG_DIRS").filter(|dirs| !dirs.is_empty());
    let folders = folders.unwrap_or_else(|| "/etc/xdg".into());
    let folders = std::env::split_paths(&folders);
    let folders = login::config_home().into_iter().chain(folders);
    folders.map(|folder| folder.join("kxkbrc")).collect()
}

pub(crate) fn real_seams(app: &AppInfo) -> Seams {
    let var = |name| std::env::var(name).ok();
    let wayland = is_wayland(
        var("XDG_SESSION_TYPE").as_deref(),
        var("WAYLAND_DISPLAY").as_deref(),
    );
    let desktop = var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    let is = |name| desktop.split(':').any(|d| d == name);
    let sink: Arc<dyn Sink> = if wayland {
        Arc::new(PortalSink::new(
            Bus::Session,
            Bus::System,
            Some(app.data_dir.join(INPUT_TOKEN)),
            is("GNOME"),
            // Others may have a keyboard of their own for the remote, without Caps Lock.
            (is("GNOME") || is("KDE")).then(|| CapsLock {
                lights: caps::LIGHTS.into(),
                kde: if is("KDE") {
                    kwin::Settings::new(keyboard_files())
                } else {
                    kwin::Settings::default()
                },
            }),
            PortalTiming::default(),
        ))
    } else {
        crate::input::linux::x11::tidy_later(None);
        Arc::new(X11Sink::new(None, Bus::System))
    };
    Seams {
        launcher: Rc::new(open::XdgOpen::new("xdg-open", Bus::Session)),
        power: Rc::new(awake::Inhibitors {
            session: Bus::Session,
            system: Bus::System,
            x11: (!wayland).then_some(None),
            notices: Rc::default(),
        }),
        login: Rc::new(login::Autostart::new(login::config_home())),
        picker: Rc::new(picker::PortalDialog(Bus::Session)),
        firewall: Rc::new(firewall::Reader {
            bus: Bus::System,
            root: PathBuf::from("/"),
        }),
        screens: Rc::new(screens::ScreenPortal {
            wayland,
            bus: Bus::Session,
        }),
        sink,
        exe: installed_path(&std::env::current_exe().unwrap_or_default(), Path::exists),
        input: InputTiming::default(),
    }
}

/// Our program where it lies now: the kernel adds " (deleted)" to the name once a package manager
/// has replaced the file, and the new one has the old name.
fn installed_path(exe: &Path, exists: impl Fn(&Path) -> bool) -> PathBuf {
    let replaced = exe.to_str().and_then(|p| p.strip_suffix(" (deleted)"));
    match replaced.map(Path::new) {
        Some(path) if !exists(exe) => path.to_owned(),
        _ => exe.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wayland_session_is_known_by_its_type_or_its_display() {
        assert!(is_wayland(Some("wayland"), None));
        assert!(is_wayland(Some("tty"), Some("wayland-0")));
        assert!(!is_wayland(Some("x11"), None));
        assert!(!is_wayland(None, Some("")));
        assert!(!is_wayland(None, None));
    }

    #[test]
    fn our_path_is_the_one_of_the_new_file_after_an_update() {
        let path = |p: &str, there: bool| installed_path(Path::new(p), |_| there);
        let ours = Path::new("/usr/bin/farscreen");
        assert_eq!(path("/usr/bin/farscreen", true), ours);
        assert_eq!(path("/usr/bin/farscreen (deleted)", false), ours);
        let odd = "/opt/farscreen (deleted)";
        assert_eq!(path(odd, true), Path::new(odd), "a file really named so");
    }
}
