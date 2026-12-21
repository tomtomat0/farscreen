//! What an AirPlay device can do and what it needs, judged from its advertisements
//! (`_airplay._tcp` and `_raop._tcp` TXT records, merged per device).
//!
//! `Receiver::meta` of AirPlay receivers, the same keys and forms as the TypeScript version, since
//! pinned receivers keep them in `farscreen.json`:
//!
//! - `deviceId`: 12 upper-case hex digits (MAC-like device id)
//! - `airplayPort`: port of `_airplay._tcp`, absent for devices that only play sound
//! - `airplayTxt`: JSON of its TXT record
//! - `raopPort`: port of `_raop._tcp`, absent when there is none
//! - `raopTxt`: JSON of its TXT record

use farscreen_model::{ReceiverAuth, json};
use std::collections::BTreeMap;

/// A TXT record or a part of `meta`.
pub type Txt = BTreeMap<String, String>;

/// Feature bits: `0x<low>,0x<high>`, `0x<low>` or a decimal number.
pub fn parse_features(text: Option<&str>) -> u64 {
    let t = text.unwrap_or("").trim();
    let hex = |s: &str| {
        let digits = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X"))?;
        let ok = (1..=8).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_hexdigit());
        ok.then(|| u64::from_str_radix(digits, 16).ok()).flatten()
    };
    let (low, high) = t.split_once(',').unwrap_or((t, ""));
    if let Some(low) = hex(low) {
        if high.is_empty() && !t.contains(',') {
            return low;
        }
        if let Some(high) = hex(high) {
            return (high << 32) | low;
        }
    }
    // Some devices write a plain decimal number.
    if (1..=20).contains(&t.len()) && t.bytes().all(|b| b.is_ascii_digit()) {
        return t.parse::<u128>().map_or(0, |v| v as u64);
    }
    0
}

/// Whether bit `bit` is set.
pub fn has_bit(features: u64, bit: u32) -> bool {
    (features >> bit) & 1 == 1
}

/// Status flags: `0x..` or a decimal number.
pub fn parse_flags(text: Option<&str>) -> u32 {
    let t = text.unwrap_or("").trim();
    if let Some(digits) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X"))
        && (1..=8).contains(&digits.len())
        && digits.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return u32::from_str_radix(digits, 16).unwrap_or(0);
    }
    if (1..=10).contains(&t.len()) && t.bytes().all(|b| b.is_ascii_digit()) {
        return t.parse::<u64>().map_or(0, |v| v as u32);
    }
    0
}

fn truthy(v: Option<&String>) -> bool {
    v.is_some_and(|v| ["1", "true", "yes"].contains(&v.trim().to_ascii_lowercase().as_str()))
}

/// Device id as 12 to 16 upper-case hex digits.
pub fn normalize_device_id(text: Option<&str>) -> Option<String> {
    let hex: String = text
        .unwrap_or("")
        .chars()
        .filter(char::is_ascii_hexdigit)
        .map(|c| c.to_ascii_uppercase())
        .collect();
    (12..=16).contains(&hex.len()).then_some(hex)
}

/// Bits of the status flags.
pub mod flag {
    /// A code on the screen is needed every time.
    pub const PIN_REQUIRED: u32 = 0x8;
    /// A password is set.
    pub const PASSWORD_REQUIRED: u32 = 0x80;
    /// Device verification with a code once.
    pub const ONE_TIME_PAIRING: u32 = 0x200;
}

/// How a device wants us to prove who we are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthMode {
    None,
    /// HTTP Digest with a password.
    Digest,
    /// Device verification of AirPlay 1 with a code shown once.
    LegacyPin,
    /// HomeKit pairing with a code on the screen.
    HapPin,
    /// HomeKit pairing with the password standing in for the code.
    HapPassword,
    Unsupported,
}

/// The raw text of the RAOP endpoint for live sound.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RaopEndpoint {
    pub port: u16,
    pub txt: Txt,
}

/// Everything judged from the advertisements.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    pub features: u64,
    pub flags: u32,
    pub model: String,
    pub is_airplay2: bool,
    /// The `_airplay._tcp` service exists (URL playback, photos).
    pub has_airplay: bool,
    pub video_v1: bool,
    pub video_v2: bool,
    pub photo: bool,
    pub hls: bool,
    pub transient_ok: bool,
    /// Try transient pairing (no code) before asking for a PIN. Such devices still report the PIN
    /// so that a refusal (470) can be answered with PIN pairing by the session.
    pub transient_first: bool,
    /// A fresh code for every session: a stored pairing is not honoured.
    pub pin_every_time: bool,
    pub auth: AuthMode,
    /// Why the device cannot be used at all.
    pub excluded: Option<String>,
    /// RAOP endpoint for live sound, if any.
    pub raop: Option<RaopEndpoint>,
}

/// String values of a JSON object; everything else is left out.
pub fn json_strings(text: Option<&String>) -> Txt {
    let Some(value) = text.and_then(|t| json::parse(t).ok()) else {
        return Txt::new();
    };
    let Some(object) = value.as_object() else {
        return Txt::new();
    };
    object
        .iter()
        .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
        .collect()
}

/// JSON of a TXT record, as `JSON.stringify` writes it, with long values left out past 4096
/// characters.
pub fn txt_json(txt: &Txt) -> String {
    let whole = json_object(txt.iter());
    if whole.chars().count() <= 4096 {
        return whole;
    }
    json_object(txt.iter().filter(|(_, v)| v.chars().count() < 256))
}

fn json_object<'a>(entries: impl Iterator<Item = (&'a String, &'a String)>) -> String {
    let mut out = String::from("{");
    for (i, (k, v)) in entries.enumerate() {
        if i > 0 {
            out.push(',');
        }
        json_string(&mut out, k);
        out.push(':');
        json_string(&mut out, v);
    }
    out.push('}');
    out
}

fn json_string(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

fn number(meta: &Txt, key: &str) -> u64 {
    meta.get(key)
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

fn is_mac(model: &str) -> bool {
    let Some(rest) = model.strip_prefix("Mac") else {
        return false;
    };
    let Some((a, b)) = rest.split_once(',') else {
        return false;
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    digits(a) && digits(b)
}

/// Judges a device by its `meta`.
pub fn profile_of(meta: &Txt) -> Profile {
    let ap = json_strings(meta.get("airplayTxt"));
    let ra = json_strings(meta.get("raopTxt"));
    let airplay_port = number(meta, "airplayPort");
    let has_airplay = airplay_port > 0;
    fn pick<'a>(keys: [(&'a Txt, &str); 4]) -> Option<&'a str> {
        keys.iter().find_map(|(t, k)| t.get(*k).map(String::as_str))
    }
    let features = parse_features(pick([
        (&ap, "features"),
        (&ap, "ft"),
        (&ra, "ft"),
        (&ra, "features"),
    ]));
    let flags = parse_flags(pick([
        (&ap, "flags"),
        (&ap, "sf"),
        (&ra, "sf"),
        (&ra, "flags"),
    ]));
    let model = ap
        .get("model")
        .or_else(|| ra.get("am"))
        .cloned()
        .unwrap_or_default();
    let is_airplay2 = has_bit(features, 38) || has_bit(features, 48);
    let video_v1 = has_airplay && has_bit(features, 0);
    let video_v2 = has_airplay && has_bit(features, 49);
    let transient_ok = has_bit(features, 43) || has_bit(features, 48);
    let password =
        truthy(ap.get("pw")) || truthy(ra.get("pw")) || flags & flag::PASSWORD_REQUIRED != 0;
    let pin_flags = flags & (flag::PIN_REQUIRED | flag::ONE_TIME_PAIRING) != 0;
    let raop_port = match number(meta, "raopPort") {
        0 if has_airplay && has_bit(features, 30) => airplay_port,
        port => port,
    };
    // Without a _raop._tcp record the _airplay._tcp one stands in. The RAOP planner recognises
    // Apple's AirPlay 2-only devices by 'am', which that record calls 'model': carry it over for
    // them only, since for other devices a known 'am' would also change the encryption.
    let ap_model = ap.get("model").map_or("", String::as_str);
    let apple_ap2 = (ap_model.starts_with("AudioAccessory") || ap_model.starts_with("AppleTV"))
        && !ap.contains_key("am");
    let raop_txt = if !ra.is_empty() {
        ra.clone()
    } else if apple_ap2 {
        let mut t = ap.clone();
        t.insert("am".into(), ap_model.into());
        t
    } else {
        ap.clone()
    };
    let raop = u16::try_from(raop_port)
        .ok()
        .filter(|p| *p > 0)
        .map(|port| RaopEndpoint {
            port,
            txt: raop_txt,
        });

    let excluded = if ap.get("acl").is_some_and(|v| v == "1") {
        Some("Its owner allows only members of their Home to use it.")
    } else if ap.get("act").is_some_and(|v| v == "2") {
        Some("It accepts only its owner's own devices.")
    } else if is_mac(&model) {
        Some("Macs used as AirPlay receivers are not supported.")
    } else if !video_v1 && !video_v2 && !(has_airplay && has_bit(features, 1)) && raop.is_none() {
        Some("It offers nothing Farscreen can send.")
    } else {
        None
    };

    let auth = if excluded.is_some() {
        AuthMode::Unsupported
    } else if !has_airplay {
        // Sound only: the RAOP client decides.
        AuthMode::None
    } else if !is_airplay2 {
        if password {
            AuthMode::Digest
        } else if pin_flags {
            AuthMode::LegacyPin
        } else {
            AuthMode::None
        }
    } else if password {
        AuthMode::HapPassword
    } else {
        AuthMode::HapPin
    };

    Profile {
        features,
        flags,
        model,
        is_airplay2,
        has_airplay,
        video_v1,
        video_v2,
        photo: has_airplay && has_bit(features, 1),
        hls: has_airplay && (is_airplay2 || has_bit(features, 4)),
        transient_ok,
        transient_first: is_airplay2 && transient_ok && !pin_flags && !password,
        pin_every_time: flags & flag::PIN_REQUIRED != 0,
        auth,
        excluded: excluded.map(str::to_owned),
        raop,
    }
}

/// What the receiver list shows for a mode.
pub fn receiver_auth(mode: AuthMode) -> ReceiverAuth {
    match mode {
        AuthMode::Digest | AuthMode::HapPassword => ReceiverAuth::Password,
        AuthMode::LegacyPin | AuthMode::HapPin => ReceiverAuth::Pin,
        AuthMode::Unsupported => ReceiverAuth::Unsupported,
        AuthMode::None => ReceiverAuth::None,
    }
}

/// Screen mirroring is worth trying: the receiver advertises it (feature bit 7; some do nothing
/// else).
pub fn can_mirror(p: &Profile) -> bool {
    p.has_airplay
        && has_bit(p.features, 7)
        && p.auth != AuthMode::Unsupported
        && p.excluded.is_none()
}

/// The receiver's AirPlay version (`srcvers` or `vs`) from its advertisement. Mirroring needs it.
pub fn source_version_of(meta: &Txt) -> Option<String> {
    ["airplayTxt", "raopTxt"].iter().find_map(|key| {
        let txt = json_strings(meta.get(*key));
        txt.get("srcvers")
            .or_else(|| txt.get("vs"))
            .filter(|v| !v.is_empty())
            .cloned()
    })
}

/// Device id as the receiver writes it (`58:55:CA:1A:E2:88`).
pub fn device_id_text(meta: &Txt) -> String {
    let txt = json_strings(meta.get("airplayTxt"));
    if let Some(id) = txt.get("deviceid").filter(|v| !v.is_empty()) {
        return id.clone();
    }
    let id = meta.get("deviceId").map_or("", String::as_str);
    let pairs: Vec<&str> = id
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .filter_map(|c| std::str::from_utf8(c).ok())
        .collect();
    pairs.join(":")
}
