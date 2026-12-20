//! The form of `farscreen.json`, version 1, as `src/main/shell/store.ts` reads and writes it.
//!
//! Anything found on disk is read leniently: parts of the wrong shape are left out, never fatal.
//! Top-level fields this version does not know are kept and written back, so that a field added
//! by a later version survives. Unknown keys inside `settings` are dropped, as Electron does.

use farscreen_core::{PinnedReceiver, StoredCredential};
use farscreen_model::{Receiver, Settings};
use serde::Serialize;
use serde_json::{Map, Value};
use std::collections::BTreeMap;

const VERSION: u32 = 1;
const KNOWN: [&str; 5] = ["version", "settings", "credentials", "pinned", "values"];

/// What was read from the file.
#[derive(Debug, Default)]
pub(crate) struct Contents {
    /// As found, for `Settings::normalise`.
    pub settings: Value,
    /// Receiver id to base64 of the sealed JSON credential.
    pub credentials: BTreeMap<String, String>,
    pub pinned: Vec<PinnedReceiver>,
    pub values: Map<String, Value>,
    pub extra: Map<String, Value>,
}

/// `None` when the text is not a JSON object.
pub(crate) fn parse(text: &[u8]) -> Option<Contents> {
    let Ok(Value::Object(mut all)) = serde_json::from_slice::<Value>(text) else {
        return None;
    };
    let settings = all.remove("settings").unwrap_or(Value::Null);
    let credentials = match all.remove("credentials") {
        Some(Value::Object(map)) => map
            .into_iter()
            .filter_map(|(id, blob)| Some((id, blob.as_str()?.to_owned())))
            .collect(),
        _ => BTreeMap::new(),
    };
    let pinned = all.remove("pinned").map(read_pinned).unwrap_or_default();
    let values = match all.remove("values") {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    };
    all.remove("version");
    Some(Contents {
        settings,
        credentials,
        pinned,
        values,
        extra: all,
    })
}

fn read_pinned(raw: Value) -> Vec<PinnedReceiver> {
    let Value::Array(list) = raw else {
        return Vec::new();
    };
    list.into_iter()
        .filter_map(|entry| {
            let Value::Object(mut entry) = entry else {
                return None;
            };
            let address = entry.get("address")?.as_str()?.to_owned();
            if address.is_empty() {
                return None;
            }
            let receivers = match entry.remove("receivers") {
                Some(Value::Array(list)) => list
                    .into_iter()
                    .filter_map(|r| match serde_json::from_value::<Receiver>(r) {
                        Ok(receiver) => Some(receiver),
                        Err(error) => {
                            tracing::warn!(
                                "a pinned receiver of {address} cannot be read: {error}"
                            );
                            None
                        }
                    })
                    .collect(),
                _ => Vec::new(),
            };
            Some(PinnedReceiver { address, receivers })
        })
        .collect()
}

/// The JSON of a credential before it is sealed: absent parts are left out.
pub(crate) fn credential_json(credential: &StoredCredential) -> Vec<u8> {
    let mut map = Map::new();
    if let Some(password) = &credential.password {
        map.insert("password".into(), Value::String(password.clone()));
    }
    if let Some(pairing) = &credential.pairing {
        let pairing = pairing
            .iter()
            .map(|(k, v)| (k.clone(), Value::String(v.clone())))
            .collect();
        map.insert("pairing".into(), Value::Object(pairing));
    }
    Value::Object(map).to_string().into_bytes()
}

/// `None` when the opened JSON is not an object. Pairing values that are not text are left out.
pub(crate) fn read_credential(plain: &[u8]) -> Option<StoredCredential> {
    let Ok(Value::Object(raw)) = serde_json::from_slice::<Value>(plain) else {
        return None;
    };
    let password = raw
        .get("password")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let pairing = raw
        .get("pairing")
        .and_then(Value::as_object)
        .map(|pairing| {
            pairing
                .iter()
                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
                .collect()
        });
    Some(StoredCredential { password, pairing })
}

#[derive(Serialize)]
struct Shape<'a> {
    version: u32,
    settings: Value,
    credentials: &'a BTreeMap<String, String>,
    pinned: Vec<Value>,
    values: &'a Map<String, Value>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

/// The file's text, indented by two like `JSON.stringify(data, null, 2)`.
pub(crate) fn serialise(
    settings: &Settings,
    computer_name: &str,
    credentials: &BTreeMap<String, String>,
    pinned: &[PinnedReceiver],
    values: &Map<String, Value>,
    extra: &Map<String, Value>,
) -> serde_json::Result<Vec<u8>> {
    let mut settings = serde_json::to_value(settings)?;
    // Keep following the computer's own name until the user picks another one.
    if settings.get("deviceName").and_then(Value::as_str) == Some(computer_name) {
        settings["deviceName"] = Value::String(String::new());
    }
    let pinned = pinned
        .iter()
        .map(|p| {
            let receivers = serde_json::to_value(&p.receivers)?;
            Ok(serde_json::json!({ "address": p.address, "receivers": receivers }))
        })
        .collect::<serde_json::Result<Vec<_>>>()?;
    let extra = extra
        .iter()
        .filter(|(key, _)| !KNOWN.contains(&key.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    serde_json::to_vec_pretty(&Shape {
        version: VERSION,
        settings,
        credentials,
        pinned,
        values,
        extra,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrong_shapes_are_left_out() {
        assert!(parse(b"[]").is_none());
        assert!(parse(b"null").is_none());
        assert!(parse(b"{\"settings\": {\"quality\": \"ma").is_none());
        let c = parse(br#"{"settings":[],"credentials":4,"pinned":{"a":1},"values":[]}"#).unwrap();
        assert!(c.credentials.is_empty() && c.pinned.is_empty() && c.values.is_empty());
        let c = parse(br#"{"pinned":[null,{"address":"tv","receivers":[{},1]},{"address":""}]}"#)
            .unwrap();
        assert_eq!(c.pinned.len(), 1);
        assert!(c.pinned[0].receivers.is_empty());
        let c = parse(br#"{"credentials":{"a":"YWJj","b":5},"future":{"x":1}}"#).unwrap();
        assert_eq!(c.credentials.len(), 1);
        assert_eq!(c.extra["future"]["x"], 1);
    }

    #[test]
    fn credentials_leave_out_absent_parts() {
        let only_password = StoredCredential {
            password: Some("p".into()),
            pairing: None,
        };
        assert_eq!(credential_json(&only_password), br#"{"password":"p"}"#);
        let read = read_credential(br#"{"password":"p","pairing":{"a":"1","b":2}}"#).unwrap();
        assert_eq!(read.password.as_deref(), Some("p"));
        assert_eq!(read.pairing.unwrap().len(), 1);
        assert!(read_credential(b"\"text\"").is_none());
        assert_eq!(read_credential(b"{}"), Some(StoredCredential::default()));
    }
}
