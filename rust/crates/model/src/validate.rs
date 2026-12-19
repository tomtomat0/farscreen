//! Checks everything that arrives from web pages and phones. Messages are rebuilt from checked
//! fields, so unknown properties never reach the rest of the app.
//!
//! The checks run in the order of `src/main/server/validate.ts`, so a message with several
//! faults is refused for the same reason.

use crate::commands::{NOT_FROM_REMOTE, NOT_UNDERSTOOD};
use crate::json::{self, MAX_SAFE_INTEGER};
use crate::{
    Command, CommandResult, CommandType, ErrorCode, ReceiverHello, ReceiverPageCaps, ReceiverRole,
    ReceiverToServer, RemoteHello, RemoteRole, RemoteToServer, RtcSignal, ServerToRemote,
    SourceSpec,
};
use serde_json::{Map, Value};
use std::str::FromStr;

const NOT_ALLOWED: &str = "command not allowed";
const MAX_SECONDS: f64 = 1e7;

/// Why a message was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{reason}")]
pub struct MessageError {
    /// For the log: the field that was wrong.
    pub reason: &'static str,
    /// Set for a malformed command, so that the phone gets an answer.
    pub command_id: Option<u64>,
}

impl MessageError {
    /// What to tell the phone, when it waits for an answer. Only for phones: a receiver page that
    /// sends a command gets none.
    pub fn reply(&self) -> Option<ServerToRemote> {
        let error = if self.reason == NOT_ALLOWED {
            NOT_FROM_REMOTE
        } else {
            NOT_UNDERSTOOD
        };
        self.command_id.map(|id| ServerToRemote::Result {
            id,
            result: CommandResult::failed(ErrorCode::Invalid, error),
        })
    }
}

/// The first message of a connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Hello {
    Receiver(ReceiverHello),
    Remote(RemoteHello),
}

/// First message of a connection: must be a greeting and decides the role.
pub fn parse_hello(text: &str) -> Result<Hello, MessageError> {
    guard(text, |o| {
        if tag(o) != Some("hello") {
            return Err("expected hello");
        }
        match o.get("role").and_then(Value::as_str) {
            Some("receiver") => receiver_hello(o).map(Hello::Receiver),
            Some("remote") => remote_hello(o).map(Hello::Remote),
            _ => Err("role"),
        }
    })
}

/// Any later message of a receiver page.
pub fn parse_receiver_message(text: &str) -> Result<ReceiverToServer, MessageError> {
    guard(text, receiver_message)
}

/// Any later message of a phone.
pub fn parse_remote_message(text: &str) -> Result<RemoteToServer, MessageError> {
    guard(text, remote_message)
}

/// Name typed on another device: one line, no control or text-direction characters.
pub fn clean_name(name: &str, fallback: &str) -> String {
    let unwanted = |c| {
        json::is_space(c)
            || matches!(c,
                '\0'..='\u{1f}' | '\u{7f}'..='\u{9f}' | '\u{200b}' | '\u{200e}' | '\u{200f}'
                | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{2069}')
    };
    let line = json::runs_to_space(name, unwanted);
    let short: String = json::trim(&line).chars().take(48).collect();
    match json::trim(&short) {
        "" => fallback.to_owned(),
        name => name.to_owned(),
    }
}

/// `screen:` or `window:` and up to 80 harmless characters.
pub fn is_source_id(id: &str) -> bool {
    let rest = id
        .strip_prefix("screen:")
        .or_else(|| id.strip_prefix("window:"));
    rest.is_some_and(|rest| {
        (1..=80).contains(&rest.len()) && rest.bytes().all(|b| is_word(b) || b":-".contains(&b))
    })
}

/// The more lenient check for a source that was saved, or comes from one of the app's windows.
pub fn saved_source(source: &Value) -> Option<SourceSpec> {
    let text = |key| source.get(key).and_then(Value::as_str);
    let id = |prefix| {
        text("sourceId")
            .filter(|id| id.starts_with(prefix) && json::length(id) <= 200)
            .map(str::to_owned)
    };
    match text("kind")? {
        "audio" => Some(SourceSpec::Audio),
        "media" => Some(SourceSpec::Media),
        "display" => Some(SourceSpec::Display {
            source_id: id("screen:")?,
            display_id: display_id(source.get("displayId")),
        }),
        "window" => Some(SourceSpec::Window {
            source_id: id("window:")?,
        }),
        _ => None,
    }
}

// ---- single values --------------------------------------------------------------------------------

type Fields = Map<String, Value>;
/// The error names the field.
type Checked<T> = Result<T, &'static str>;
/// `None` is a field that is not there, unlike a null.
type Field<'a> = Option<&'a Value>;

fn guard<T>(text: &str, read: impl FnOnce(&Fields) -> Checked<T>) -> Result<T, MessageError> {
    let refuse = |reason, command_id| MessageError { reason, command_id };
    let message = json::parse(text).map_err(|_| refuse("not JSON", None))?;
    let fields = object(Some(&message), "message").map_err(|reason| refuse(reason, None))?;
    read(fields).map_err(|reason| {
        let id = integer(fields.get("id"), "id", MAX_SAFE_INTEGER).ok();
        refuse(reason, id.filter(|_| tag(fields) == Some("command")))
    })
}

fn tag(fields: &Fields) -> Option<&str> {
    fields.get("t")?.as_str()
}

fn object<'a>(value: Field<'a>, what: &'static str) -> Checked<&'a Fields> {
    value.and_then(Value::as_object).ok_or(what)
}

fn string<'a>(value: Field<'a>, what: &'static str, max: usize) -> Checked<&'a str> {
    value
        .and_then(Value::as_str)
        .filter(|s| json::length(s) <= max)
        .ok_or(what)
}

fn boolean(value: Field, what: &'static str) -> Checked<bool> {
    value.and_then(Value::as_bool).ok_or(what)
}

fn number(value: Field, what: &'static str, min: f64, max: f64) -> Checked<f64> {
    value
        .and_then(Value::as_f64)
        .filter(|n| (min..=max).contains(n))
        .ok_or(what)
}

/// From 0 to `max`. JavaScript does not tell 3 from 3.0, so neither may this.
fn integer(value: Field, what: &'static str, max: u64) -> Checked<u64> {
    number(value, what, 0.0, max as f64)
        .ok()
        .filter(|n| n.fract() == 0.0)
        .map(|n| n as u64)
        .ok_or(what)
}

fn one_of<T: FromStr>(value: Field, what: &'static str) -> Checked<T> {
    value
        .and_then(Value::as_str)
        .and_then(|s| s.parse().ok())
        .ok_or(what)
}

fn list<T>(
    value: Field,
    what: &'static str,
    max: usize,
    item: impl Fn(Field) -> Checked<T>,
) -> Checked<Vec<T>> {
    let values = value.and_then(Value::as_array).filter(|v| v.len() <= max);
    values.ok_or(what)?.iter().map(|v| item(Some(v))).collect()
}

/// Ids are opaque but must be short and printable.
fn id(value: Field, what: &'static str) -> Checked<String> {
    let id = string(value, what, 200)?;
    if id.is_empty() || id.contains(|c: char| c.is_ascii_control()) {
        return Err(what);
    }
    Ok(id.to_owned())
}

/// `None` for a null and for a field that is not there.
fn present(value: Field) -> Field {
    value.filter(|v| !v.is_null())
}

/// `\w`
fn is_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn source_id(value: Field) -> Checked<String> {
    value
        .and_then(Value::as_str)
        .filter(|id| is_source_id(id))
        .map(str::to_owned)
        .ok_or("sourceId")
}

/// Only a hint: a strange one is dropped rather than refused.
fn display_id(value: Field) -> Option<String> {
    let id = value?.as_str()?;
    let usable =
        (1..=64).contains(&id.len()) && id.bytes().all(|b| is_word(b) || b".:-".contains(&b));
    usable.then(|| id.to_owned())
}

fn source(value: Field) -> Checked<SourceSpec> {
    let o = object(value, "source")?;
    match o.get("kind").and_then(Value::as_str) {
        Some("display") => Ok(SourceSpec::Display {
            source_id: source_id(o.get("sourceId"))?,
            display_id: display_id(o.get("displayId")),
        }),
        Some("window") => Ok(SourceSpec::Window {
            source_id: source_id(o.get("sourceId"))?,
        }),
        Some("audio") => Ok(SourceSpec::Audio),
        Some("media") => Ok(SourceSpec::Media),
        _ => Err("source.kind"),
    }
}

// ---- receiver page --------------------------------------------------------------------------------

fn signal(value: Field) -> Checked<RtcSignal> {
    let o = object(value, "signal")?;
    let sdp = || string(o.get("sdp"), "sdp", 200_000).map(str::to_owned);
    match o.get("type").and_then(Value::as_str) {
        Some("offer") => Ok(RtcSignal::Offer { sdp: sdp()? }),
        Some("answer") => Ok(RtcSignal::Answer { sdp: sdp()? }),
        Some("end-of-candidates") => Ok(RtcSignal::EndOfCandidates),
        Some("candidate") => Ok(RtcSignal::Candidate {
            candidate: string(o.get("candidate"), "candidate", 2048)?.to_owned(),
            sdp_mid: present(o.get("sdpMid"))
                .map(|v| string(Some(v), "sdpMid", 64).map(str::to_owned))
                .transpose()?,
            sdp_m_line_index: present(o.get("sdpMLineIndex"))
                .map(|v| integer(Some(v), "sdpMLineIndex", 64).map(|n| n as u16))
                .transpose()?,
        }),
        _ => Err("signal.type"),
    }
}

fn version(o: &Fields) -> Checked<u32> {
    integer(o.get("v"), "v", 1_000_000).map(|v| v as u32)
}

fn name(o: &Fields, fallback: &str) -> Checked<String> {
    Ok(clean_name(string(o.get("name"), "name", 400)?, fallback))
}

fn receiver_hello(o: &Fields) -> Checked<ReceiverHello> {
    let caps = object(o.get("caps"), "caps")?;
    let device_id = string(o.get("deviceId"), "deviceId", 64)?;
    if device_id.len() < 16 || !device_id.bytes().all(|b| is_word(b) || b == b'-') {
        return Err("deviceId");
    }
    let pixels = |key| number(caps.get(key), key, 0.0, 32768.0).map(|n| json::round(n) as u32);
    Ok(ReceiverHello {
        role: ReceiverRole::Receiver,
        v: version(o)?,
        device_id: device_id.to_owned(),
        name: name(o, "Web browser")?,
        user_agent: json::cut(string(o.get("userAgent"), "userAgent", 4000)?, 400).to_owned(),
        caps: ReceiverPageCaps {
            webrtc: boolean(caps.get("webrtc"), "webrtc")?,
            mse: boolean(caps.get("mse"), "mse")?,
            rtc_video_codecs: list(caps.get("rtcVideoCodecs"), "rtcVideoCodecs", 64, |v| {
                string(v, "codec", 120).map(str::to_lowercase)
            })?,
            playable: list(caps.get("playable"), "playable", 64, |v| {
                string(v, "playable", 120).map(str::to_owned)
            })?,
            screen_width: pixels("screenWidth")?,
            screen_height: pixels("screenHeight")?,
        },
    })
}

fn receiver_message(o: &Fields) -> Checked<ReceiverToServer> {
    let session_id = || id(o.get("sessionId"), "sessionId");
    Ok(match tag(o) {
        Some("hello") => return Err("second hello"),
        Some("rename") => ReceiverToServer::Rename {
            name: name(o, "Web browser")?,
        },
        Some("rtc.signal") => ReceiverToServer::RtcSignal {
            session_id: session_id()?,
            signal: signal(o.get("signal"))?,
        },
        Some("rtc.state") => ReceiverToServer::RtcState {
            session_id: session_id()?,
            state: one_of(o.get("state"), "state")?,
        },
        Some("media.state") => ReceiverToServer::MediaState {
            session_id: session_id()?,
            state: one_of(o.get("state"), "state")?,
            position_sec: number(o.get("positionSec"), "positionSec", 0.0, MAX_SECONDS)?,
            duration_sec: present(o.get("durationSec"))
                .map(|v| number(Some(v), "durationSec", 0.0, MAX_SECONDS))
                .transpose()?,
            error: o
                .get("error")
                .map(|v| string(Some(v), "error", 1000).map(clean_text))
                .transpose()?,
        },
        Some("volume") => ReceiverToServer::Volume {
            level: number(o.get("level"), "level", 0.0, 1.0)?,
            muted: boolean(o.get("muted"), "muted")?,
        },
        Some("leave") => ReceiverToServer::Leave {
            session_id: session_id()?,
        },
        Some("pong") => ReceiverToServer::Pong,
        _ => return Err("t"),
    })
}

fn clean_text(text: &str) -> String {
    json::cut(&json::runs_to_space(text, |c| c.is_ascii_control()), 300).to_owned()
}

// ---- remote page ----------------------------------------------------------------------------------

fn remote_hello(o: &Fields) -> Checked<RemoteHello> {
    let dashes_and_spaces = |c| c == '-' || json::is_space(c);
    Ok(RemoteHello {
        role: RemoteRole::Remote,
        v: version(o)?,
        name: name(o, "Phone")?,
        key: present(o.get("key"))
            .map(|v| string(Some(v), "key", 200).map(str::to_owned))
            .transpose()?,
        code: present(o.get("code"))
            .map(|v| string(Some(v), "code", 32).map(|s| s.replace(dashes_and_spaces, "")))
            .transpose()?,
    })
}

fn remote_message(o: &Fields) -> Checked<RemoteToServer> {
    Ok(match tag(o) {
        Some("hello") => return Err("second hello"),
        Some("command") => RemoteToServer::Command {
            id: integer(o.get("id"), "id", MAX_SAFE_INTEGER)?,
            command: command(o.get("command"))?,
        },
        Some("previews") => {
            let mut source_ids = Vec::new();
            for id in list(o.get("sourceIds"), "sourceIds", 12, source_id)? {
                if !source_ids.contains(&id) {
                    source_ids.push(id);
                }
            }
            RemoteToServer::Previews { source_ids }
        }
        Some("pong") => RemoteToServer::Pong,
        _ => return Err("t"),
    })
}

/// Checks type and arguments of a command sent by a phone.
fn command(value: Field) -> Checked<Command> {
    let o = object(value, "command")?;
    let command_type = string(o.get("type"), "command.type", 64)?
        .parse::<CommandType>()
        .ok()
        .filter(|t| t.allowed_for_remote())
        .ok_or(NOT_ALLOWED)?;
    let receiver_id = || id(o.get("receiverId"), "receiverId");
    let item_id = || id(o.get("itemId"), "itemId");
    let distance = |key| number(o.get(key), key, -5000.0, 5000.0);
    Ok(match command_type {
        CommandType::SourceSelect => Command::SourceSelect {
            source: source(o.get("source"))?,
        },
        CommandType::SourcesRefresh => Command::SourcesRefresh,
        CommandType::ReceiverConnect => Command::ReceiverConnect {
            receiver_id: receiver_id()?,
            source: o.get("source").map(|v| source(Some(v))).transpose()?,
        },
        CommandType::ReceiverDisconnect => Command::ReceiverDisconnect {
            receiver_id: receiver_id()?,
        },
        CommandType::ReceiverSetVolume => Command::ReceiverSetVolume {
            receiver_id: receiver_id()?,
            level: number(o.get("level"), "level", 0.0, 1.0)?,
        },
        CommandType::ReceiverSetMuted => Command::ReceiverSetMuted {
            receiver_id: receiver_id()?,
            muted: boolean(o.get("muted"), "muted")?,
        },
        CommandType::DiscoveryRescan => Command::DiscoveryRescan,
        CommandType::SessionPause => Command::SessionPause {
            receiver_id: receiver_id()?,
        },
        CommandType::SessionResume => Command::SessionResume {
            receiver_id: receiver_id()?,
        },
        CommandType::SessionsStopAll => Command::SessionsStopAll,
        CommandType::MediaRemove => Command::MediaRemove {
            item_id: item_id()?,
        },
        CommandType::MediaClear => Command::MediaClear,
        CommandType::MediaMove => Command::MediaMove {
            item_id: item_id()?,
            to_index: integer(o.get("toIndex"), "toIndex", 1_000_000)? as i64,
        },
        CommandType::MediaPlay => Command::MediaPlay {
            item_id: o.get("itemId").map(|v| id(Some(v), "itemId")).transpose()?,
        },
        CommandType::MediaPause => Command::MediaPause,
        CommandType::MediaResume => Command::MediaResume,
        CommandType::MediaStop => Command::MediaStop,
        CommandType::MediaSeek => Command::MediaSeek {
            position_sec: number(o.get("positionSec"), "positionSec", 0.0, MAX_SECONDS)?,
        },
        CommandType::MediaNext => Command::MediaNext,
        CommandType::MediaPrevious => Command::MediaPrevious,
        CommandType::MediaSetRepeat => Command::MediaSetRepeat {
            repeat: one_of(o.get("repeat"), "repeat")?,
        },
        CommandType::MediaSetShuffle => Command::MediaSetShuffle {
            shuffle: boolean(o.get("shuffle"), "shuffle")?,
        },
        CommandType::MediaSetSubtitle => Command::MediaSetSubtitle {
            // Null switches subtitles off, so leaving it out is a mistake.
            subtitle_id: match o.get("subtitleId") {
                Some(Value::Null) => None,
                value => Some(id(value, "subtitleId")?),
            },
        },
        CommandType::InputPointerMove => Command::InputPointerMove {
            dx: distance("dx")?,
            dy: distance("dy")?,
        },
        CommandType::InputPointerButton => Command::InputPointerButton {
            button: one_of(o.get("button"), "button")?,
            action: one_of(o.get("action"), "action")?,
        },
        CommandType::InputScroll => Command::InputScroll {
            dx: distance("dx")?,
            dy: distance("dy")?,
        },
        CommandType::InputText => Command::InputText {
            text: string(o.get("text"), "text", 2000)?.to_owned(),
        },
        CommandType::InputKey => Command::InputKey {
            key: one_of(o.get("key"), "key")?,
            modifiers: o
                .get("modifiers")
                .map(|v| list(Some(v), "modifiers", 4, |m| one_of(m, "modifier")))
                .transpose()?,
        },
        _ => return Err(NOT_ALLOWED),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// JavaScript cuts through the middle of a character there, which a Rust string cannot hold.
    #[test]
    fn long_text_is_cut_between_characters() {
        let error = format!("a{}", "\u{1f3b5}".repeat(200));
        let message = serde_json::json!({
            "t": "media.state", "sessionId": "s", "state": "error", "positionSec": 0, "error": error,
        });
        let Ok(ReceiverToServer::MediaState {
            error: Some(error), ..
        }) = parse_receiver_message(&message.to_string())
        else {
            panic!("refused");
        };
        assert_eq!(error, format!("a{}", "\u{1f3b5}".repeat(149)));
    }

    #[test]
    fn a_name_cut_in_the_middle_of_an_emoji_is_accepted() {
        assert_eq!(
            parse_receiver_message(r#"{"t":"rename","name":"TV \ud83c"}"#),
            Ok(ReceiverToServer::Rename {
                name: "TV \u{fffd}".into()
            })
        );
    }
}
