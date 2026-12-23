//! What Farscreen says to the desktop over D-Bus, and hears from it: tray, notifications, standby,
//! the end of the session, light or dark, and shortcuts on Wayland. All of it runs on one thread of
//! its own, so that a service that does not answer never holds up the windows.
//!
//! Nothing here is needed to run: a service that is missing or too slow is left out, and the shell
//! thread is told what follows from that ([`Event`]).

use std::{path::PathBuf, sync::Arc, thread, time::Duration};

use tokio::{
    sync::{mpsc, oneshot, watch},
    task::JoinSet,
    time::timeout,
};

use crate::{
    error::{Result, ShellError},
    handle::{Request, ShellHandle},
    hotkey::Hotkey,
    icon::Picture,
    menu::{Action, MenuItem},
};

mod appearance;
mod notes;
mod power;
mod session;
mod shortcuts;
mod tray;

/// Name of the desktop file (`app.farscreen.desktop`), of the windows and in portals.
pub(crate) const APP_ID: &str = "app.farscreen";

/// Longest wait for a bus, or for an answer that only takes milliseconds on a healthy desktop.
const LIMIT: Duration = Duration::from_secs(3);
/// The same for a service that the bus may have to start first.
const START_LIMIT: Duration = Duration::from_secs(10);
/// How long `stop` waits for the thread.
const STOP_LIMIT: Duration = Duration::from_millis(500);

/// From the desktop to the shell thread. A token, where there is one, lets a window take the focus
/// on Wayland.
pub(crate) enum Event {
    /// Whether something shows the tray icon. The first one comes within `LIMIT`.
    TrayShown(bool),
    /// With the place of the icon, or (0, 0) when the desktop does not know it.
    TrayClicked {
        at: (i32, i32),
        token: Option<String>,
    },
    TrayChosen {
        action: Action,
        token: Option<String>,
    },
    /// The user clicked on a notification.
    NoteClicked {
        token: Option<String>,
    },
    /// The user chose Quit in the notification about Farscreen staying open.
    NoteQuit {
        token: Option<String>,
    },
    /// That notification could not be shown.
    NoteFailed,
    /// Whether the desktop prefers dark windows.
    Dark(bool),
    /// The sender is dropped when everything has stopped; then the computer sleeps.
    Suspend(oneshot::Sender<()>),
    Resume,
    /// The user signs out or shuts down, and everything is saved when the sender is dropped.
    SessionEnds(oneshot::Sender<()>),
    Hotkey {
        id: u16,
        token: Option<String>,
    },
    HotkeyRefused {
        id: u16,
        error: ShellError,
    },
    /// The desktop was never asked for it, as only the user may start that.
    HotkeyWaits(u16),
    /// It works, with these keys, which can be others than those that were wished.
    HotkeyWorks {
        id: u16,
        keys: String,
    },
}

/// What the tray shows.
#[derive(Clone, PartialEq)]
pub(crate) struct Look {
    /// Asset path of the icon, which tells whether `pictures` changed.
    pub image: &'static str,
    pub pictures: Arc<Vec<Picture>>,
    pub tip: String,
    pub menu: Vec<MenuItem>,
}

pub(crate) struct Note {
    pub title: String,
    pub text: String,
    /// The one that says that Farscreen stays open without a window, with a button to quit.
    pub staying: bool,
}

pub(crate) struct Settings {
    pub shell: ShellHandle,
    /// For notifications.
    pub icon: Option<Picture>,
    /// Shortcuts come from the portal. The file notes which ones the desktop knows.
    pub shortcuts: Option<PathBuf>,
}

/// The thread. Dropping it without `stop` leaves the thread to end by itself.
pub(crate) struct Desktop {
    looks: watch::Sender<Option<Look>>,
    notes: mpsc::UnboundedSender<Note>,
    hotkeys: mpsc::UnboundedSender<shortcuts::Wish>,
    stop: oneshot::Sender<()>,
    ended: std::sync::mpsc::Receiver<()>,
}

impl Desktop {
    pub fn start(settings: Settings) -> Result<Self> {
        let (looks, look) = watch::channel(None);
        let (notes, note) = mpsc::unbounded_channel();
        let (hotkeys, wanted) = mpsc::unbounded_channel();
        let (stop, stopped) = oneshot::channel();
        let (tell, ended) = std::sync::mpsc::channel();
        let failed =
            |e: std::io::Error| ShellError::system("the desktop services could not start", e);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(failed)?;
        thread::Builder::new()
            .name("farscreen-desktop".into())
            .spawn(move || {
                runtime.block_on(async {
                    let mut tasks = JoinSet::new();
                    start_all(&mut tasks, settings, look, note, wanted).await;
                    // Every task ends by itself only when its service is of no use.
                    let _ = stopped.await;
                });
                // Closes the connections, and with them the tray icon goes.
                drop(runtime);
                let _ = tell.send(());
            })
            .map_err(failed)?;
        Ok(Self {
            looks,
            notes,
            hotkeys,
            stop,
            ended,
        })
    }

    /// Does nothing when it looks like that already.
    pub fn look(&self, look: Look) {
        self.looks.send_if_modified(|shown| {
            let changed = shown.as_ref() != Some(&look);
            if changed {
                *shown = Some(look);
            }
            changed
        });
    }

    pub fn notify(&self, note: Note) {
        let _ = self.notes.send(note);
    }

    /// The user has just chosen those with the ids in `chosen`.
    pub fn set_hotkeys(&self, keys: Vec<(u16, Hotkey)>, chosen: Vec<u16>) {
        let _ = self.hotkeys.send(shortcuts::Wish { keys, chosen });
    }

    /// Takes the tray icon away.
    pub fn stop(self) {
        let _ = self.stop.send(());
        if self.ended.recv_timeout(STOP_LIMIT).is_err() {
            tracing::warn!("the desktop services did not end in time");
        }
    }
}

async fn start_all(
    tasks: &mut JoinSet<()>,
    settings: Settings,
    look: watch::Receiver<Option<Look>>,
    note: mpsc::UnboundedReceiver<Note>,
    wanted: mpsc::UnboundedReceiver<shortcuts::Wish>,
) {
    let Settings {
        shell,
        icon,
        shortcuts,
    } = settings;
    tasks.spawn(power::run(shell.clone()));
    tasks.spawn(tray::run(shell.clone(), look));
    let bus = match timeout(LIMIT, zbus::Connection::session()).await {
        Ok(Ok(bus)) => Some(bus),
        Ok(Err(e)) => {
            tracing::warn!(%e, "there is no session bus: no notifications, and no word from the desktop");
            None
        }
        Err(_) => {
            tracing::warn!("the session bus does not answer");
            None
        }
    };
    tasks.spawn(notes::run(shell.clone(), bus.clone(), icon, note));
    if let Some(bus) = bus.clone() {
        tasks.spawn(session::run(shell.clone(), bus.clone()));
        tasks.spawn(async move {
            // Portals show and remember this name. It fails with older portals and without an
            // installed desktop file; then they find a name of their own.
            if let Ok(id) = ashpd::AppID::try_from(APP_ID) {
                let named = ashpd::register_host_app_with_connection(bus.clone(), id);
                if let Ok(Err(e)) = timeout(START_LIMIT, named).await {
                    tracing::debug!(%e, "the portal did not take the name of the program");
                }
            }
            let dark = appearance::run(shell.clone(), bus.clone());
            match shortcuts {
                Some(known) => {
                    tokio::join!(dark, shortcuts::run(shell, Some(bus), known, wanted));
                }
                None => dark.await,
            }
        });
    } else if let Some(known) = shortcuts {
        tasks.spawn(shortcuts::run(shell, None, known, wanted));
    }
}

fn tell(shell: &ShellHandle, event: Event) {
    shell.0.push(Request::Desktop(event));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// desktop-file-validate 0.26 of Ubuntu 22.04, where the packages are made, refuses the keys that
    /// came with version 1.5 of the specification or later. Newer ones take them.
    #[test]
    fn the_desktop_file_has_only_keys_that_old_validators_know() {
        let file = include_str!("../../../installer/linux/app.farscreen.desktop");
        let known = "Type Version Name GenericName Comment Exec TryExec Icon Terminal Categories \
            Keywords StartupNotify StartupWMClass";
        let keys = file.lines().filter_map(|line| line.split_once('='));
        for (key, _) in keys {
            let is_known = key.starts_with("X-") || known.split_whitespace().any(|k| k == key);
            assert!(is_known, "{key}");
        }
        assert!(file.contains(&format!("StartupWMClass={APP_ID}\n")));
    }
}
