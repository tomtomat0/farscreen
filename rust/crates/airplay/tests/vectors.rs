//! TLV8, property lists, feature bits and timing replies. Ported from the codec cases of
//! `test/airplay/vectors.test.ts`; its crypto vectors (9.1 to 9.5, ChaCha20, SRP, Digest) live in
//! the crypto crate.

use farscreen_airplay::ap2::{timing_reply, unwrap_command, wrap_command};
use farscreen_airplay::plist::{self, Dict, Value};
use farscreen_airplay::profile::{AuthMode, has_bit, parse_features, profile_of};
use farscreen_airplay::tlv8::{self, kind};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

fn noise(len: usize, seed: u32) -> Vec<u8> {
    let mut x = seed;
    (0..len)
        .map(|_| {
            x = x.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (x >> 16) as u8
        })
        .collect()
}

#[test]
fn tlv8_splits_long_values_joins_them_again_and_rejects_truncation() {
    let long = noise(384, 1);
    let enc = tlv8::encode(&[
        (kind::STATE, &[3]),
        (kind::PUBLIC_KEY, &long),
        (kind::SEPARATOR, &[]),
    ]);
    assert_eq!(enc.len(), 3 + 2 + 255 + 2 + 129 + 2);
    let map = tlv8::decode(&enc).expect("decodes");
    assert_eq!(map[&kind::PUBLIC_KEY], long);
    assert_eq!(map[&kind::STATE], [3]);
    assert!(tlv8::decode(&enc[..enc.len() - 3]).is_err());
    assert!(tlv8::decode(&[1]).is_err());
    let name = tlv8::opack_name("Desk PC");
    assert_eq!(
        name,
        [&[0xe1, 0x44, b'n', b'a', b'm', b'e', 0x47][..], b"Desk PC"].concat()
    );
    assert!(tlv8::opack_name(&"x".repeat(60)).len() <= 7 + 32);
    // Cut on a character boundary.
    let cut = tlv8::opack_name(&"ä".repeat(40));
    assert!(std::str::from_utf8(&cut[7..]).is_ok());
}

#[test]
fn binary_plist_round_trip_with_reals_64_bit_integers_data_nesting_and_unicode() {
    let nested = plist::encode(&Value::Dict(
        Dict::new()
            .with("type", "setRate")
            .with("rate", Value::Real(0.0)),
    ));
    let when = 1_797_501_600.0; // 2026-12-17T10:00:00Z
    let value = Dict::new()
        .with(
            "Content-Location",
            "http://10.0.0.2:4747/media/abc/Film.mp4",
        )
        .with("Start-Position", Value::Real(0.0))
        .with("rate", Value::Real(1.0))
        .with("count", 3_i64)
        .with("big", Value::Integer((1_i128 << 63) + 5))
        .with("neg", -42_i64)
        .with("seed", Value::Integer(1 << 60))
        .with("ok", true)
        .with("no", false)
        .with("data", vec![1_u8, 2, 3])
        .with("when", Value::Date(when))
        .with("name", "Wohnzimmer – Fernseher ✓")
        .with(
            "list",
            vec![
                Value::Integer(1),
                "two".into(),
                Value::Dict(Dict::new().with("three", Value::Real(3.5))),
            ],
        )
        .with(
            "nested",
            Dict::new().with("params", Dict::new().with("data", nested)),
        );
    let encoded = plist::encode(&Value::Dict(value.clone()));
    let back = plist::decode(&encoded).expect("decodes");
    assert_eq!(back, Value::Dict(value));
    // Reals stay reals on the wire even when whole.
    let raw = plist::encode(&Value::Dict(Dict::new().with("r", Value::Real(1.0))));
    assert!(raw.windows(3).any(|w| w == [0x23, 0x3f, 0xf0]));
    let command = Dict::new()
        .with("type", "setRate")
        .with("rate", Value::Real(1.0));
    assert_eq!(unwrap_command(&wrap_command(&command)), Some(command));
    let many: Vec<Value> = (0..300)
        .map(|i| Value::String(format!("item {i}")))
        .collect();
    let back = plist::decode(&plist::encode(&Value::Array(many.clone()))).expect("decodes");
    assert_eq!(back, Value::Array(many));
}

fn trailer(offset_size: u8, ref_size: u8, count: u64, top: u64, table_at: u64) -> Vec<u8> {
    let mut t = vec![0u8; 32];
    t[6] = offset_size;
    t[7] = ref_size;
    t[8..16].copy_from_slice(&count.to_be_bytes());
    t[16..24].copy_from_slice(&top.to_be_bytes());
    t[24..32].copy_from_slice(&table_at.to_be_bytes());
    t
}

fn error_of(result: Result<Value, plist::PlistError>) -> String {
    match result {
        Ok(v) => panic!("decoded {v:?}"),
        Err(e) => e.to_string(),
    }
}

#[test]
fn binary_plist_decoder_rejects_hostile_input() {
    let good = plist::encode(&Value::Dict(
        Dict::new()
            .with(
                "a",
                vec![Value::Integer(1), Value::Integer(2), Value::Integer(3)],
            )
            .with("b", "x"),
    ));
    assert!(plist::decode(&good[..good.len() - 1]).is_err());
    assert!(plist::decode(b"bplist00").is_err());
    // An object count far beyond the buffer.
    let mut huge = good.clone();
    let at = huge.len() - 24;
    huge[at..at + 8].copy_from_slice(&(1u64 << 40).to_be_bytes());
    assert!(plist::decode(&huge).is_err());
    // An offset table pointing outside.
    let mut bad_table = good.clone();
    let at = bad_table.len() - 8;
    bad_table[at..].copy_from_slice(&(good.len() as u64).to_be_bytes());
    assert!(plist::decode(&bad_table).is_err());
    // An array that contains itself.
    let cyc = [
        &b"bplist00"[..],
        &[0xa1, 0x00],
        &[8],
        &trailer(1, 1, 1, 0, 10),
    ]
    .concat();
    assert!(
        error_of(plist::decode(&cyc))
            .to_lowercase()
            .contains("cycle")
    );
    // A length that runs past the end.
    let long = [
        &b"bplist00"[..],
        &[0x5f, 0x10, 0xff, 0x41],
        &[8],
        &trailer(1, 1, 1, 0, 12),
    ]
    .concat();
    assert!(plist::decode(&long).is_err());
    // Random damage is an error or a value, never a panic.
    for i in 0..300 {
        let mut junk = good.clone();
        let at = 8 + (i % (good.len() - 8));
        junk[at] = ((i * 7919) & 0xff) as u8;
        let _ = plist::decode(&junk);
    }
}

#[test]
fn binary_plist_decoder_shared_references_cannot_expand_exponentially() {
    // Object 0 is an integer; object i (1..levels) is the array [i-1, i-1]. Fully expanded that is
    // 2^levels leaves from a file of a few hundred bytes.
    let levels = 48u8;
    let mut objects: Vec<Vec<u8>> = vec![vec![0x10, 0x01]];
    for i in 1..=levels {
        objects.push(vec![0xa2, i - 1, i - 1]);
    }
    let mut offsets = Vec::new();
    let mut at = 8usize;
    for o in &objects {
        offsets.push(at as u16);
        at += o.len();
    }
    let table: Vec<u8> = offsets.iter().flat_map(|o| o.to_be_bytes()).collect();
    let file = [
        b"bplist00".to_vec(),
        objects.concat(),
        table,
        trailer(2, 1, objects.len() as u64, u64::from(levels), at as u64),
    ]
    .concat();
    let started = Instant::now();
    assert!(
        error_of(plist::decode(&file))
            .to_lowercase()
            .contains("too large")
    );
    assert!(started.elapsed() < Duration::from_secs(2));

    // A shared 64 KB string is fine 100 times (6.4 MB decoded) but not 2048 times (128 MB).
    let mut big = vec![0x5f, 0x12];
    big.extend_from_slice(&65_536u32.to_be_bytes());
    big.extend_from_slice(&[0x41; 65_536]);
    let array = |count: u16| {
        let mut a = vec![0xaf, 0x11];
        a.extend_from_slice(&count.to_be_bytes());
        a.extend(std::iter::repeat_n([0u8, 0u8], usize::from(count)).flatten());
        a
    };
    let arr_at = 8 + big.len();
    let mut tbl = Vec::new();
    tbl.extend_from_slice(&8u32.to_be_bytes());
    tbl.extend_from_slice(&(arr_at as u32).to_be_bytes());
    let file = |count: u16| {
        let arr = array(count);
        let end = (arr_at + arr.len()) as u64;
        [
            b"bplist00".to_vec(),
            big.clone(),
            arr,
            tbl.clone(),
            trailer(4, 2, 2, 1, end),
        ]
        .concat()
    };
    let started = Instant::now();
    match plist::decode(&file(100)).expect("decodes") {
        Value::Array(items) => {
            assert_eq!(items.len(), 100);
            assert_eq!(items[99].as_str().map(str::len), Some(65_536));
        }
        other => panic!("{other:?}"),
    }
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(
        error_of(plist::decode(&file(2048)))
            .to_lowercase()
            .contains("too large")
    );
}

#[test]
fn xml_plist_reader_stays_linear_on_unterminated_markup() {
    let n = 1 << 20;
    let hostile = [
        format!("<a{}", " ".repeat(n)),
        "<!--".repeat(n / 4),
        "<?".repeat(n / 2),
        "<!DOCTYPE".repeat(n / 9),
        format!("<plist>{}", "<a ".repeat(n / 3)),
        "<".repeat(n),
        "< ".repeat(n / 2),
    ];
    for text in hostile {
        let started = Instant::now();
        assert!(plist::parse_xml(&text).is_err(), "{}", &text[..12]);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "{}: {:?}",
            &text[..12],
            started.elapsed()
        );
    }
    let digits = format!("<plist><integer>{}</integer></plist>", "9".repeat(100_000));
    assert!(
        error_of(plist::parse_xml(&digits))
            .to_lowercase()
            .contains("integer")
    );
    let empty =
        plist::parse_xml("<plist><dict><key>a</key><string/><key>b</key><true /></dict></plist>");
    assert_eq!(
        empty,
        Ok(Value::Dict(Dict::new().with("a", "").with("b", true)))
    );
    // A bare '<' in text is dropped, as before; the closing tag after it still counts.
    let bare = plist::parse_xml(
        "<plist><dict><key>s</key><string>a < b</string><key>n</key><integer>2</integer></dict></plist>",
    );
    assert_eq!(
        bare,
        Ok(Value::Dict(Dict::new().with("s", "a  b").with("n", 2_i64)))
    );
}

#[test]
fn xml_plist_and_text_parameters() {
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?><!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "x">
<plist version="1.0"><dict><key>duration</key><real>83.124794</real><key>position</key><real>14.467</real>
<key>rate</key><real>1</real><key>readyToPlay</key><true/><key>name</key><string>A &amp; B</string>
<key>loadedTimeRanges</key><array><dict><key>start</key><real>0</real></dict></array><key>features</key><integer>8439</integer>
<key>pk</key><data>AQID</data><key>empty</key><dict/></dict></plist>"#;
    let Ok(Value::Dict(v)) = plist::parse_xml(xml) else {
        panic!("a dictionary");
    };
    assert_eq!(v.num("duration"), Some(83.124794));
    assert_eq!(v.bool("readyToPlay"), Some(true));
    assert_eq!(v.str("name"), Some("A & B"));
    assert_eq!(v.num("features"), Some(8439.0));
    assert_eq!(v.data("pk"), Some(&[1u8, 2, 3][..]));
    let ranges = Value::Array(vec![Value::Dict(
        Dict::new().with("start", Value::Real(0.0)),
    )]);
    assert_eq!(v.get("loadedTimeRanges"), Some(&ranges));
    assert_eq!(v.dict("empty"), Some(&Dict::new()));
    assert_eq!(plist::parse(&[]), Ok(Value::Dict(Dict::new())));
    assert!(plist::parse(b"<plist><dict><key>a</key>").is_err());
    assert!(plist::parse(b"nonsense").is_err());
    let params = plist::parse_text_parameters("duration: 83.124794\r\nposition: 14.467000\r\n");
    let want: BTreeMap<String, String> = [("duration", "83.124794"), ("position", "14.467000")]
        .iter()
        .map(|(k, v)| ((*k).into(), (*v).into()))
        .collect();
    assert_eq!(params, want);
}

fn meta(airplay: Option<&str>, raop: Option<&str>) -> BTreeMap<String, String> {
    let mut m = BTreeMap::new();
    m.insert("deviceId".into(), "AABBCCDDEEFF".into());
    if let Some(txt) = airplay {
        m.insert("airplayPort".into(), "7000".into());
        m.insert("airplayTxt".into(), txt.into());
    }
    if let Some(txt) = raop {
        m.insert("raopPort".into(), "5000".into());
        m.insert("raopTxt".into(), txt.into());
    }
    m
}

#[test]
fn feature_bits_status_flags_and_the_authentication_decision() {
    let f = parse_features(Some("0x4A7FDFD5,0x3C155FDE"));
    for bit in [
        0, 2, 4, 6, 7, 9, 14, 22, 25, 27, 30, 33, 38, 46, 48, 50, 52, 58, 61,
    ] {
        assert!(has_bit(f, bit), "bit {bit}");
    }
    for bit in [1, 3, 5, 13, 49, 51] {
        assert!(!has_bit(f, bit), "bit {bit}");
    }
    assert_eq!(parse_features(Some("garbage")), 0);
    assert_eq!(parse_features(Some("0x20F7")), 0x20f7);
    let auth = |txt: &str| profile_of(&meta(Some(txt), None)).auth;
    assert_eq!(
        auth(r#"{"features":"0x20F7","model":"Xbmc,1"}"#),
        AuthMode::None
    );
    assert_eq!(auth(r#"{"features":"0x20F7","pw":"1"}"#), AuthMode::Digest);
    assert_eq!(
        auth(r#"{"features":"0x5A7FFFF7","flags":"0x200"}"#),
        AuthMode::LegacyPin
    );
    let atv = profile_of(&meta(
        Some(r#"{"features":"0x4A7FDFD5,0x3C155FDE","flags":"0x244","model":"AppleTV6,2"}"#),
        None,
    ));
    assert_eq!(atv.auth, AuthMode::HapPin);
    assert!(!atv.transient_first);
    assert!(atv.is_airplay2 && atv.video_v1 && !atv.video_v2);
    let homepod = profile_of(&meta(
        Some(r#"{"features":"0x4A7FDFD5,0x3C155FDE","flags":"0x4","model":"AudioAccessory5,1"}"#),
        None,
    ));
    assert!(homepod.transient_first);
    assert_eq!(
        auth(r#"{"features":"0x4A7FDFD5,0x3C155FDE","flags":"0x80"}"#),
        AuthMode::HapPassword
    );
    let lg = profile_of(&meta(
        Some(r#"{"features":"0x0,0x20000","flags":"0x200"}"#),
        None,
    ));
    assert!(lg.video_v2 && !lg.video_v1);
    assert_eq!(
        auth(r#"{"features":"0x4A7FDFD5,0x3C155FDE","acl":"1"}"#),
        AuthMode::Unsupported
    );
    assert_eq!(
        auth(r#"{"features":"0x4A7FDFD5,0x3C155FDE","model":"Mac14,2"}"#),
        AuthMode::Unsupported
    );
    let speaker = profile_of(&meta(
        None,
        Some(r#"{"am":"AirPort10,115","ft":"0x445F8A00,0x1C340","sf":"0x4","cn":"0,1"}"#),
    ));
    assert!(!speaker.has_airplay);
    assert_eq!(speaker.raop.map(|r| r.port), Some(5000));
    assert!(profile_of(&meta(None, None)).excluded.is_some());
}

#[test]
fn timing_replies() {
    let mut req = [0u8; 32];
    req[0] = 0x80;
    req[1] = 0xd2;
    req[24..28].copy_from_slice(&0x1122_3344u32.to_be_bytes());
    req[28..32].copy_from_slice(&0x5566_7788u32.to_be_bytes());
    let reply = timing_reply(&req, 1_700_000_000_500).expect("a reply");
    assert_eq!(reply[1], 0xd3);
    assert_eq!(reply[8..12], 0x1122_3344u32.to_be_bytes());
    assert_eq!(
        reply[16..20],
        (1_700_000_000u32 + 0x83aa_7e80).to_be_bytes()
    );
    assert!(timing_reply(&[0; 10], 0).is_none());
}
