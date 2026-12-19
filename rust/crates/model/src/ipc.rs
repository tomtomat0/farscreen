use serde::{Deserialize, Serialize};

string_enum! {
    /// The app's own windows.
    pub enum WindowKind {
        Panel = "panel",
        Settings = "settings",
    }
}

/// One-off nudges to a window that are not part of the state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum UiSignal {
    /// The panel was just shown.
    Shown,
    /// Open this settings section.
    Section { section: String },
}
