//! The settings, their defaults and the checks for values from disk or from a window.

use crate::{ErrorCode, FarscreenError, json};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::str::FromStr;

string_enum! {
    pub enum QualityPreset {
        Auto = "auto",
        DataSaver = "data-saver",
        Balanced = "balanced",
        Sharp = "sharp",
        Max = "max",
    }
}

string_enum! {
    pub enum Theme {
        System = "system",
        Light = "light",
        Dark = "dark",
    }
}

number_enum! {
    /// Target frames per second for live mirroring.
    pub enum FrameRate {
        Fps15 = 15,
        Fps30 = 30,
        Fps60 = 60,
    }
}

number_enum! {
    /// Cap on the height of live video.
    pub enum MaxHeight {
        /// Follow the quality preset.
        Preset = 0,
        P720 = 720,
        P1080 = 1080,
        P1440 = 1440,
        P2160 = 2160,
    }
}

/// One line per setting: key, field, JSON name, type, default, and the function that takes a value
/// from JSON or refuses it. Everything that has to know every setting is made from this list.
macro_rules! settings {
    ($($(#[$meta:meta])* $Key:ident $field:ident $name:literal: $type:ty = $default:expr, $read:expr;)+) => {
        #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
        pub struct Settings {
            $($(#[$meta])* #[serde(rename = $name)] pub $field: $type,)+
        }

        impl Default for Settings {
            fn default() -> Self {
                Self { $($field: $default,)+ }
            }
        }

        string_enum! {
            pub enum SettingsKey { $($Key = $name,)+ }
        }

        impl Settings {
            /// Leaves the setting alone when `value` is of no use.
            fn set(&mut self, key: SettingsKey, value: &Value) {
                match key {
                    $(SettingsKey::$Key => if let Some(value) = $read(value) {
                        self.$field = value;
                    })+
                }
            }

            /// Settings that differ between the two, in the order of [`SettingsKey::ALL`].
            pub fn changed_keys(&self, other: &Self) -> Vec<SettingsKey> {
                let mut keys = Vec::new();
                $(if self.$field != other.$field {
                    keys.push(SettingsKey::$Key);
                })+
                keys
            }
        }

        fn is_usable(key: SettingsKey, value: &Value) -> bool {
            match key {
                $(SettingsKey::$Key => { let usable: Option<$type> = $read(value); usable.is_some() })+
            }
        }
    };
}

settings! {
    /// Name other devices see for this computer.
    DeviceName device_name "deviceName": String = String::new(), device_name;
    Quality quality "quality": QualityPreset = QualityPreset::Auto, literal;
    FrameRate frame_rate "frameRate": FrameRate = FrameRate::Fps30, number_literal;
    MaxHeight max_height "maxHeight": MaxHeight = MaxHeight::Preset, number_literal;
    /// Send computer audio along with a mirrored screen or window.
    SendAudio send_audio "sendAudio": bool = true, Value::as_bool;
    /// Silence the computer's own speakers while audio is being sent.
    MuteLocalAudio mute_local_audio "muteLocalAudio": bool = false, Value::as_bool;
    /// Shrink the picture for TVs that crop the edges, 0 to 10 percent.
    #[serde(serialize_with = "json::number")]
    UnderscanPercent underscan_percent "underscanPercent": f64 = 0.0, underscan;
    /// Prefer the smoothest motion (video, games) over the sharpest text.
    PreferMotion prefer_motion "preferMotion": bool = false, Value::as_bool;
    /// Use ffmpeg (when installed) to convert files a receiver cannot play.
    ConvertUnsupportedMedia convert_unsupported_media "convertUnsupportedMedia": bool = true, Value::as_bool;
    /// Keep 5.1 surround tracks untouched when a receiver can take them.
    SurroundPassthrough surround_passthrough "surroundPassthrough": bool = true, Value::as_bool;
    LaunchAtLogin launch_at_login "launchAtLogin": bool = false, Value::as_bool;
    /// Look for new versions on GitHub and download them in the background. Off until the user turns it on.
    AutoUpdate auto_update "autoUpdate": bool = false, Value::as_bool;
    ShowNotifications show_notifications "showNotifications": bool = true, Value::as_bool;
    KeepAwake keep_awake "keepAwake": bool = true, Value::as_bool;
    /// Allow phones to connect as a remote at all.
    RemoteEnabled remote_enabled "remoteEnabled": bool = true, Value::as_bool;
    /// Allow phones to move the pointer and type on this computer.
    RemoteInputEnabled remote_input_enabled "remoteInputEnabled": bool = false, Value::as_bool;
    /// Fixed HTTP port for the receiver and remote pages. 0 is automatic, starting at 4747.
    ServerPort server_port "serverPort": u16 = 0, server_port;
    EnableCast enable_cast "enableCast": bool = true, Value::as_bool;
    EnableDlna enable_dlna "enableDlna": bool = true, Value::as_bool;
    EnableAirplay enable_airplay "enableAirplay": bool = true, Value::as_bool;
    Theme theme "theme": Theme = Theme::System, literal;
    /// Global shortcut that opens the panel, in Electron's accelerator syntax. Empty: none.
    PanelShortcut panel_shortcut "panelShortcut": String = "CommandOrControl+Shift+F".to_owned(), shortcut;
    /// Global shortcut that stops all sending.
    StopShortcut stop_shortcut "stopShortcut": String = String::new(), shortcut;
}

/// Settings a reset leaves alone: a new port stops all sending and moves the addresses other
/// devices use, switching the remote back on would let paired phones in again, and start at
/// sign-in is an entry of the system rather than a preference.
pub const KEPT_ON_RESET: &[SettingsKey] = &[
    SettingsKey::ServerPort,
    SettingsKey::RemoteEnabled,
    SettingsKey::LaunchAtLogin,
];

impl Settings {
    /// The defaults with every usable value of `raw`, which may be anything found on disk.
    pub fn normalise(raw: &Value) -> Self {
        Self::default().merged(raw)
    }

    /// These settings with every usable value of `patch`. Unknown keys and bad values are ignored.
    pub fn merged(&self, patch: &Value) -> Self {
        let mut next = self.clone();
        for (key, value) in known_keys(patch) {
            next.set(key, value);
        }
        next
    }

    /// The defaults, except for [`KEPT_ON_RESET`].
    pub fn reset(&self) -> Self {
        Self {
            server_port: self.server_port,
            remote_enabled: self.remote_enabled,
            launch_at_login: self.launch_at_login,
            ..Self::default()
        }
    }
}

fn known_keys(patch: &Value) -> impl Iterator<Item = (SettingsKey, &Value)> {
    SettingsKey::ALL
        .iter()
        .filter_map(|&key| Some((key, patch.get(key.as_str())?)))
}

/// `Partial<Settings>` as a window sent it.
///
/// Kept as JSON: a key that is absent differs from one that is null, and a value of the wrong type
/// must still be there to be refused.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SettingsPatch(pub Value);

impl SettingsPatch {
    /// For patches made by the app itself.
    pub fn with(mut self, key: SettingsKey, value: impl Into<Value>) -> Self {
        if !self.0.is_object() {
            self.0 = Value::Object(Default::default());
        }
        self.0[key.as_str()] = value.into();
        self
    }

    /// Keys with a value Farscreen cannot use.
    pub fn rejected_keys(&self) -> Vec<SettingsKey> {
        known_keys(&self.0)
            .filter(|(key, value)| !is_usable(*key, value))
            .map(|(key, _)| key)
            .collect()
    }

    /// A patch with any unusable value is refused as a whole, with a reason for the user.
    pub fn check(&self) -> Result<(), FarscreenError> {
        let rejected = self.rejected_keys();
        let message = if rejected.is_empty() {
            return Ok(());
        } else if rejected.contains(&SettingsKey::PanelShortcut)
            || rejected.contains(&SettingsKey::StopShortcut)
        {
            "Use Ctrl or Alt together with another key for a shortcut."
        } else if rejected.contains(&SettingsKey::ServerPort) {
            "Use a port between 1024 and 65535, or 0 for automatic."
        } else {
            "That setting has a value Farscreen cannot use."
        };
        Err(FarscreenError::new(ErrorCode::Invalid, message))
    }
}

// ---- reading one value ----------------------------------------------------------------------------

/// In characters.
pub const MAX_DEVICE_NAME: usize = 63;

fn literal<T: FromStr>(value: &Value) -> Option<T> {
    value.as_str()?.parse().ok()
}

fn number_literal<T: TryFrom<f64>>(value: &Value) -> Option<T> {
    value.as_f64()?.try_into().ok()
}

fn device_name(value: &Value) -> Option<String> {
    let line = json::runs_to_space(value.as_str()?, |c| c.is_ascii_control());
    let short: String = json::trim(&line).chars().take(MAX_DEVICE_NAME).collect();
    Some(json::trim(&short).to_owned())
}

/// Steps of a tenth, limited to 0 to 10.
fn underscan(value: &Value) -> Option<f64> {
    Some((json::round(value.as_f64()? * 10.0) / 10.0).clamp(0.0, 10.0))
}

fn server_port(value: &Value) -> Option<u16> {
    let port = value.as_f64()?;
    let usable = port == 0.0 || (port.fract() == 0.0 && (1024.0..=65535.0).contains(&port));
    usable.then_some(port as u16)
}

fn shortcut(value: &Value) -> Option<String> {
    let accelerator = json::trim(value.as_str()?);
    (accelerator.is_empty() || is_valid_shortcut(accelerator)).then(|| accelerator.to_owned())
}

/// Whether an accelerator is safe to register system-wide: at least one modifier besides Shift,
/// unless it is a function or media key, so that ordinary typing is never swallowed.
pub fn is_valid_shortcut(accelerator: &str) -> bool {
    let mut parts: Vec<String> = accelerator
        .split('+')
        .map(|part| json::trim(part).to_lowercase())
        .collect();
    let Some(key) = parts.pop() else {
        return false;
    };
    let unique = |(i, part): (usize, &String)| !parts[..i].contains(part);
    if !parts.iter().all(|part| is_modifier(part)) || !parts.iter().enumerate().all(unique) {
        return false;
    }
    let function_key = is_function_key(&key);
    (function_key || is_named_key(&key) || is_number_pad_key(&key) || is_character_key(&key))
        && (function_key || key.starts_with("media") || parts.iter().any(|part| part != "shift"))
}

fn is_modifier(part: &str) -> bool {
    matches!(
        part,
        "command"
            | "cmd"
            | "control"
            | "ctrl"
            | "commandorcontrol"
            | "cmdorctrl"
            | "alt"
            | "option"
            | "altgr"
            | "shift"
            | "super"
            | "meta"
    )
}

fn is_named_key(key: &str) -> bool {
    matches!(
        key,
        "plus"
            | "space"
            | "tab"
            | "backspace"
            | "delete"
            | "insert"
            | "return"
            | "enter"
            | "up"
            | "down"
            | "left"
            | "right"
            | "home"
            | "end"
            | "pageup"
            | "pagedown"
            | "escape"
            | "esc"
            | "volumeup"
            | "volumedown"
            | "volumemute"
            | "medianexttrack"
            | "mediaprevioustrack"
            | "mediastop"
            | "mediaplaypause"
            | "printscreen"
    )
}

/// F1 to F24.
fn is_function_key(key: &str) -> bool {
    key.strip_prefix('f').is_some_and(|number| {
        number.starts_with(|c: char| ('1'..='9').contains(&c))
            && number.parse().is_ok_and(|n: u8| n <= 24)
    })
}

fn is_number_pad_key(key: &str) -> bool {
    key.strip_prefix("num").is_some_and(|rest| {
        matches!(rest, "dec" | "add" | "sub" | "mult" | "div")
            || (rest.len() == 1 && rest.starts_with(|c: char| c.is_ascii_digit()))
    })
}

/// Any printable ASCII character but "+", which separates the parts.
fn is_character_key(key: &str) -> bool {
    key.len() == 1 && key.starts_with(|c: char| c.is_ascii_graphic() && c != '+')
}

// ---- quality --------------------------------------------------------------------------------------

/// Encoder targets of a quality preset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QualityTarget {
    pub max_height: u32,
    /// Video bitrate ceiling at 30 fps.
    pub video_kbps: u32,
    pub audio_kbps: u32,
}

/// [`QualityTarget`] with height cap and frame rate applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedQuality {
    pub max_height: u32,
    pub video_kbps: u32,
    pub audio_kbps: u32,
    pub fps: u32,
}

impl QualityPreset {
    /// `QUALITY_TARGETS` in TypeScript. `Auto` is the same as `Balanced`.
    pub const fn target(self) -> QualityTarget {
        let (max_height, video_kbps, audio_kbps) = match self {
            Self::DataSaver => (720, 1800, 96),
            Self::Auto | Self::Balanced => (1080, 4500, 128),
            Self::Sharp => (1080, 9000, 160),
            Self::Max => (2160, 20000, 192),
        };
        QualityTarget {
            max_height,
            video_kbps,
            audio_kbps,
        }
    }
}

/// Encoder numbers for a preset with the optional height cap and the frame rate.
pub fn resolve_quality(
    quality: QualityPreset,
    max_height: MaxHeight,
    frame_rate: FrameRate,
) -> ResolvedQuality {
    let base = quality.target();
    let height = match max_height {
        MaxHeight::Preset => base.max_height,
        cap => cap.get(),
    };
    // The bitrate grows with the number of pixels, and less than linearly with the frame rate.
    let area_scale = (f64::from(height) / f64::from(base.max_height)).powi(2);
    let fps_scale = match frame_rate {
        FrameRate::Fps15 => 0.7,
        FrameRate::Fps30 => 1.0,
        FrameRate::Fps60 => 1.5,
    };
    let kbps = f64::from(base.video_kbps) * area_scale.min(4.0) * fps_scale;
    ResolvedQuality {
        max_height: height,
        video_kbps: json::round(kbps.clamp(600.0, 40000.0)) as u32,
        audio_kbps: base.audio_kbps,
        fps: frame_rate.get(),
    }
}
