//! Content of the tray menu as plain data; tray.rs turns it into a native menu.

use serde_json::{Value, json};

use crate::state::{TrayReceiver, TrayState};

#[derive(Debug, Clone, PartialEq)]
pub enum MenuItem {
    Separator,
    Action {
        label: String,
        action: Action,
    },
    Disabled {
        label: String,
    },
    Submenu {
        label: String,
        enabled: bool,
        items: Vec<MenuItem>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    OpenPanel,
    /// A `Command` of src/shared/commands.ts.
    Command(Value),
}

const MAX_RECEIVERS: usize = 12;

/// Windows treats '&' in menu labels as an accelerator marker, Linux '_'.
const MARKER: &str = if cfg!(windows) { "&" } else { "_" };

fn label(text: &str) -> String {
    text.replace(MARKER, &MARKER.repeat(2))
}

fn can_receive(r: &TrayReceiver) -> bool {
    r.online && r.auth != "unsupported"
}

pub fn tray_menu(state: &TrayState) -> Vec<MenuItem> {
    let action = |label: String, action| MenuItem::Action { label, action };
    let command = |label: String, command| MenuItem::Action {
        label,
        action: Action::Command(command),
    };

    let mut items = vec![
        action("Open Farscreen".into(), Action::OpenPanel),
        MenuItem::Separator,
    ];
    for session in &state.sessions {
        items.push(command(
            label(&format!(
                "Stop sending to {}",
                state.receiver_name(&session.receiver_id)
            )),
            json!({ "type": "receiver.disconnect", "receiverId": session.receiver_id }),
        ));
    }
    if state.sessions.len() > 1 {
        items.push(command(
            "Stop sending to all".into(),
            json!({ "type": "sessions.stopAll" }),
        ));
    }

    let mut targets: Vec<_> = state
        .receivers
        .iter()
        .filter(|r| can_receive(r) && !state.sessions.iter().any(|s| s.receiver_id == r.id))
        .collect();
    targets.sort_by_cached_key(|r| r.name.to_lowercase());
    if targets.is_empty() {
        // The one that is in use was found.
        if cfg!(windows) || state.sessions.is_empty() {
            items.push(MenuItem::Disabled {
                label: "No devices found yet".into(),
            });
        }
    } else {
        items.push(MenuItem::Submenu {
            label: "Send to".into(),
            enabled: state.selected_source.is_some(),
            items: targets
                .iter()
                .take(MAX_RECEIVERS)
                .map(|r| {
                    command(
                        label(&r.name),
                        json!({ "type": "receiver.connect", "receiverId": r.id }),
                    )
                })
                .collect(),
        });
    }
    items.push(command(
        "Choose files…".into(),
        json!({ "type": "media.browse" }),
    ));
    items.push(MenuItem::Separator);
    #[cfg(target_os = "linux")]
    let restart = state.update.as_ref().is_some_and(|u| u.restart);
    #[cfg(windows)]
    let restart = false;
    if restart {
        items.push(command(
            "Restart to use the new version".into(),
            json!({ "type": "app.installUpdate" }),
        ));
    } else if let Some(update) = state.update.as_ref().filter(|u| u.status == "ready") {
        items.push(update_item(update.version.as_deref()));
    }
    items.push(command(
        "Settings".into(),
        json!({ "type": "app.openSettings" }),
    ));
    items.push(command(
        "Quit Farscreen".into(),
        json!({ "type": "app.quit" }),
    ));
    items
}

#[cfg(windows)]
fn update_item(version: Option<&str>) -> MenuItem {
    let version = version.unwrap_or("the new version");
    MenuItem::Action {
        label: label(&format!("Restart to update to {version}")),
        action: Action::Command(json!({ "type": "app.installUpdate" })),
    }
}

/// The package manager installs it, so this opens the page of the release, as the pages do.
#[cfg(target_os = "linux")]
fn update_item(version: Option<&str>) -> MenuItem {
    const RELEASES: &str = concat!(env!("CARGO_PKG_REPOSITORY"), "/releases");
    // It comes from the network and becomes part of an address.
    let plain = |v: &&str| {
        v.chars()
            .all(|c| c.is_ascii_alphanumeric() || ".-".contains(c))
    };
    let (text, url) = match version.filter(plain) {
        Some(v) => (format!("Get Farscreen {v}"), format!("{RELEASES}/tag/v{v}")),
        None => ("Get the new version".into(), RELEASES.into()),
    };
    MenuItem::Action {
        label: label(&text),
        action: Action::Command(json!({ "type": "app.openExternal", "url": url })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{TrayUpdate, tests::sample};

    fn commands(items: &[MenuItem]) -> Vec<&str> {
        items
            .iter()
            .filter_map(|i| match i {
                MenuItem::Action {
                    action: Action::Command(c),
                    ..
                } => c["type"].as_str(),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn offers_what_is_possible_right_now() {
        let idle = tray_menu(&sample(&[]));
        let labels = idle.iter().find_map(|i| match i {
            MenuItem::Submenu {
                items,
                enabled: true,
                ..
            } => Some(items),
            _ => None,
        });
        let labels: Vec<_> = labels
            .into_iter()
            .flatten()
            .map(|i| match i {
                MenuItem::Action { label, .. } => label.as_str(),
                _ => "",
            })
            .collect();
        let speaker = if cfg!(windows) {
            "R&&B speaker"
        } else {
            "R&B speaker"
        };
        assert_eq!(labels, ["Living room", speaker]);

        assert_eq!(
            commands(&tray_menu(&sample(&["a", "b"]))),
            [
                "receiver.disconnect",
                "receiver.disconnect",
                "sessions.stopAll",
                "media.browse",
                "app.openSettings",
                "app.quit"
            ]
        );
        // Windows keeps the old line.
        let says_none = |state| {
            let none = |i: &MenuItem| matches!(i, MenuItem::Disabled { label } if label.starts_with("No devices"));
            tray_menu(&state).iter().any(none)
        };
        assert_eq!(says_none(sample(&["a", "b"])), cfg!(windows));
        let mut nothing = sample(&[]);
        nothing.receivers.clear();
        assert!(says_none(nothing));
        let mut busy = sample(&["a", "b"]);
        busy.update = Some(TrayUpdate {
            status: "ready".into(),
            ..TrayUpdate::default()
        });
        assert_eq!(
            commands(&tray_menu(&busy)),
            [
                "receiver.disconnect",
                "receiver.disconnect",
                "sessions.stopAll",
                "media.browse",
                if cfg!(windows) {
                    "app.installUpdate"
                } else {
                    "app.openExternal"
                },
                "app.openSettings",
                "app.quit"
            ]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_installed_update_restarts() {
        let mut state = sample(&[]);
        state.update = Some(TrayUpdate {
            status: "ready".into(),
            version: Some("1.2.3".into()),
            restart: true,
        });
        let menu = tray_menu(&state);
        let commands = commands(&menu);
        assert!(commands.contains(&"app.installUpdate"));
        assert!(commands.iter().all(|c| *c != "app.openExternal"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_update_opens_the_page_of_its_release() {
        let url = |version| match update_item(version) {
            MenuItem::Action {
                action: Action::Command(c),
                ..
            } => c["url"].as_str().unwrap_or_default().to_owned(),
            _ => String::new(),
        };
        let releases = "https://github.com/tomtomat0/farscreen/releases";
        assert_eq!(
            url(Some("1.2.3-beta.1")),
            format!("{releases}/tag/v1.2.3-beta.1")
        );
        assert_eq!(url(Some("1/../../evil")), releases);
        assert_eq!(url(None), releases);
        assert_eq!(label("my_tv & more"), "my__tv & more");
    }
}
