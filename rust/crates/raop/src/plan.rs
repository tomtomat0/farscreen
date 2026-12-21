//! What kind of session a receiver accepts, judged from its `_raop._tcp` record. Follows owntone's
//! table of devices and pyatv's detection of AirPlay 2.

use farscreen_core::RaopNeeds;
use std::collections::BTreeMap;

/// How the sound is protected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Crypto {
    /// No encryption (`et=0`).
    Clear,
    /// AES with a key wrapped for the AirPort Express key (`et=1`).
    Rsa,
}

/// How the sound is framed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    /// Apple Lossless in uncompressed (verbatim) frames.
    Alac,
    /// Raw 16-bit big-endian PCM.
    L16,
}

/// The session to offer a receiver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Plan {
    /// How the sound is protected.
    pub crypto: Crypto,
    /// How the sound is framed.
    pub codec: Codec,
    /// The receiver asks for a password (`pw=true`).
    pub needs_password: bool,
    /// Send `POST /auth-setup` before ANNOUNCE.
    pub auth_setup: bool,
    /// The receiver lists `et=4` (MFi): a 403 on ANNOUNCE may be cured by auth-setup.
    pub mfi: bool,
    /// The first AirPort Express wants capital hex digits in digest answers.
    pub digest_uppercase: bool,
}

/// `0xLOW[,0xHIGH]` feature bits as one number, 0 when malformed.
pub fn parse_features(text: Option<&str>) -> u64 {
    let hex = |part: &str| {
        let part = part.trim();
        let digits = part
            .strip_prefix("0x")
            .or_else(|| part.strip_prefix("0X"))?;
        if digits.is_empty() || digits.len() > 8 {
            return None;
        }
        u64::from_str_radix(digits, 16).ok()
    };
    let Some(text) = text else { return 0 };
    let mut parts = text.split(',');
    let low = parts.next().and_then(hex);
    let high = match parts.next() {
        Some(part) => hex(part),
        None => Some(0),
    };
    match (low, high, parts.next()) {
        (Some(low), Some(high), None) => (high << 32) | low,
        _ => 0,
    }
}

fn list(value: Option<&String>) -> Vec<&str> {
    value
        .map(|v| {
            v.split(',')
                .map(str::trim)
                .filter(|x| !x.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn number_or(value: Option<&String>, fallback: f64) -> f64 {
    match value.map(|v| v.trim()) {
        Some(text) if !text.is_empty() => text
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite())
            .unwrap_or(fallback),
        _ => fallback,
    }
}

/// Leading hex digits after an optional `0x`, as JavaScript's `parseInt(.., 16)`; 0 without any.
fn status_flags(value: &str) -> u64 {
    let value = value.trim();
    let digits = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
        .unwrap_or(value);
    let end = digits
        .find(|c: char| !c.is_ascii_hexdigit())
        .unwrap_or(digits.len());
    // Bits above 64 cannot matter: only low flags are read.
    let digits = &digits[end.saturating_sub(16)..end];
    u64::from_str_radix(digits, 16).unwrap_or(0)
}

/// The plan, or why there is none. The text is for the user.
pub fn plan_for(txt: &BTreeMap<String, String>) -> Result<Plan, (RaopNeeds, String)> {
    let txt: BTreeMap<String, &String> = txt
        .iter()
        .map(|(key, value)| (key.to_ascii_lowercase(), value))
        .collect();
    let get = |key: &str| txt.get(key).copied();
    let et = list(get("et"));
    let cn = list(get("cn"));
    let sf = status_flags(get("sf").or(get("flags")).map_or("0", String::as_str));
    let ft = parse_features(get("ft").or(get("features")).map(String::as_str));
    let am = get("am");
    let model = am.map_or("", String::as_str);
    let airplay2 = ft & (1 << 38) != 0 || ft & (1 << 48) != 0;
    let unsupported = |reason: &str| Err((RaopNeeds::Unsupported, reason.to_owned()));
    let pairing = |reason: &str| Err((RaopNeeds::Pairing, reason.to_owned()));

    if get("tp").is_some_and(|tp| !tp.to_uppercase().contains("UDP")) {
        return unsupported(
            "This speaker only accepts an older AirPlay transport that Farscreen does not support.",
        );
    }
    if number_or(get("sr"), 44_100.0) != 44_100.0
        || number_or(get("ss"), 16.0) != 16.0
        || number_or(get("ch"), 2.0) != 2.0
    {
        return unsupported("This speaker asks for an audio format Farscreen cannot send.");
    }
    if !cn.is_empty() && !cn.contains(&"0") && !cn.contains(&"1") {
        return unsupported(
            "This speaker only accepts compressed AAC audio, which Farscreen cannot send.",
        );
    }
    if !et.is_empty() && !et.iter().any(|e| matches!(*e, "0" | "1" | "4")) {
        return unsupported(
            "This device only accepts FairPlay-protected audio, which Farscreen does not support.",
        );
    }
    if model.starts_with("AudioAccessory") || (model.starts_with("AppleTV") && airplay2) {
        return pairing(
            "This device only accepts AirPlay 2 with HomeKit pairing, which Farscreen does not support yet.",
        );
    }
    if sf & 0x208 != 0 {
        return pairing(
            "This device asks for on-screen code pairing, which Farscreen does not support for AirPlay audio yet.",
        );
    }

    let ek = get("ek").is_some_and(|ek| ek == "1");
    let rsa = am.is_none()
        || model.starts_with("AirPort4")
        || (et.contains(&"1") && (!et.contains(&"0") || ek));
    let mfi = et.contains(&"4");
    let password = get("pw").is_some_and(|pw| pw.trim().eq_ignore_ascii_case("true"));
    Ok(Plan {
        crypto: if rsa { Crypto::Rsa } else { Crypto::Clear },
        codec: if !cn.is_empty() && !cn.contains(&"1") && cn.contains(&"0") {
            Codec::L16
        } else {
            Codec::Alac
        },
        needs_password: password || sf & 0x80 != 0,
        auth_setup: (mfi && model.starts_with("AirPort")) || et == ["4"],
        mfi,
        digest_uppercase: am.is_none(),
    })
}

/// `RaopClient::can_stream`: a plan that needs no password.
pub fn can_stream(txt: &BTreeMap<String, String>) -> Result<(), (RaopNeeds, String)> {
    let plan = plan_for(txt)?;
    if plan.needs_password {
        return Err((
            RaopNeeds::Password,
            "This speaker is protected by a password.".to_owned(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn txt(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    const SHAIRPORT: &[(&str, &str)] = &[
        ("sf", "0x4"),
        ("am", "ShairportSync"),
        ("vs", "105.1"),
        ("tp", "TCP,UDP"),
        ("vn", "65537"),
        ("md", "0,1,2"),
        ("ss", "16"),
        ("sr", "44100"),
        ("da", "true"),
        ("sv", "false"),
        ("et", "0,1"),
        ("ek", "1"),
        ("cn", "0,1"),
        ("ch", "2"),
        ("txtvers", "1"),
        ("pw", "false"),
    ];

    fn with(base: &[(&str, &str)], changes: &[(&str, &str)]) -> BTreeMap<String, String> {
        let mut map = txt(base);
        for (k, v) in changes {
            map.insert((*k).to_owned(), (*v).to_owned());
        }
        map
    }

    fn plan(pairs: &[(&str, &str)]) -> Plan {
        plan_for(&txt(pairs)).expect("a plan")
    }

    fn needs(map: &BTreeMap<String, String>) -> &'static str {
        match can_stream(map) {
            Ok(()) => "ok",
            Err((RaopNeeds::Password, _)) => "password",
            Err((RaopNeeds::Pairing, _)) => "pairing",
            Err((RaopNeeds::Unsupported, _)) => "unsupported",
        }
    }

    #[test]
    fn can_stream_decision_table() {
        let clear = with(SHAIRPORT, &[("et", "0"), ("ek", "0")]);
        assert_eq!(can_stream(&txt(SHAIRPORT)), Ok(()));
        assert_eq!(plan(SHAIRPORT).crypto, Crypto::Rsa);
        assert_eq!(plan_for(&clear).expect("plan").crypto, Crypto::Clear);
        assert_eq!(
            plan(&[("et", "0,1"), ("am", "X")]).crypto,
            Crypto::Clear,
            "et=0,1 without ek: clear"
        );
        assert_eq!(plan(&[("et", "1"), ("am", "X")]).crypto, Crypto::Rsa);
        assert_eq!(
            plan(&[("et", "0,3,5")]).crypto,
            Crypto::Rsa,
            "no am: first AirPort Express"
        );
        assert_eq!(
            plan(&[("et", "0,3,5"), ("am", "AppleTV3,2")]).crypto,
            Crypto::Clear
        );
        assert_eq!(
            plan(&[("et", "0,4"), ("am", "AirPort4,107")]).crypto,
            Crypto::Rsa
        );
        assert!(plan(&[("et", "0,4"), ("am", "AirPort10,115")]).auth_setup);
        assert!(!plan(&[("et", "0,4"), ("am", "Speaker1,1")]).auth_setup);
        assert!(plan(&[("et", "4"), ("am", "Speaker1,1")]).auth_setup);
        assert!(!plan(&[("am", "X")]).digest_uppercase);
        assert_eq!(plan(&[("cn", "0"), ("am", "X")]).codec, Codec::L16);
        assert_eq!(plan(&[("cn", "0,1"), ("am", "X")]).codec, Codec::Alac);

        assert_eq!(
            needs(&with(
                SHAIRPORT,
                &[("et", "0"), ("ek", "0"), ("pw", "TRUE")]
            )),
            "password"
        );
        assert_eq!(
            needs(&with(
                SHAIRPORT,
                &[("et", "0"), ("ek", "0"), ("sf", "0x80")]
            )),
            "password"
        );
        assert_eq!(
            needs(&with(SHAIRPORT, &[("et", "0"), ("ek", "0"), ("sf", "0x8")])),
            "pairing"
        );
        assert_eq!(
            needs(&with(
                SHAIRPORT,
                &[("et", "0"), ("ek", "0"), ("sf", "0x200"), ("pw", "true")]
            )),
            "pairing",
            "pairing wins over password"
        );
        assert_eq!(
            needs(&txt(&[
                ("am", "AudioAccessory5,1"),
                ("et", "0,3,5"),
                ("ft", "0x4A7FFFF7,0x4DE")
            ])),
            "pairing"
        );
        assert_eq!(
            needs(&txt(&[
                ("am", "AppleTV6,2"),
                ("et", "0,3,5"),
                ("ft", "0x4A7FFFF7,0x40")
            ])),
            "pairing"
        );
        assert_eq!(
            needs(&txt(&[
                ("am", "AppleTV3,2"),
                ("et", "0,3,5"),
                ("ft", "0x5A7FFFF7")
            ])),
            "ok"
        );
        assert_eq!(needs(&txt(&[("tp", "TCP")])), "unsupported");
        assert_eq!(needs(&txt(&[("et", "3,5"), ("am", "X")])), "unsupported");
        assert_eq!(
            needs(&txt(&[("et", "3"), ("am", "X"), ("pw", "true")])),
            "unsupported",
            "unsupported wins over password"
        );
        assert_eq!(needs(&txt(&[("cn", "2,3"), ("am", "X")])), "unsupported");
        assert_eq!(needs(&txt(&[("sr", "48000"), ("am", "X")])), "unsupported");
        assert_eq!(
            parse_features(Some("0x4A7FFFF7,0xE")),
            (0xe << 32) | 0x4a7f_fff7
        );
        assert_eq!(parse_features(Some("nonsense")), 0);
        let Err((_, reason)) = can_stream(&txt(&[("tp", "TCP")])) else {
            panic!("refused")
        };
        assert!(reason.starts_with(char::is_uppercase) && reason.ends_with('.'));
    }

    #[test]
    fn keys_are_read_without_regard_to_case_and_flags_as_javascript_does() {
        assert_eq!(needs(&txt(&[("TP", "TCP")])), "unsupported");
        assert_eq!(needs(&txt(&[("am", "X"), ("SF", "0x80")])), "password");
        assert_eq!(needs(&txt(&[("am", "X"), ("flags", "0x200zz")])), "pairing");
        assert_eq!(needs(&txt(&[("am", "X"), ("sf", "nonsense")])), "ok");
        assert_eq!(needs(&txt(&[("am", "X"), ("sr", " 44100 ")])), "ok");
        assert_eq!(needs(&txt(&[("am", "X"), ("sr", "")])), "ok");
    }
}
