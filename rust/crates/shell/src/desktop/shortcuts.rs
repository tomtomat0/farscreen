//! Global shortcuts on Wayland, where no program can take keys for itself: the GlobalShortcuts
//! portal asks the desktop for them.
//!
//! The first request for a shortcut opens a dialog of the desktop. Farscreen must not do that by
//! itself at every start, so it asks for the shortcuts of the saved settings only when the desktop
//! has taken exactly these before. A change of the settings is made by the user, and asks. Shortcuts
//! that do not work are told at the first start with them, not at every one.

use std::{collections::HashMap, path::Path, path::PathBuf};

use ashpd::desktop::{
    CreateSessionOptions, ResponseError, Session,
    global_shortcuts::{BindShortcutsOptions, GlobalShortcuts, NewShortcut},
};
use futures_util::StreamExt;
use tokio::{sync::mpsc, time::timeout};
use zbus::{Connection, Proxy, zvariant::OwnedValue};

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

/// What always works, as a second start shows the panel.
const BY_HAND: &str =
    "add one in the settings of the desktop that starts Farscreen, which opens the panel";

type Keys = Vec<(u16, Hotkey)>;

pub(super) async fn run(
    shell: ShellHandle,
    bus: Option<Connection>,
    known: PathBuf,
    mut wanted: mpsc::UnboundedReceiver<Keys>,
) {
    let refuse = |id: u16, what: &'static str, detail: &str| {
        let error = ShellError::system(what, detail);
        tell(&shell, Event::HotkeyRefused { id, error });
    };
    // Without shortcuts the portal is not even started.
    let first = loop {
        match wanted.recv().await {
            Some(keys) if keys.is_empty() => {}
            Some(keys) => break keys,
            None => return,
        }
    };
    let connected = async {
        // The property shows whether the portal is there and has this part; ashpd only looks for the
        // part.
        let both = async {
            let bus = bus.ok_or(zbus::Error::InterfaceNotFound)?;
            let asked = Proxy::new(&bus, PORTAL, PORTAL_PATH, SHORTCUTS).await?;
            asked.get_property::<u32>("version").await?;
            let portal = GlobalShortcuts::with_connection(bus).await?;
            let pressed = portal.receive_activated().await?;
            Ok::<_, ashpd::Error>((portal, pressed))
        };
        both.await
            .inspect_err(|e| tracing::info!(%e, "no shortcuts"))
            .ok()
    };
    let Ok(Some((portal, pressed))) = timeout(START_LIMIT, connected).await else {
        let mut news = !is_known(&known, TOLD, &first);
        remember(&known, TOLD, &first);
        let mut keys = first;
        loop {
            for (id, _) in keys.into_iter().filter(|_| news) {
                refuse(id, "this desktop has no shortcuts for programs", BY_HAND);
            }
            // From here on the user has chosen them just now.
            news = true;
            keys = match wanted.recv().await {
                Some(keys) => keys,
                None => return,
            };
        }
    };
    let mut pressed = std::pin::pin!(pressed);
    let mut session: Option<Session<GlobalShortcuts>> = None;
    let mut next = Some(first);
    let mut by_user = false;
    loop {
        let Some(keys) = next.take() else {
            tokio::select! {
                keys = wanted.recv() => match keys {
                    Some(keys) => next = Some(keys),
                    None => return,
                },
                Some(key) = pressed.next() => {
                    if let Ok(id) = key.shortcut_id().parse() {
                        let token = token_of(key.options());
                        tell(&shell, Event::Hotkey { id, token });
                    }
                }
            }
            continue;
        };
        if let Some(old) = session.take() {
            let _ = timeout(START_LIMIT, old.close()).await;
        }
        if keys.is_empty() {
            continue;
        }
        if !std::mem::replace(&mut by_user, true) && !is_known(&known, TAKEN, &keys) {
            let news = !is_known(&known, TOLD, &keys);
            remember(&known, TOLD, &keys);
            for (id, _) in keys.into_iter().filter(|_| news) {
                refuse(
                    id,
                    "the desktop was not asked for it yet",
                    "choose it once more in Settings",
                );
            }
            continue;
        }
        let bound = tokio::select! {
            bound = bind(&portal, &keys) => bound,
            // The answer to the dialog may take for ever; a newer wish replaces it.
            newer = wanted.recv() => match newer {
                Some(newer) => {
                    next = Some(newer);
                    continue;
                }
                None => return,
            },
        };
        match bound {
            Ok((new, taken)) => {
                session = Some(new);
                let missing: Vec<_> = keys.iter().filter(|(id, _)| !taken.contains(id)).collect();
                for (id, _) in &missing {
                    // Plasma 5.27 says yes and takes none, for every program and every time.
                    refuse(*id, "the desktop did not take it", BY_HAND);
                }
                if missing.is_empty() {
                    remember(&known, TAKEN, &keys);
                }
            }
            Err(ashpd::Error::Response(ResponseError::Cancelled)) => {
                for (id, _) in keys {
                    let advice = "choose it once more in Settings to be asked again";
                    refuse(id, "it was not allowed", advice);
                }
            }
            Err(e) => {
                tracing::warn!(%e, "the desktop refused the shortcuts");
                for (id, _) in keys {
                    refuse(id, "the desktop refused it", BY_HAND);
                }
            }
        }
    }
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

/// What was the matter with the shortcuts, then ids and keys, one per line.
fn note(what: &str, keys: &Keys) -> String {
    let lines = keys
        .iter()
        .map(|(id, k)| format!("{id} {}\n", portal_trigger(k)));
    format!("{what}\n{}", lines.collect::<String>())
}

fn is_known(file: &Path, what: &str, keys: &Keys) -> bool {
    std::fs::read_to_string(file).is_ok_and(|known| known == note(what, keys))
}

fn remember(file: &Path, what: &str, keys: &Keys) {
    if is_known(file, what, keys) {
        return;
    }
    let folder = file.parent().map_or(Ok(()), std::fs::create_dir_all);
    if let Err(e) = folder.and_then(|()| std::fs::write(file, note(what, keys))) {
        tracing::warn!(%e, "could not note what the desktop did with the shortcuts");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notes_are_about_exactly_these_shortcuts() {
        let folder = std::env::temp_dir().join(format!("farscreen-keys-{}", std::process::id()));
        let file = folder.join("known");
        let keys = |text: &[&str]| -> Keys {
            (1..).zip(text.iter().map(|t| t.parse().unwrap())).collect()
        };
        let both = keys(&["Ctrl+Shift+F", "F9"]);
        assert!(!is_known(&file, TAKEN, &both));
        remember(&file, TAKEN, &both);
        assert!(is_known(&file, TAKEN, &both) && !is_known(&file, TOLD, &both));
        assert!(!is_known(&file, TAKEN, &keys(&["Ctrl+Shift+F"])));
        assert!(!is_known(&file, TAKEN, &keys(&["Ctrl+Shift+F", "F8"])));
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
