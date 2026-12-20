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

/// Windows treats '&' in menu labels as an accelerator marker.
fn label(text: &str) -> String {
    text.replace('&', "&&")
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
    items.push(if targets.is_empty() {
        MenuItem::Disabled {
            label: "No devices found yet".into(),
        }
    } else {
        MenuItem::Submenu {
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
        }
    });
    items.push(command(
        "Choose files…".into(),
        json!({ "type": "media.browse" }),
    ));
    items.push(MenuItem::Separator);
    if let Some(update) = state.update.as_ref().filter(|u| u.status == "ready") {
        let version = update.version.as_deref().unwrap_or("the new version");
        items.push(command(
            label(&format!("Restart to update to {version}")),
            json!({ "type": "app.installUpdate" }),
        ));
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
        assert_eq!(labels, ["Living room", "R&&B speaker"]);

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
        let mut busy = sample(&["a", "b"]);
        busy.update = Some(TrayUpdate {
            status: "ready".into(),
            version: None,
        });
        assert_eq!(
            commands(&tray_menu(&busy)),
            [
                "receiver.disconnect",
                "receiver.disconnect",
                "sessions.stopAll",
                "media.browse",
                "app.installUpdate",
                "app.openSettings",
                "app.quit"
            ]
        );
    }
}
