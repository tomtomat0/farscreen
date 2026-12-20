use crate::{ErrorCode, FarscreenError, RepeatMode, Settings, SettingsPatch, SourceSpec, json};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;

/// Everything a window, a phone or the tray can ask the app to do.
///
/// `Debug` writes the JSON, without typed text, passwords and PINs.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all_fields = "camelCase")]
pub enum Command {
    // -- source ---------------------------------------------------------------------------------
    /// Choose what gets sent, to every connected receiver and to future ones.
    #[serde(rename = "source.select")]
    SourceSelect { source: SourceSpec },
    /// Read displays, windows and thumbnails again.
    #[serde(rename = "sources.refresh")]
    SourcesRefresh,

    // -- receivers ------------------------------------------------------------------------------
    /// Start sending the selected source, or `source`.
    #[serde(rename = "receiver.connect")]
    ReceiverConnect {
        receiver_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        source: Option<SourceSpec>,
    },
    #[serde(rename = "receiver.disconnect")]
    ReceiverDisconnect { receiver_id: String },
    /// `level` is 0 to 1.
    #[serde(rename = "receiver.setVolume")]
    ReceiverSetVolume {
        receiver_id: String,
        #[serde(serialize_with = "json::number")]
        level: f64,
    },
    #[serde(rename = "receiver.setMuted")]
    ReceiverSetMuted { receiver_id: String, muted: bool },
    /// Add a receiver that discovery cannot see, by IP address or host name.
    #[serde(rename = "receiver.addByAddress")]
    ReceiverAddByAddress { address: String },
    /// Forget a receiver added by address, or the stored pairing or password of any receiver.
    #[serde(rename = "receiver.forget")]
    ReceiverForget { receiver_id: String },
    /// Answer an `AuthPrompt`.
    #[serde(rename = "receiver.submitAuth")]
    ReceiverSubmitAuth { receiver_id: String, secret: String },
    #[serde(rename = "receiver.cancelAuth")]
    ReceiverCancelAuth { receiver_id: String },
    #[serde(rename = "discovery.rescan")]
    DiscoveryRescan,

    // -- sessions -------------------------------------------------------------------------------
    /// Freeze what the receiver shows without disconnecting.
    #[serde(rename = "session.pause")]
    SessionPause { receiver_id: String },
    #[serde(rename = "session.resume")]
    SessionResume { receiver_id: String },
    #[serde(rename = "sessions.stopAll")]
    SessionsStopAll,

    // -- media queue ----------------------------------------------------------------------------
    /// Add files by absolute path. `play` starts the first one right away.
    #[serde(rename = "media.add")]
    MediaAdd {
        paths: Vec<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        play: Option<bool>,
    },
    /// Show the system file picker, then add the chosen files.
    #[serde(rename = "media.browse")]
    MediaBrowse,
    #[serde(rename = "media.remove")]
    MediaRemove { item_id: String },
    #[serde(rename = "media.clear")]
    MediaClear,
    /// Positions outside the queue mean its nearest end.
    #[serde(rename = "media.move")]
    MediaMove { item_id: String, to_index: i64 },
    /// Play an item (default: current or first). Also selects the media source.
    #[serde(rename = "media.play")]
    MediaPlay {
        #[serde(skip_serializing_if = "Option::is_none")]
        item_id: Option<String>,
    },
    #[serde(rename = "media.pause")]
    MediaPause,
    #[serde(rename = "media.resume")]
    MediaResume,
    #[serde(rename = "media.stop")]
    MediaStop,
    #[serde(rename = "media.seek")]
    MediaSeek {
        #[serde(serialize_with = "json::number")]
        position_sec: f64,
    },
    #[serde(rename = "media.next")]
    MediaNext,
    #[serde(rename = "media.previous")]
    MediaPrevious,
    #[serde(rename = "media.setRepeat")]
    MediaSetRepeat { repeat: RepeatMode },
    #[serde(rename = "media.setShuffle")]
    MediaSetShuffle { shuffle: bool },
    #[serde(rename = "media.setSubtitle")]
    MediaSetSubtitle { subtitle_id: Option<String> },

    // -- settings and app -----------------------------------------------------------------------
    #[serde(rename = "settings.update")]
    SettingsUpdate {
        #[serde(default)]
        patch: SettingsPatch,
    },
    #[serde(rename = "settings.reset")]
    SettingsReset,
    #[serde(rename = "notice.dismiss")]
    NoticeDismiss { notice_id: String },
    /// Show the settings window, optionally on a given section.
    #[serde(rename = "app.openSettings")]
    AppOpenSettings {
        #[serde(skip_serializing_if = "Option::is_none")]
        section: Option<String>,
    },
    /// Open the receiver page in the default browser of this computer.
    #[serde(rename = "app.openReceiverPage")]
    AppOpenReceiverPage,
    /// Open the operating system's own wireless display (Miracast) picker.
    #[serde(rename = "app.openSystemCast")]
    AppOpenSystemCast,
    /// Open a help link in the default browser. Only allow-listed hosts are opened.
    #[serde(rename = "app.openExternal")]
    AppOpenExternal { url: String },
    #[serde(rename = "app.hidePanel")]
    AppHidePanel,
    /// Keep the panel open when it loses focus.
    #[serde(rename = "app.setPanelPinned")]
    AppSetPanelPinned { pinned: bool },
    #[serde(rename = "app.quit")]
    AppQuit,
    /// Look for a new version now.
    #[serde(rename = "app.checkForUpdates")]
    AppCheckForUpdates,
    /// Quit, install the downloaded update and open Farscreen again.
    #[serde(rename = "app.installUpdate")]
    AppInstallUpdate,

    // -- virtual display ------------------------------------------------------------------------
    #[serde(rename = "virtualDisplay.enable")]
    VirtualDisplayEnable,
    #[serde(rename = "virtualDisplay.disable")]
    VirtualDisplayDisable,
    #[serde(rename = "virtualDisplay.refresh")]
    VirtualDisplayRefresh,

    // -- phone remote ---------------------------------------------------------------------------
    /// New pairing key and code; disconnects every paired remote.
    #[serde(rename = "remote.resetPairing")]
    RemoteResetPairing,
    /// The pairing card is shown or hidden: typed codes count only while shown and shortly after.
    #[serde(rename = "remote.setCodeEntryOpen")]
    RemoteSetCodeEntryOpen { open: bool },
    /// Relative motion in CSS pixels of the remote's trackpad.
    #[serde(rename = "input.pointerMove")]
    InputPointerMove {
        #[serde(serialize_with = "json::number")]
        dx: f64,
        #[serde(serialize_with = "json::number")]
        dy: f64,
    },
    #[serde(rename = "input.pointerButton")]
    InputPointerButton {
        button: PointerButton,
        action: PointerAction,
    },
    #[serde(rename = "input.scroll")]
    InputScroll {
        #[serde(serialize_with = "json::number")]
        dx: f64,
        #[serde(serialize_with = "json::number")]
        dy: f64,
    },
    /// Type text as if on the keyboard.
    #[serde(rename = "input.text")]
    InputText { text: String },
    #[serde(rename = "input.key")]
    InputKey {
        key: RemoteKey,
        #[serde(skip_serializing_if = "Option::is_none")]
        modifiers: Option<Vec<KeyModifier>>,
    },
}

string_enum! {
    pub enum CommandType {
        SourceSelect = "source.select",
        SourcesRefresh = "sources.refresh",
        ReceiverConnect = "receiver.connect",
        ReceiverDisconnect = "receiver.disconnect",
        ReceiverSetVolume = "receiver.setVolume",
        ReceiverSetMuted = "receiver.setMuted",
        ReceiverAddByAddress = "receiver.addByAddress",
        ReceiverForget = "receiver.forget",
        ReceiverSubmitAuth = "receiver.submitAuth",
        ReceiverCancelAuth = "receiver.cancelAuth",
        DiscoveryRescan = "discovery.rescan",
        SessionPause = "session.pause",
        SessionResume = "session.resume",
        SessionsStopAll = "sessions.stopAll",
        MediaAdd = "media.add",
        MediaBrowse = "media.browse",
        MediaRemove = "media.remove",
        MediaClear = "media.clear",
        MediaMove = "media.move",
        MediaPlay = "media.play",
        MediaPause = "media.pause",
        MediaResume = "media.resume",
        MediaStop = "media.stop",
        MediaSeek = "media.seek",
        MediaNext = "media.next",
        MediaPrevious = "media.previous",
        MediaSetRepeat = "media.setRepeat",
        MediaSetShuffle = "media.setShuffle",
        MediaSetSubtitle = "media.setSubtitle",
        SettingsUpdate = "settings.update",
        SettingsReset = "settings.reset",
        NoticeDismiss = "notice.dismiss",
        AppOpenSettings = "app.openSettings",
        AppOpenReceiverPage = "app.openReceiverPage",
        AppOpenSystemCast = "app.openSystemCast",
        AppOpenExternal = "app.openExternal",
        AppHidePanel = "app.hidePanel",
        AppSetPanelPinned = "app.setPanelPinned",
        AppQuit = "app.quit",
        AppCheckForUpdates = "app.checkForUpdates",
        AppInstallUpdate = "app.installUpdate",
        VirtualDisplayEnable = "virtualDisplay.enable",
        VirtualDisplayDisable = "virtualDisplay.disable",
        VirtualDisplayRefresh = "virtualDisplay.refresh",
        RemoteResetPairing = "remote.resetPairing",
        RemoteSetCodeEntryOpen = "remote.setCodeEntryOpen",
        InputPointerMove = "input.pointerMove",
        InputPointerButton = "input.pointerButton",
        InputScroll = "input.scroll",
        InputText = "input.text",
        InputKey = "input.key",
    }
}

string_enum! {
    pub enum PointerButton {
        Left = "left",
        Right = "right",
        Middle = "middle",
    }
}

string_enum! {
    pub enum PointerAction {
        Click = "click",
        Double = "double",
        Down = "down",
        Up = "up",
    }
}

string_enum! {
    pub enum KeyModifier {
        Ctrl = "ctrl",
        Alt = "alt",
        Shift = "shift",
        Meta = "meta",
    }
}

string_enum! {
    /// Keys a remote can press by name. `REMOTE_KEYS` in TypeScript is `RemoteKey::ALL` here.
    pub enum RemoteKey {
        Enter = "Enter",
        Escape = "Escape",
        Backspace = "Backspace",
        Tab = "Tab",
        Space = "Space",
        Delete = "Delete",
        ArrowUp = "ArrowUp",
        ArrowDown = "ArrowDown",
        ArrowLeft = "ArrowLeft",
        ArrowRight = "ArrowRight",
        Home = "Home",
        End = "End",
        PageUp = "PageUp",
        PageDown = "PageDown",
        MediaPlayPause = "MediaPlayPause",
        MediaNextTrack = "MediaNextTrack",
        MediaPreviousTrack = "MediaPreviousTrack",
        VolumeUp = "VolumeUp",
        VolumeDown = "VolumeDown",
        VolumeMute = "VolumeMute",
        F5 = "F5",
        F11 = "F11",
    }
}

string_enum! {
    /// Who issued a command. Remotes are restricted, see [`CommandType::refusal_for_remote`].
    pub enum CommandOrigin {
        Panel = "panel",
        Settings = "settings",
        Remote = "remote",
        Tray = "tray",
        Internal = "internal",
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandResult {
    pub ok: bool,
    /// Plain-language reason when `ok` is false.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<ErrorCode>,
}

impl CommandResult {
    pub const OK: Self = Self {
        ok: true,
        error: None,
        error_code: None,
    };

    pub fn failed(code: ErrorCode, error: impl Into<String>) -> Self {
        Self {
            ok: false,
            error: Some(error.into()),
            error_code: Some(code),
        }
    }
}

impl From<FarscreenError> for CommandResult {
    fn from(error: FarscreenError) -> Self {
        Self::failed(error.code, error.message)
    }
}

/// Commands a phone may send. Everything else is refused.
pub const REMOTE_ALLOWED: &[CommandType] = &[
    CommandType::SourceSelect,
    CommandType::SourcesRefresh,
    CommandType::ReceiverConnect,
    CommandType::ReceiverDisconnect,
    CommandType::ReceiverSetVolume,
    CommandType::ReceiverSetMuted,
    CommandType::DiscoveryRescan,
    CommandType::SessionPause,
    CommandType::SessionResume,
    CommandType::SessionsStopAll,
    CommandType::MediaRemove,
    CommandType::MediaClear,
    CommandType::MediaMove,
    CommandType::MediaPlay,
    CommandType::MediaPause,
    CommandType::MediaResume,
    CommandType::MediaStop,
    CommandType::MediaSeek,
    CommandType::MediaNext,
    CommandType::MediaPrevious,
    CommandType::MediaSetRepeat,
    CommandType::MediaSetShuffle,
    CommandType::MediaSetSubtitle,
    CommandType::InputPointerMove,
    CommandType::InputPointerButton,
    CommandType::InputScroll,
    CommandType::InputText,
    CommandType::InputKey,
];

pub(crate) const NOT_FROM_REMOTE: &str = "This action is not available from a remote.";
pub(crate) const NOT_UNDERSTOOD: &str = "The request was not understood.";

impl CommandType {
    /// Moving the pointer and typing: these also need `Settings::remote_input_enabled`.
    pub const fn is_input(self) -> bool {
        matches!(
            self,
            Self::InputPointerMove
                | Self::InputPointerButton
                | Self::InputScroll
                | Self::InputText
                | Self::InputKey
        )
    }

    pub fn allowed_for_remote(self) -> bool {
        REMOTE_ALLOWED.contains(&self)
    }

    /// The answer to a phone that may not do this with the current settings. `None`: it may.
    pub fn refusal_for_remote(self, settings: &Settings) -> Option<CommandResult> {
        if !settings.remote_enabled || !self.allowed_for_remote() {
            return Some(CommandResult::failed(ErrorCode::Invalid, NOT_FROM_REMOTE));
        }
        (self.is_input() && !settings.remote_input_enabled).then(|| {
            CommandResult::failed(
                ErrorCode::Invalid,
                "Remote input is switched off in Farscreen settings.",
            )
        })
    }
}

impl fmt::Debug for Command {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Ok(mut json) = serde_json::to_value(self) else {
            return write!(f, "Command({})", self.command_type());
        };
        // `input.text` and `receiver.submitAuth`.
        for secret in ["text", "secret"] {
            if let Some(value) = json.get_mut(secret) {
                *value = "***".into();
            }
        }
        write!(f, "Command({json})")
    }
}

impl Command {
    /// Reads a command sent by one of the app's own windows. The error is the answer to it.
    pub fn from_window(command: Value) -> Result<Self, CommandResult> {
        let Some(name) = command.get("type").and_then(Value::as_str) else {
            return Err(CommandResult::failed(
                ErrorCode::Invalid,
                "Malformed command.",
            ));
        };
        if name.parse::<CommandType>().is_err() {
            let error = format!("Nothing handles \"{name}\".");
            return Err(CommandResult::failed(ErrorCode::Internal, error));
        }
        serde_json::from_value(command)
            .map_err(|_| CommandResult::failed(ErrorCode::Invalid, NOT_UNDERSTOOD))
    }

    pub const fn command_type(&self) -> CommandType {
        match self {
            Self::SourceSelect { .. } => CommandType::SourceSelect,
            Self::SourcesRefresh => CommandType::SourcesRefresh,
            Self::ReceiverConnect { .. } => CommandType::ReceiverConnect,
            Self::ReceiverDisconnect { .. } => CommandType::ReceiverDisconnect,
            Self::ReceiverSetVolume { .. } => CommandType::ReceiverSetVolume,
            Self::ReceiverSetMuted { .. } => CommandType::ReceiverSetMuted,
            Self::ReceiverAddByAddress { .. } => CommandType::ReceiverAddByAddress,
            Self::ReceiverForget { .. } => CommandType::ReceiverForget,
            Self::ReceiverSubmitAuth { .. } => CommandType::ReceiverSubmitAuth,
            Self::ReceiverCancelAuth { .. } => CommandType::ReceiverCancelAuth,
            Self::DiscoveryRescan => CommandType::DiscoveryRescan,
            Self::SessionPause { .. } => CommandType::SessionPause,
            Self::SessionResume { .. } => CommandType::SessionResume,
            Self::SessionsStopAll => CommandType::SessionsStopAll,
            Self::MediaAdd { .. } => CommandType::MediaAdd,
            Self::MediaBrowse => CommandType::MediaBrowse,
            Self::MediaRemove { .. } => CommandType::MediaRemove,
            Self::MediaClear => CommandType::MediaClear,
            Self::MediaMove { .. } => CommandType::MediaMove,
            Self::MediaPlay { .. } => CommandType::MediaPlay,
            Self::MediaPause => CommandType::MediaPause,
            Self::MediaResume => CommandType::MediaResume,
            Self::MediaStop => CommandType::MediaStop,
            Self::MediaSeek { .. } => CommandType::MediaSeek,
            Self::MediaNext => CommandType::MediaNext,
            Self::MediaPrevious => CommandType::MediaPrevious,
            Self::MediaSetRepeat { .. } => CommandType::MediaSetRepeat,
            Self::MediaSetShuffle { .. } => CommandType::MediaSetShuffle,
            Self::MediaSetSubtitle { .. } => CommandType::MediaSetSubtitle,
            Self::SettingsUpdate { .. } => CommandType::SettingsUpdate,
            Self::SettingsReset => CommandType::SettingsReset,
            Self::NoticeDismiss { .. } => CommandType::NoticeDismiss,
            Self::AppOpenSettings { .. } => CommandType::AppOpenSettings,
            Self::AppOpenReceiverPage => CommandType::AppOpenReceiverPage,
            Self::AppOpenSystemCast => CommandType::AppOpenSystemCast,
            Self::AppOpenExternal { .. } => CommandType::AppOpenExternal,
            Self::AppHidePanel => CommandType::AppHidePanel,
            Self::AppSetPanelPinned { .. } => CommandType::AppSetPanelPinned,
            Self::AppQuit => CommandType::AppQuit,
            Self::AppCheckForUpdates => CommandType::AppCheckForUpdates,
            Self::AppInstallUpdate => CommandType::AppInstallUpdate,
            Self::VirtualDisplayEnable => CommandType::VirtualDisplayEnable,
            Self::VirtualDisplayDisable => CommandType::VirtualDisplayDisable,
            Self::VirtualDisplayRefresh => CommandType::VirtualDisplayRefresh,
            Self::RemoteResetPairing => CommandType::RemoteResetPairing,
            Self::RemoteSetCodeEntryOpen { .. } => CommandType::RemoteSetCodeEntryOpen,
            Self::InputPointerMove { .. } => CommandType::InputPointerMove,
            Self::InputPointerButton { .. } => CommandType::InputPointerButton,
            Self::InputScroll { .. } => CommandType::InputScroll,
            Self::InputText { .. } => CommandType::InputText,
            Self::InputKey { .. } => CommandType::InputKey,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_shows_the_command_but_nothing_typed() {
        let text = format!(
            "{:?} {:?} {:?}",
            Command::InputText {
                text: "hunter2".into()
            },
            Command::ReceiverSubmitAuth {
                receiver_id: "cast:tv".into(),
                secret: "hunter2".into()
            },
            Command::MediaSeek { position_sec: 3.0 },
        );
        assert_eq!(
            text,
            r#"Command({"text":"***","type":"input.text"}) "#.to_owned()
                + r#"Command({"receiverId":"cast:tv","secret":"***","type":"receiver.submitAuth"}) "#
                + r#"Command({"positionSec":3,"type":"media.seek"})"#
        );
    }
}
