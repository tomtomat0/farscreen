//! The part of the app state (src/shared/model.ts) the tray needs, and its wording.

use serde::Deserialize;

/// Read from the full `AppState` JSON; unknown and missing fields are fine.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TrayState {
    pub settings: TraySettings,
    pub selected_source: Option<TraySource>,
    pub sources: Vec<NamedSource>,
    pub receivers: Vec<TrayReceiver>,
    pub sessions: Vec<TraySession>,
    pub queue: TrayQueue,
    pub update: Option<TrayUpdate>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TraySettings {
    pub theme: ThemeChoice,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ThemeChoice {
    Light,
    Dark,
    #[default]
    #[serde(other)]
    System,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TraySource {
    /// `display`, `window`, `audio` or `media`.
    pub kind: String,
    pub source_id: String,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct NamedSource {
    pub source_id: String,
    pub name: String,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TrayReceiver {
    pub id: String,
    pub name: String,
    pub online: bool,
    pub auth: String,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TraySession {
    pub receiver_id: String,
    pub source: TraySource,
    pub state: String,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TrayQueue {
    pub items: Vec<TrayQueueItem>,
    pub current_id: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TrayQueueItem {
    pub id: String,
    pub name: String,
    pub title: String,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TrayUpdate {
    pub status: String,
    pub version: Option<String>,
    /// Linux: it is installed and takes over after a restart.
    pub restart: bool,
}

/// Windows shows at most 127 UTF-16 units of a tray tooltip.
const TOOLTIP_MAX: usize = 127;

impl TrayState {
    pub fn from_json(json: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(json)
    }

    pub fn receiver_name(&self, id: &str) -> &str {
        self.receivers
            .iter()
            .find(|r| r.id == id)
            .map_or("a device", |r| &r.name)
    }

    /// Sessions that are sending or trying to.
    pub fn live_sessions(&self) -> impl Iterator<Item = &TraySession> {
        self.sessions.iter().filter(|s| s.state != "error")
    }

    pub fn source_name(&self, source: &TraySource) -> &str {
        match source.kind.as_str() {
            "audio" => "computer sound",
            "media" => self
                .queue
                .items
                .iter()
                .find(|i| Some(&i.id) == self.queue.current_id.as_ref())
                .map_or("files", |i| {
                    if i.title.is_empty() {
                        &i.name
                    } else {
                        &i.title
                    }
                }),
            kind => self
                .sources
                .iter()
                .find(|s| s.source_id == source.source_id)
                .map_or(
                    if kind == "display" {
                        "a screen"
                    } else {
                        "a window"
                    },
                    |s| &s.name,
                ),
        }
    }

    pub fn tooltip(&self) -> String {
        let live: Vec<_> = self.live_sessions().collect();
        let Some(first) = live.first() else {
            return "Farscreen".into();
        };
        let names: Vec<_> = live
            .iter()
            .map(|s| cut(self.receiver_name(&s.receiver_id), 40))
            .collect();
        let what = cut(self.source_name(&first.source), 40);
        cut(
            &format!("Farscreen: sending {what} to {}", list_names(&names)),
            TOOLTIP_MAX,
        )
    }
}

pub fn list_names(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// At most `max` UTF-16 units, the length Windows counts in.
pub(crate) fn cut(text: &str, max: usize) -> String {
    if text.encode_utf16().count() <= max {
        return text.to_owned();
    }
    let mut used = 1; // the ellipsis
    let mut out: String = text
        .chars()
        .take_while(|c| {
            used += c.len_utf16();
            used <= max
        })
        .collect();
    out.push('…');
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub fn sample(sessions: &[&str]) -> TrayState {
        let receiver = |id: &str, name: &str, online| TrayReceiver {
            id: id.into(),
            name: name.into(),
            online,
            auth: "none".into(),
        };
        let display = TraySource {
            kind: "display".into(),
            source_id: "screen:0:0".into(),
        };
        TrayState {
            sources: vec![NamedSource {
                source_id: "screen:0:0".into(),
                name: "Display 1".into(),
            }],
            selected_source: Some(display.clone()),
            receivers: vec![
                receiver("b", "R&B speaker", true),
                receiver("a", "Living room", true),
                receiver("c", "Old box", false),
            ],
            sessions: sessions
                .iter()
                .map(|id| TraySession {
                    receiver_id: (*id).into(),
                    source: display.clone(),
                    state: "active".into(),
                })
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn tooltip_stays_within_the_windows_limit() {
        assert_eq!(sample(&[]).tooltip(), "Farscreen");
        assert_eq!(
            sample(&["a"]).tooltip(),
            "Farscreen: sending Display 1 to Living room"
        );
        let ids: Vec<_> = (0..9).map(|i| format!("r{i}")).collect();
        let mut long = sample(&ids.iter().map(String::as_str).collect::<Vec<_>>());
        long.receivers = ids
            .iter()
            .map(|id| TrayReceiver {
                id: id.clone(),
                name: format!("Receiver with a rather long name number {}", &id[1..]),
                ..Default::default()
            })
            .collect();
        let tip = long.tooltip();
        assert!(tip.starts_with("Farscreen: sending Display 1 to Receiver with a rather long"));
        assert!(tip.encode_utf16().count() <= 127 && tip.ends_with('…'));
        let mut many = sample(&["a"; 9]);
        many.receivers[1].name = "Receiver 🎵 with a rather long name, number 🎵🎵🎵🎵".into();
        let tip = many.tooltip();
        assert!(tip.encode_utf16().count() <= 127 && tip.ends_with('…'));
        assert_eq!(
            list_names(&["a".into(), "b".into(), "c".into()]),
            "a, b and c"
        );
    }

    #[test]
    fn reads_a_partial_state() {
        let s = TrayState::from_json(
            r#"{"settings":{"theme":"dark","fps":30},"selectedSource":null,"update":{"status":"idle"}}"#,
        );
        assert_eq!(s.map(|s| s.settings.theme).ok(), Some(ThemeChoice::Dark));
        let s = TrayState::from_json(r#"{"settings":{"theme":"purple"}}"#);
        assert_eq!(s.map(|s| s.settings.theme).ok(), Some(ThemeChoice::System));
    }
}
