//! Compares this crate with the TypeScript it mirrors, through fixtures that `scripts/golden.mjs`
//! makes from the TypeScript types and code. `serde_json` tells 1 from 1.0, so equal values also
//! mean equally written numbers.

use farscreen_model::validate::{self, Hello, MessageError};
use farscreen_model::*;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
use std::fmt::Debug;
use std::path::Path;

/// Reads a fixture. «c*count» stands for a run of one character.
fn golden(name: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(name);
    let text = std::fs::read_to_string(path).unwrap();
    let mut parts = text.split('«');
    let mut full = parts.next().unwrap().to_owned();
    for part in parts {
        let (run, rest) = part.split_once('»').unwrap();
        let (character, count) = run.rsplit_once('*').unwrap();
        full += &character.repeat(count.parse().unwrap());
        full += rest;
    }
    serde_json::from_str(&full).unwrap()
}

fn object(value: &Value) -> &Map<String, Value> {
    value.as_object().unwrap()
}

fn array(value: &Value) -> &[Value] {
    value.as_array().unwrap()
}

fn json_of(value: impl Serialize) -> Value {
    serde_json::to_value(value).unwrap()
}

fn read<T: DeserializeOwned>(value: &Value) -> T {
    serde_json::from_value(value.clone()).unwrap_or_else(|e| panic!("{e}: {value}"))
}

/// Calls `check` with `in` and `out` of every row of a table.
fn table(rows: &Value, check: impl Fn(&Value, &Value)) {
    assert!(!array(rows).is_empty());
    for row in array(rows) {
        check(&row["in"], &row["out"]);
    }
}

// ---- up to date, and nothing missing ----------------------------------------------------------------

/// The other tests only see the fixtures, so they would not notice a change in TypeScript.
#[test]
fn fixtures_match_the_typescript_sources() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let stale: Vec<_> = object(&golden("sources.json"))
        .iter()
        .filter(|(path, hash)| {
            let text = std::fs::read_to_string(root.join(path)).unwrap_or_default();
            let fnv = text
                .replace("\r\n", "\n")
                .bytes()
                .fold(0xcbf2_9ce4_8422_2325, |h: u64, byte| {
                    (h ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3)
                });
            format!("{fnv:016x}") != hash.as_str().unwrap()
        })
        .map(|(path, _)| path.clone())
        .collect();
    assert!(
        stale.is_empty(),
        "{stale:?} changed: run `node scripts/golden.mjs` in rust/crates/model"
    );
}

/// Every union of string literals: commands, settings keys, error codes and so on.
#[test]
fn string_unions_have_the_same_values() {
    let names = golden("names.json");
    for (name, values) in object(&names["strings"]) {
        macro_rules! values {
            ($($ts:literal: $Type:ty),+ $(,)?) => {
                match name.as_str() {
                    $($ts => <$Type>::ALL.iter().map(|v| v.as_str()).collect::<BTreeSet<_>>(),)+
                    _ => panic!("{name} of src/shared does not exist in Rust"),
                }
            };
        }
        let rust = values! {
            "BluetoothState": BluetoothState,
            "CommandOrigin": CommandOrigin,
            "CommandType": CommandType,
            "DiscoverySource": DiscoverySource,
            "FarscreenErrorCode": ErrorCode,
            "LatencyClass": LatencyClass,
            "MediaKind": MediaKind,
            "NoticeLevel": NoticeLevel,
            "PlaybackState": PlaybackState,
            "PortalSource": PortalSource,
            "QualityPreset": QualityPreset,
            "ReceiverAuth": ReceiverAuth,
            "ReceiverFamily": ReceiverFamily,
            "ReceiverKind": ReceiverKind,
            "RemoteKey": RemoteKey,
            "RepeatMode": RepeatMode,
            "SessionState": SessionState,
            "SettingsKey": SettingsKey,
            "TransportKind": TransportKind,
            "UpdateStatus": UpdateStatus,
            "WindowKind": WindowKind,
        };
        let typescript: BTreeSet<_> = array(values).iter().map(|v| v.as_str().unwrap()).collect();
        let missing: Vec<_> = typescript.difference(&rust).collect();
        let extra: Vec<_> = rust.difference(&typescript).collect();
        assert!(
            missing.is_empty() && extra.is_empty(),
            "{name}: Rust lacks {missing:?} and has {extra:?} too many"
        );
    }
}

/// Every variant of commands, web messages and the other tagged unions, by its tag alone.
#[test]
fn tagged_unions_have_the_same_variants() {
    let names = golden("names.json");
    for (name, union) in object(&names["tags"]) {
        let tag = union["tag"].as_str().unwrap();
        for value in array(&union["values"]) {
            let bare = json!({ tag: value });
            macro_rules! error {
                ($($Type:ident),+ $(,)?) => {
                    match name.as_str() {
                        $(stringify!($Type) => serde_json::from_value::<$Type>(bare).err(),)+
                        _ => panic!("{name} of src/shared does not exist in Rust"),
                    }
                };
            }
            let error = error!(
                Command,
                ReceiverToServer,
                RemoteToServer,
                RtcSignal,
                ServerToReceiver,
                ServerToRemote,
                SourceSpec,
                UiSignal,
            );
            // Variants with fields complain about those instead.
            let unknown = error.filter(|e| e.to_string().contains("unknown variant"));
            assert!(unknown.is_none(), "{name} {value} does not exist in Rust");
        }
    }
}

// ---- the same JSON in both directions ---------------------------------------------------------------

/// TypeScript ignores fields it does not know. These hold free-form data instead.
const FREE_FORM: [&str; 2] = ["meta", "patch"];

fn with_unknown_fields(value: &Value) -> Value {
    match value {
        Value::Array(items) => items.iter().map(with_unknown_fields).collect(),
        Value::Object(fields) => {
            let mut fields: Map<_, _> = fields
                .iter()
                .map(|(key, value)| match FREE_FORM.contains(&key.as_str()) {
                    true => (key.clone(), value.clone()),
                    false => (key.clone(), with_unknown_fields(value)),
                })
                .collect();
            fields.insert("addedLater".into(), json!({ "type": [1.5, null] }));
            Value::Object(fields)
        }
        other => other.clone(),
    }
}

fn round_trip<T: Serialize + DeserializeOwned + PartialEq + Debug>(sample: &Value) {
    let parsed: T = read(sample);
    assert_eq!(&json_of(&parsed), sample);
    // As text, which is what travels, and where map keys and numbers take another path.
    let text = serde_json::to_string(&parsed).unwrap();
    assert_eq!(
        &serde_json::from_str::<Value>(&text).unwrap(),
        sample,
        "{text}"
    );
    assert_eq!(serde_json::from_str::<T>(&text).unwrap(), parsed);
    assert_eq!(read::<T>(&with_unknown_fields(sample)), parsed);
}

#[test]
fn every_type_reads_and_writes_the_same_json() {
    for (name, samples) in object(&golden("samples.json")) {
        assert!(!array(samples).is_empty(), "{name}");
        for sample in array(samples) {
            macro_rules! round_trip {
                ($($Type:ident),+ $(,)?) => {
                    match name.as_str() {
                        $(stringify!($Type) => round_trip::<$Type>(sample),)+
                        _ => panic!("{name} of src/shared does not exist in Rust"),
                    }
                };
            }
            round_trip!(
                AppState,
                AudioTrackInfo,
                AuthPrompt,
                CaptureSource,
                Command,
                CommandResult,
                MediaItem,
                MediaQueueState,
                Notice,
                PlaybackStatus,
                QualityTarget,
                Receiver,
                ReceiverCapabilities,
                ReceiverPageCaps,
                ReceiverToServer,
                RemoteState,
                RemoteToServer,
                RtcSignal,
                ServerInfo,
                ServerToReceiver,
                ServerToRemote,
                Session,
                SessionStats,
                Settings,
                SourceSpec,
                SubtitleTrack,
                ToolsInfo,
                UiSignal,
                UpdateInfo,
                VirtualDisplayInfo,
                WebSubtitle,
            );
            if name == "Command" {
                let command: Command = read(sample);
                assert_eq!(command.command_type().as_str(), sample["type"]);
                assert_eq!(Command::from_window(sample.clone()), Ok(command));
            }
        }
    }
}

#[test]
fn constants_are_the_same() {
    for (name, expected) in object(&golden("pure.json")["constants"]) {
        let actual = match name.as_str() {
            "APP_NAME" => json_of(APP_NAME),
            "BYE_DUPLICATE" => json_of(BYE_DUPLICATE),
            "BYE_RELOAD" => json_of(BYE_RELOAD),
            "BYE_SHUTDOWN" => json_of(BYE_SHUTDOWN),
            "DEFAULT_SETTINGS" => json_of(Settings::default()),
            "IDLE_PLAYBACK" => json_of(PlaybackStatus::IDLE),
            "KEPT_ON_RESET" => json_of(KEPT_ON_RESET),
            "MAX_DEVICE_NAME" => json_of(MAX_DEVICE_NAME),
            "QUALITY_TARGETS" => QualityPreset::ALL
                .iter()
                .filter(|preset| **preset != QualityPreset::Auto)
                .map(|preset| (preset.to_string(), json_of(preset.target())))
                .collect(),
            "REMOTE_ALLOWED" => json_of(REMOTE_ALLOWED),
            "REMOTE_KEYS" => json_of(RemoteKey::ALL),
            "WEB_PROTOCOL_VERSION" => json_of(WEB_PROTOCOL_VERSION),
            // Names of Electron channels. The pages of the Rust version have a single one.
            "UI_CHANNELS" => continue,
            _ => panic!("{name} of src/shared does not exist in Rust"),
        };
        assert_eq!(&actual, expected, "{name}");
    }
}

// ---- functions ------------------------------------------------------------------------------------

#[test]
fn pure_functions_give_the_same_results() {
    let pure = golden("pure.json");
    for name in array(&pure["functions"]) {
        match name.as_str().unwrap() {
            // No fixtures: an error is not JSON.
            "FarscreenError" | "errorCode" | "errorMessage" => {}
            "isInputCommand" => table(&pure["isInputCommand"], |input, out| {
                assert_eq!(read::<CommandType>(input).is_input(), *out, "{input}");
            }),
            "portalSource" => table(&pure["portalSource"], |input, out| {
                let source: Option<SourceSpec> = read(input);
                let portal = source.as_ref().and_then(SourceSpec::portal);
                assert_eq!(&json_of(portal), out, "{input}");
            }),
            "resolveQuality" => table(&pure["resolveQuality"], |input, out| {
                let resolved = resolve_quality(
                    read(&input["quality"]),
                    read(&input["maxHeight"]),
                    read(&input["frameRate"]),
                );
                assert_eq!(&json_of(resolved), out, "{input}");
            }),
            "sameSource" => table(&pure["sameSource"], |input, out| {
                let (a, b): (Option<SourceSpec>, Option<SourceSpec>) = read(input);
                assert_eq!(same_source(a.as_ref(), b.as_ref()), *out, "{input}");
            }),
            name => panic!("{name} of src/shared does not exist in Rust"),
        }
    }
    table(&pure["isSourceId"], |input, out| {
        let valid = input.as_str().is_some_and(validate::is_source_id);
        assert_eq!(valid, *out, "{input}");
    });
    table(&pure["cleanName"], |input, out| {
        let name = validate::clean_name(input.as_str().unwrap(), "Fallback");
        assert_eq!(name, *out, "{input}");
    });
    table(&pure["validSource"], |input, out| {
        assert_eq!(&json_of(validate::saved_source(input)), out, "{input}");
    });
}

#[test]
fn errors_keep_code_message_and_cause() {
    let error = FarscreenError::new(ErrorCode::Busy, "The TV is in use.")
        .with_source(std::io::Error::other("refused"));
    assert_eq!(error_code(&error), ErrorCode::Busy);
    assert_eq!(error_code(&std::io::Error::other("x")), ErrorCode::Internal);
    assert_eq!(error.to_string(), "The TV is in use.");
    let source = std::error::Error::source(&error).unwrap();
    assert_eq!(source.to_string(), "refused");
    assert_eq!(
        json_of(CommandResult::from(error)),
        json!({ "ok": false, "error": "The TV is in use.", "errorCode": "busy" })
    );
    assert_eq!(json_of(CommandResult::OK), json!({ "ok": true }));
}

// ---- settings -------------------------------------------------------------------------------------

#[test]
fn settings_are_normalised_the_same_way() {
    let fixture = golden("settings.json");
    let defaults = Settings::default();
    let other: Settings = read(&fixture["other"]);
    assert_eq!(Settings::normalise(&fixture["other"]), other);
    assert_eq!(Settings::normalise(&json_of(&defaults)), defaults);
    assert_eq!(json_of(other.reset()), fixture["reset"]);

    table(&fixture["isValidShortcut"], |input, out| {
        let valid = is_valid_shortcut(input.as_str().unwrap());
        assert_eq!(valid, *out, "{input}");
    });
    for row in array(&fixture["changedKeys"]) {
        let keys = read::<Settings>(&row["a"]).changed_keys(&read(&row["b"]));
        assert_eq!(json_of(keys), row["out"]);
    }

    /// The settings of `after` that differ. The fixture leaves out what would be empty.
    fn changes(before: &Settings, after: &Settings) -> Value {
        let all = json_of(after);
        let changed = before.changed_keys(after).into_iter();
        let changed: Map<_, _> = changed
            .map(|key| (key.to_string(), all[key.as_str()].clone()))
            .collect();
        if changed.is_empty() {
            Value::Null
        } else {
            Value::Object(changed)
        }
    }
    for row in array(&fixture["patches"]) {
        let patch: SettingsPatch = read(&row["patch"]);
        assert_eq!(json_of(&patch), row["patch"]);
        let merged = defaults.merged(&patch.0);
        assert_eq!(changes(&defaults, &merged), row["defaults"], "{row}");
        assert_eq!(Settings::normalise(&patch.0), merged);
        assert_eq!(
            changes(&other, &other.merged(&patch.0)),
            row["other"],
            "{row}"
        );
        let rejected = patch.rejected_keys();
        let expected = row.get("rejected").map_or_else(Vec::new, read);
        assert_eq!(rejected, expected, "{row}");
        let refusal = patch
            .check()
            .err()
            .map(|e| json!({ "code": e.code, "message": e.message }));
        assert_eq!(json_of(refusal), row["refusal"], "{row}");
    }
}

#[test]
fn numbers_in_a_settings_file_may_be_written_with_a_fraction() {
    let raw = r#"{"serverPort":4811.0,"frameRate":6e1,"maxHeight":1080.0,"underscanPercent":3}"#;
    let settings = Settings::normalise(&json::parse(raw).unwrap());
    assert_eq!(settings.server_port, 4811);
    assert_eq!(settings.frame_rate, FrameRate::Fps60);
    assert_eq!(settings.max_height, MaxHeight::P1080);
    assert_eq!(settings.underscan_percent, 3.0);
}

#[test]
fn patches_tell_absent_from_null() {
    let command = json!({ "type": "settings.update", "patch": { "quality": null } });
    let Ok(Command::SettingsUpdate { patch }) = Command::from_window(command.clone()) else {
        panic!("refused");
    };
    assert_eq!(patch.rejected_keys(), [SettingsKey::Quality]);
    assert_eq!(json_of(Command::SettingsUpdate { patch }), command);

    let patch = SettingsPatch::default()
        .with(SettingsKey::Quality, QualityPreset::Max)
        .with(SettingsKey::FrameRate, FrameRate::Fps15)
        .with(SettingsKey::SendAudio, false);
    assert_eq!(
        json_of(&patch),
        json!({ "quality": "max", "frameRate": 15, "sendAudio": false })
    );
    assert!(patch.check().is_ok());
}

// ---- messages and commands --------------------------------------------------------------------------

fn check_messages<M: Serialize>(
    rows: &Value,
    parse: impl Fn(&str) -> Result<M, MessageError>,
    replies: &Value,
) {
    assert!(!array(rows).is_empty());
    for row in array(rows) {
        let text = match &row["text"] {
            Value::String(text) => text.clone(),
            _ => row["in"].to_string(),
        };
        match parse(&text) {
            Ok(message) => {
                assert!(row.get("error").is_none(), "accepted: {row}");
                let same = || serde_json::from_str(&text).unwrap();
                let expected = row.get("out").cloned().unwrap_or_else(same);
                assert_eq!(json_of(message), expected);
            }
            Err(error) => {
                assert_eq!(error.reason, row["error"], "{row}");
                assert_eq!(json_of(error.command_id), row["commandId"], "{row}");
                if !replies.is_null() {
                    let reply = error.command_id.map(|_| {
                        let mut reply = replies[error.reason].clone();
                        reply["id"] = row["commandId"].clone();
                        reply
                    });
                    assert_eq!(json_of(error.reply()), json_of(reply), "{row}");
                }
            }
        }
    }
}

#[test]
fn messages_are_validated_the_same_way() {
    let fixture = golden("messages.json");
    let hello = |text: &str| {
        Ok(match validate::parse_hello(text)? {
            Hello::Receiver(hello) => json_of(ReceiverToServer::Hello(hello)),
            Hello::Remote(hello) => json_of(RemoteToServer::Hello(hello)),
        })
    };
    check_messages(&fixture["hello"], hello, &Value::Null);
    check_messages(
        &fixture["receiver"],
        validate::parse_receiver_message,
        &Value::Null,
    );
    check_messages(
        &fixture["remote"],
        validate::parse_remote_message,
        &fixture["replies"],
    );
}

#[test]
fn commands_are_refused_the_same_way() {
    let fixture = golden("bus.json");
    for row in array(&fixture["remote"]) {
        let settings = Settings {
            remote_enabled: read(&row["remoteEnabled"]),
            remote_input_enabled: read(&row["remoteInputEnabled"]),
            ..Settings::default()
        };
        let refusal = read::<CommandType>(&row["type"]).refusal_for_remote(&settings);
        assert_eq!(json_of(refusal), row["out"], "{row}");
    }
    table(&fixture["malformed"], |input, out| {
        let refusal = Command::from_window(input.clone()).unwrap_err();
        assert_eq!(&json_of(refusal), out, "{input}");
    });
    let wrong = json!({ "type": "media.seek", "positionSec": "soon" });
    let refusal = Command::from_window(wrong).unwrap_err();
    assert_eq!(refusal.error_code, Some(ErrorCode::Invalid));
}
