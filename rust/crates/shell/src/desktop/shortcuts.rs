//! Global shortcuts on Wayland, where no program can take keys for itself: the GlobalShortcuts
//! portal asks the desktop for them.
//!
//! The first request for a shortcut opens a dialog of the desktop. Farscreen must not do that by
//! itself at every start, so it asks for the shortcuts of the saved settings only when the desktop
//! has taken exactly these before. A change of the settings is made by the user, and asks. Shortcuts
//! that do not work are told at the first start with them, not at every one. The portal may come late,
//! or be started again while Farscreen runs; it is then asked for what it had taken.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    pin::Pin,
    time::Duration,
};

use ashpd::desktop::{
    CreateSessionOptions, ResponseError, Session,
    global_shortcuts::{Activated, BindShortcutsOptions, GlobalShortcuts, NewShortcut},
};
use futures_util::{Stream, StreamExt};
use tokio::{
    sync::mpsc,
    time::{Instant, sleep, sleep_until, timeout},
};
use zbus::{
    Connection, Proxy,
    fdo::{DBusProxy, NameOwnerChangedStream},
    names::BusName,
    zvariant::OwnedValue,
};

use super::{Event, START_LIMIT, tell};
use crate::{
    error::ShellError,
    handle::ShellHandle,
    hotkey::{Hotkey, portal_trigger},
};

const PORTAL: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const SHORTCUTS: &str = "org.freedesktop.portal.GlobalShortcuts";

/// In the file: the desktop has taken them.
const TAKEN: &str = "taken";
/// The user was told that they do not work.
const TOLD: &str = "told";

/// How long a portal that took the shortcuts before may be missing until the user hears of it.
const LATE: Duration = Duration::from_secs(60);
/// Between the end of a portal and the first question to the next one, which that may start.
const SETTLE: Duration = Duration::from_secs(1);

/// What always works, as a second start shows the panel.
const BY_HAND: &str =
    "add one in the settings of the desktop that starts Farscreen, which opens the panel";

type Keys = Vec<(u16, Hotkey)>;

/// The shortcuts of the settings as they are now.
struct Wish {
    keys: Keys,
    /// The user has chosen them just now, and expects a dialog or an answer.
    by_user: bool,
}

struct Shortcuts {
    shell: ShellHandle,
    known: PathBuf,
    /// Whose name the portal has: it starts, or ends when it crashes or is updated.
    owners: Option<NameOwnerChangedStream>,
    wanted: mpsc::UnboundedReceiver<Keys>,
    wish: Wish,
}

/// The program that wanted shortcuts has ended.
struct Ended;

pub(super) async fn run(
    shell: ShellHandle,
    bus: Option<Connection>,
    known: PathBuf,
    mut wanted: mpsc::UnboundedReceiver<Keys>,
) {
    // Without shortcuts the portal is not even started.
    let keys = loop {
        match wanted.recv().await {
            Some(keys) if keys.is_empty() => {}
            Some(keys) => break keys,
            None => return,
        }
    };
    let owners = match &bus {
        Some(bus) => owner_changes(bus).await.ok(),
        None => None,
    };
    let mut me = Shortcuts {
        shell,
        known,
        owners,
        wanted,
        wish: Wish {
            keys,
            by_user: false,
        },
    };
    loop {
        let connected = timeout(START_LIMIT, connect(bus.clone())).await;
        let ended = match connected {
            Ok(Ok(portal)) => me.serve(portal).await,
            Ok(Err(e)) => {
                tracing::info!(%e, "no shortcuts");
                me.wait_for_portal().await
            }
            Err(_) => {
                tracing::info!("the portal for shortcuts does not answer");
                me.wait_for_portal().await
            }
        };
        if ended.is_err() {
            return;
        }
    }
}

async fn owner_changes(bus: &Connection) -> zbus::Result<NameOwnerChangedStream> {
    let bus = DBusProxy::new(bus).await?;
    let changes = bus.receive_name_owner_changed_with_args(&[(0, PORTAL)]);
    changes.await
}

/// The next owner, or `None` when it has gone. Never comes without a bus.
async fn next_owner(owners: &mut Option<NameOwnerChangedStream>) -> Option<String> {
    let change = match owners {
        Some(owners) => owners.next().await,
        None => None,
    };
    let Some(change) = change else {
        return std::future::pending().await;
    };
    let owner = change.args().ok()?.new_owner().as_ref()?.to_string();
    Some(owner)
}

struct Portal {
    shortcuts: GlobalShortcuts,
    pressed: Pin<Box<dyn Stream<Item = Activated> + Send>>,
    /// Its name on the bus.
    owner: Option<String>,
}

async fn connect(bus: Option<Connection>) -> ashpd::Result<Portal> {
    // The property shows whether the portal is there and has this part; ashpd only looks for the part.
    let bus = bus.ok_or(zbus::Error::InterfaceNotFound)?;
    let asked = Proxy::new(&bus, PORTAL, PORTAL_PATH, SHORTCUTS).await?;
    asked.get_property::<u32>("version").await?;
    let name = BusName::try_from(PORTAL).map_err(zbus::Error::from)?;
    let owner = DBusProxy::new(&bus).await?.get_name_owner(name).await;
    let shortcuts = GlobalShortcuts::with_connection(bus).await?;
    let pressed = Box::pin(shortcuts.receive_activated().await?);
    Ok(Portal {
        shortcuts,
        pressed,
        owner: owner.ok().map(|name| name.to_string()),
    })
}

impl Shortcuts {
    fn refuse(&self, what: &'static str, detail: &str, keys: &Keys) {
        for (id, _) in keys {
            let error = ShellError::system(what, detail);
            tell(&self.shell, Event::HotkeyRefused { id: *id, error });
        }
    }

    /// There is no portal now. Returns when it is worth another look: a portal has come, or the user
    /// has chosen other shortcuts. Says so unless the user knows. Where the desktop had taken them
    /// before, the portal is only late, and that is worth words only when it stays away.
    async fn wait_for_portal(&mut self) -> Result<(), Ended> {
        let by_user = std::mem::replace(&mut self.wish.by_user, false);
        let keys = self.wish.keys.clone();
        let is_late = !by_user && is_known(&self.known, TAKEN, &keys);
        let mut untold = by_user || !is_known(&self.known, TOLD, &keys);
        let tell_at = Instant::now() + if is_late { LATE } else { Duration::ZERO };
        loop {
            tokio::select! {
                () = sleep_until(tell_at), if untold => {
                    untold = false;
                    if !by_user {
                        remember(&self.known, TOLD, &keys);
                    }
                    self.refuse("this desktop has no shortcuts for programs", BY_HAND, &keys);
                }
                Some(_) = next_owner(&mut self.owners) => return Ok(()),
                keys = self.wanted.recv() => return self.take(keys),
            }
        }
    }

    fn take(&mut self, keys: Option<Keys>) -> Result<(), Ended> {
        let keys = keys.ok_or(Ended)?;
        self.wish = Wish {
            keys,
            by_user: true,
        };
        Ok(())
    }

    /// Returns when the portal is another one than this, which knows nothing of the shortcuts.
    async fn serve(&mut self, mut portal: Portal) -> Result<(), Ended> {
        let mut session: Option<Session<GlobalShortcuts>> = None;
        loop {
            if let Some(old) = session.take() {
                let _ = timeout(START_LIMIT, old.close()).await;
            }
            // Leaves the wish as one that was dealt with, for the next portal.
            let by_user = std::mem::replace(&mut self.wish.by_user, false);
            let keys = self.wish.keys.clone();
            let may_ask = by_user || is_known(&self.known, TAKEN, &keys);
            if !keys.is_empty() && !may_ask {
                let news = !is_known(&self.known, TOLD, &keys);
                remember(&self.known, TOLD, &keys);
                if news {
                    let advice = "choose it once more in Settings";
                    self.refuse("the desktop was not asked for it yet", advice, &keys);
                }
            }
            if !keys.is_empty() && may_ask {
                let bound = tokio::select! {
                    bound = bind(&portal.shortcuts, &keys) => bound,
                    // The answer to the dialog may take for ever; a newer wish replaces it.
                    newer = self.wanted.recv() => {
                        self.take(newer)?;
                        continue;
                    }
                    () = other_owner(&mut self.owners, &portal.owner) => {
                        self.wish.by_user = by_user;
                        sleep(SETTLE).await;
                        return Ok(());
                    }
                };
                session = self.bound(bound, &keys);
            }
            loop {
                tokio::select! {
                    keys = self.wanted.recv() => {
                        self.take(keys)?;
                        break;
                    }
                    Some(key) = portal.pressed.next() => {
                        if let Ok(id) = key.shortcut_id().parse() {
                            let token = token_of(key.options());
                            tell(&self.shell, Event::Hotkey { id, token });
                        }
                    }
                    () = other_owner(&mut self.owners, &portal.owner) => {
                        tracing::info!("the portal for shortcuts has ended");
                        sleep(SETTLE).await;
                        return Ok(());
                    }
                }
            }
        }
    }

    fn bound(
        &self,
        bound: ashpd::Result<(Session<GlobalShortcuts>, Vec<u16>)>,
        keys: &Keys,
    ) -> Option<Session<GlobalShortcuts>> {
        match bound {
            Ok((session, taken)) => {
                let missing = keys.iter().filter(|(id, _)| !taken.contains(id));
                let missing: Keys = missing.cloned().collect();
                if missing.is_empty() {
                    remember(&self.known, TAKEN, keys);
                }
                // Plasma 5.27 says yes and takes none, for every program and every time.
                self.refuse("the desktop did not take it", BY_HAND, &missing);
                return Some(session);
            }
            Err(ashpd::Error::Response(ResponseError::Cancelled)) => {
                let advice = "choose it once more in Settings to be asked again";
                self.refuse("it was not allowed", advice, keys);
            }
            Err(e) => {
                tracing::warn!(%e, "the desktop refused the shortcuts");
                self.refuse("the desktop refused it", BY_HAND, keys);
            }
        }
        None
    }
}

/// Waits until the portal is not the one of this name any more.
async fn other_owner(owners: &mut Option<NameOwnerChangedStream>, ours: &Option<String>) {
    while next_owner(owners).await == *ours {}
}

/// Waits for the user where the desktop asks. Returns the ids that it took.
async fn bind(
    portal: &GlobalShortcuts,
    keys: &Keys,
) -> ashpd::Result<(Session<GlobalShortcuts>, Vec<u16>)> {
    let session = portal.create_session(CreateSessionOptions::default());
    let session = timeout(START_LIMIT, session)
        .await
        .map_err(|_| ashpd::Error::NoResponse)??;
    let shortcuts: Vec<_> = keys
        .iter()
        .map(|(id, key)| {
            NewShortcut::new(id.to_string(), describe(*id))
                .preferred_trigger(portal_trigger(key).as_str())
        })
        .collect();
    let options = BindShortcutsOptions::default();
    let taken = portal
        .bind_shortcuts(&session, &shortcuts, None, options)
        .await?
        .response()?
        .shortcuts()
        .iter()
        .filter_map(|s| s.id().parse().ok())
        .collect();
    Ok((session, taken))
}

/// Shown in the dialog and the settings of the desktop. The ids are those of app.
fn describe(id: u16) -> &'static str {
    match id {
        1 => "Open Farscreen",
        2 => "Stop sending",
        _ => "Farscreen",
    }
}

fn token_of(options: &HashMap<String, OwnedValue>) -> Option<String> {
    options
        .get("activation_token")
        .and_then(|t| t.try_clone().ok())
        .and_then(|t| t.try_into().ok())
}

/// The ids and keys, one per line.
fn lines(keys: &Keys) -> String {
    let line = |(id, key): &(u16, Hotkey)| format!("{id} {}\n", portal_trigger(key));
    keys.iter().map(line).collect()
}

/// The lines below `what` in the file.
fn noted(file: &Path, what: &str) -> Option<String> {
    let text = std::fs::read_to_string(file).ok()?;
    let mut below = text.lines().skip_while(|line| *line != what).skip(1);
    let below = below.by_ref().take_while(|l| ![TAKEN, TOLD].contains(l));
    let found: String = below.map(|line| format!("{line}\n")).collect();
    (!found.is_empty()).then_some(found)
}

fn is_known(file: &Path, what: &str, keys: &Keys) -> bool {
    noted(file, what).is_some_and(|known| known == lines(keys))
}

/// Notes one fact and leaves the other: that the user was told today does not mean that the desktop
/// has forgotten the shortcuts.
fn remember(file: &Path, what: &str, keys: &Keys) {
    if is_known(file, what, keys) {
        return;
    }
    let mut text = format!("{what}\n{}", lines(keys));
    for other in [TAKEN, TOLD].into_iter().filter(|other| *other != what) {
        if let Some(lines) = noted(file, other) {
            text.push_str(&format!("{other}\n{lines}"));
        }
    }
    let folder = file.parent().map_or(Ok(()), std::fs::create_dir_all);
    if let Err(e) = folder.and_then(|()| std::fs::write(file, text)) {
        tracing::warn!(%e, "could not note what the desktop did with the shortcuts");
    }
}

#[cfg(test)]
mod tests;
