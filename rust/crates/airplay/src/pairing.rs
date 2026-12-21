//! Pairing procedures: the device verification of AirPlay 1 (SRP-2048 with SHA-1, AES), HomeKit
//! pair-setup M1 to M6 and pair-verify M1 to M4, and transient pairing (fixed code 3939, nothing
//! stored). Every procedure checks the receiver's proofs and signatures; a mismatch is
//! `AuthFailed`.

use crate::plist::{self, Dict, Value};
use crate::tlv8::{self, error as tlv_error, kind};
use crate::util::{crypto_failed, error, hex, unhex32, uuid};
use crate::wire::{RequestOptions, Wire, WireResponse};
use farscreen_core::{Result, StoredCredential, blocking};
use farscreen_crypto::chacha::{hkdf, named_nonce, open, seal};
use farscreen_crypto::curves::{
    ed25519_public_key, ed25519_sign, ed25519_verify, x25519, x25519_public_key,
};
use farscreen_crypto::srp::{SrpClient, SrpResult, Variant};
use farscreen_crypto::{Random, legacy, same_bytes};
use farscreen_model::ErrorCode;
use std::collections::BTreeMap;
use std::time::Duration;

/// The code of transient pairing.
pub const TRANSIENT_PIN: &str = "3939";
const PAIR_UA: &str = "AirPlay/320.20";
const PAIR_TIMEOUT: Duration = Duration::from_secs(8);

/// A pairing of AirPlay 1 device verification.
#[derive(Clone, PartialEq, Eq)]
pub struct LegacyCredential {
    /// 16 upper-case hex characters.
    pub client_id: String,
    /// 32-byte seed, hex.
    pub seed: String,
}

/// A HomeKit pairing.
#[derive(Clone, PartialEq, Eq)]
pub struct HapCredential {
    /// Our Ed25519 seed, hex.
    pub ltsk: String,
    /// Our pairing identifier (UUID text).
    pub pairing_id: String,
    /// The receiver's pairing identifier, hex of its bytes.
    pub accessory_id: String,
    /// The receiver's Ed25519 public key, hex.
    pub accessory_ltpk: String,
}

/// A stored pairing of either kind, with when it was made (ms since 1970).
#[derive(Clone, PartialEq, Eq)]
pub enum Pairing {
    Legacy {
        issued: u64,
        credential: LegacyCredential,
    },
    Hap {
        issued: u64,
        credential: HapCredential,
    },
}

impl Pairing {
    /// When the code was entered.
    pub fn issued(&self) -> u64 {
        match self {
            Self::Legacy { issued, .. } | Self::Hap { issued, .. } => *issued,
        }
    }

    /// Reads a pairing from a stored credential, with the keys of the TypeScript version.
    pub fn of(credential: Option<&StoredCredential>) -> Option<Self> {
        let p = credential?.pairing.as_ref()?;
        let get = |k: &str| p.get(k).filter(|v| !v.is_empty()).cloned();
        let issued = p.get("issued").and_then(|v| v.parse().ok()).unwrap_or(0);
        match p.get("kind").map(String::as_str) {
            Some("legacy") => Some(Self::Legacy {
                issued,
                credential: LegacyCredential {
                    client_id: get("clientId")?,
                    seed: get("seed")?,
                },
            }),
            Some("hap") => Some(Self::Hap {
                issued,
                credential: HapCredential {
                    ltsk: get("ltsk")?,
                    pairing_id: get("pairingId")?,
                    accessory_id: get("accessoryId")?,
                    accessory_ltpk: get("accessoryLtpk")?,
                },
            }),
            _ => None,
        }
    }

    /// What is stored, in the form the TypeScript version wrote.
    pub fn stored(&self) -> StoredCredential {
        let mut p = BTreeMap::new();
        let mut put = |k: &str, v: &str| {
            p.insert(k.to_owned(), v.to_owned());
        };
        put("issued", &self.issued().to_string());
        match self {
            Self::Legacy { credential, .. } => {
                put("kind", "legacy");
                put("clientId", &credential.client_id);
                put("seed", &credential.seed);
            }
            Self::Hap { credential, .. } => {
                put("kind", "hap");
                put("ltsk", &credential.ltsk);
                put("pairingId", &credential.pairing_id);
                put("accessoryId", &credential.accessory_id);
                put("accessoryLtpk", &credential.accessory_ltpk);
            }
        }
        StoredCredential {
            password: None,
            pairing: Some(p),
        }
    }
}

fn legacy_headers(content_type: &str) -> RequestOptions {
    RequestOptions::http(&[
        ("User-Agent", PAIR_UA),
        ("Connection", "keep-alive"),
        ("Content-Type", content_type),
    ])
    .timeout(PAIR_TIMEOUT)
    .no_digest()
}

fn hap_headers(hkp: u8) -> RequestOptions {
    RequestOptions::http(&[
        ("User-Agent", PAIR_UA),
        ("Connection", "keep-alive"),
        ("X-Apple-HKP", if hkp == 4 { "4" } else { "3" }),
        ("Content-Type", "application/octet-stream"),
    ])
    .timeout(PAIR_TIMEOUT)
    .no_digest()
}

fn body_dict(res: &WireResponse, name: &str) -> Result<Dict> {
    plist::parse_dict(&res.body).ok_or_else(|| {
        let text = format!("{name} sent an answer Farscreen does not understand.");
        error(ErrorCode::Rejected, text)
    })
}

/// Runs SRP on the blocking pool: it takes some milliseconds.
async fn srp(
    variant: Variant,
    user: String,
    code: String,
    salt: Vec<u8>,
    server_key: Vec<u8>,
    random: Random,
    name: &str,
) -> Result<(Vec<u8>, SrpResult)> {
    let invalid = {
        let text = format!("{name} sent an invalid pairing answer.");
        move || error(ErrorCode::Rejected, text)
    };
    let done = blocking(move || {
        let client = SrpClient::new(variant, &user, &code, random).map_err(crypto_failed)?;
        let result = client.finish(&salt, &server_key);
        Ok(result.map(|r| (client.public_key().to_vec(), r)))
    })
    .await?;
    done.map_err(|_| invalid())
}

// ---- AirPlay 1 ---------------------------------------------------------------------------------------

/// Asks the receiver to show its code. `hkp`: the HomeKit flavour, 3 or 4.
pub async fn pin_start(wire: &Wire, hkp: Option<u8>) -> Result<WireResponse> {
    let options = match hkp {
        Some(hkp) => hap_headers(hkp),
        None => legacy_headers("application/octet-stream"),
    };
    wire.request("POST", "/pair-pin-start", options).await
}

/// Pair-setup of AirPlay 1 device verification with the code on the screen.
pub async fn legacy_pair_setup(wire: &Wire, pin: &str, random: Random) -> Result<LegacyCredential> {
    let name = wire.name().to_owned();
    let mut id = [0u8; 8];
    random(&mut id);
    let client_id = hex(&id).to_uppercase();
    let mut seed = [0u8; 32];
    random(&mut seed);
    let post = |dict: Dict| {
        let body = plist::encode(&Value::Dict(dict));
        wire.request(
            "POST",
            "/pair-setup-pin",
            legacy_headers("application/x-apple-binary-plist").body(body),
        )
    };
    let r1 = post(
        Dict::new()
            .with("method", "pin")
            .with("user", client_id.as_str()),
    )
    .await?;
    if r1.status != 200 {
        let text = format!("{name} refused to pair (status {}).", r1.status);
        return Err(error(ErrorCode::Rejected, text));
    }
    let d1 = body_dict(&r1, &name)?;
    let (Some(server_key), Some(salt)) = (d1.data("pk"), d1.data("salt").filter(|s| s.len() == 16))
    else {
        let text = format!("{name} sent an incomplete pairing answer.");
        return Err(error(ErrorCode::Rejected, text));
    };
    let (public, proof) = srp(
        Variant::Legacy,
        client_id.clone(),
        pin.to_owned(),
        salt.to_vec(),
        server_key.to_vec(),
        random,
        &name,
    )
    .await?;
    let r2 = post(
        Dict::new()
            .with("pk", public)
            .with("proof", proof.proof.clone()),
    )
    .await?;
    if r2.status != 200 {
        let text = "The code was not accepted. Try again with the new code.";
        return Err(error(ErrorCode::AuthFailed, text));
    }
    let d2 = body_dict(&r2, &name)?;
    if !d2
        .data("proof")
        .is_some_and(|p| same_bytes(p, &proof.expected_proof))
    {
        let text = format!("{name} could not prove its identity.");
        return Err(error(ErrorCode::AuthFailed, text));
    }
    let public_key = ed25519_public_key(&seed).map_err(crypto_failed)?;
    let sealed = legacy::setup_seal(&proof.session_key, &public_key).map_err(crypto_failed)?;
    let r3 = post(
        Dict::new()
            .with("epk", sealed.encrypted.to_vec())
            .with("authTag", sealed.tag.to_vec()),
    )
    .await?;
    if r3.status != 200 {
        let text = format!("{name} did not finish pairing (status {}).", r3.status);
        return Err(error(ErrorCode::Rejected, text));
    }
    Ok(LegacyCredential {
        client_id,
        seed: hex(&seed),
    })
}

/// Device verification at the start of a control connection of AirPlay 1.
pub async fn legacy_pair_verify(wire: &Wire, credential: &LegacyCredential) -> Result<()> {
    let name = wire.name().to_owned();
    let Some(seed) = unhex32(&credential.seed) else {
        let text = "The stored pairing is damaged. Pair again.";
        return Err(error(ErrorCode::AuthFailed, text));
    };
    let refused = || {
        let text = format!("{name} no longer accepts this computer. Pair again.");
        error(ErrorCode::AuthFailed, text)
    };
    let verify_public = x25519_public_key(&seed).map_err(crypto_failed)?;
    let public_key = ed25519_public_key(&seed).map_err(crypto_failed)?;
    let post = |body: Vec<u8>| {
        let options = legacy_headers("application/octet-stream").body(body);
        wire.request("POST", "/pair-verify", options)
    };
    let r1 = post([&[1, 0, 0, 0][..], &verify_public, &public_key].concat()).await?;
    if r1.status != 200 || r1.body.len() < 96 {
        return Err(refused());
    }
    let peer: [u8; 32] = std::array::from_fn(|i| r1.body[i]);
    let sealed =
        legacy::verify_seal(&seed, &seed, &peer, &r1.body[32..96]).map_err(|_| refused())?;
    let r2 = post([&[0, 0, 0, 0][..], &sealed].concat()).await?;
    if r2.status != 200 {
        return Err(refused());
    }
    Ok(())
}

// ---- HomeKit --------------------------------------------------------------------------------------------

fn tlv_failure(map: &BTreeMap<u8, Vec<u8>>, name: &str) -> Result<()> {
    let Some(&code) = map.get(&kind::ERROR).and_then(|e| e.first()) else {
        return Ok(());
    };
    let (code, text) = match code {
        tlv_error::AUTHENTICATION => (
            ErrorCode::AuthFailed,
            "The code or password was not accepted.".to_owned(),
        ),
        tlv_error::BACKOFF => {
            let delay = map.get(&kind::RETRY_DELAY).filter(|d| d.len() <= 4);
            let seconds = delay.map_or(0, |d| {
                d.iter().rev().fold(0u64, |a, b| (a << 8) | u64::from(*b))
            });
            let wait = if seconds > 0 {
                format!(" {seconds} seconds")
            } else {
                String::new()
            };
            (
                ErrorCode::Busy,
                format!("{name} asks to wait{wait} before the next try."),
            )
        }
        tlv_error::MAX_TRIES => (
            ErrorCode::Rejected,
            format!("{name} refuses more attempts. Restart it, then try again."),
        ),
        tlv_error::MAX_PEERS => (
            ErrorCode::Rejected,
            format!("{name} cannot pair with more devices. Remove a paired device on it first."),
        ),
        tlv_error::UNAVAILABLE | tlv_error::BUSY => (
            ErrorCode::Busy,
            format!("{name} is pairing with another device. Try again in a moment."),
        ),
        _ => (ErrorCode::Rejected, format!("{name} refused to pair.")),
    };
    Err(error(code, text))
}

/// A refusal of a kind of pairing (470, or 403 on transient M1). Transient pairing tells it by
/// this code: nothing else in pairing reports `AuthRequired`.
fn refused_kind(name: &str) -> farscreen_model::FarscreenError {
    let text = format!("{name} asks for a code shown on its screen.");
    error(ErrorCode::AuthRequired, text)
}

async fn hap_post(
    wire: &Wire,
    path: &str,
    hkp: u8,
    items: &[(u8, &[u8])],
    state: u8,
) -> Result<BTreeMap<u8, Vec<u8>>> {
    let name = wire.name().to_owned();
    let res = wire
        .request("POST", path, hap_headers(hkp).body(tlv8::encode(items)))
        .await?;
    if res.status == 470 || (res.status == 403 && hkp == 4) {
        return Err(refused_kind(&name));
    }
    if res.status != 200 {
        if path == "/pair-verify" {
            let text = format!("{name} no longer accepts this computer. Pair again.");
            return Err(error(ErrorCode::AuthFailed, text));
        }
        let text = format!("{name} refused to pair (status {}).", res.status);
        return Err(error(ErrorCode::Rejected, text));
    }
    let map = tlv8::decode(&res.body).map_err(|_| {
        let text = format!("{name} sent an answer Farscreen does not understand.");
        error(ErrorCode::Rejected, text)
    })?;
    tlv_failure(&map, &name)?;
    if map.get(&kind::STATE).map(Vec::as_slice) != Some(&[state][..]) {
        let text = format!("{name} answered out of order while pairing.");
        return Err(error(ErrorCode::Rejected, text));
    }
    Ok(map)
}

/// What the receiver answered to M1.
pub struct SetupStart {
    salt: Vec<u8>,
    server_key: Vec<u8>,
}

/// M1 and M2. `transient` adds the transient flag (HKP 4).
pub async fn hap_setup_start(wire: &Wire, transient: bool) -> Result<SetupStart> {
    let mut items: Vec<(u8, &[u8])> = vec![(kind::METHOD, &[0]), (kind::STATE, &[1])];
    if transient {
        items.push((kind::FLAGS, &[0x10]));
    }
    let mut m2 = hap_post(
        wire,
        "/pair-setup",
        if transient { 4 } else { 3 },
        &items,
        2,
    )
    .await?;
    let salt = m2.remove(&kind::SALT).filter(|s| s.len() == 16);
    let server_key = m2
        .remove(&kind::PUBLIC_KEY)
        .filter(|b| !b.is_empty() && b.len() <= 384);
    match (salt, server_key) {
        (Some(salt), Some(server_key)) => Ok(SetupStart { salt, server_key }),
        _ => {
            let text = format!("{} sent an incomplete pairing answer.", wire.name());
            Err(error(ErrorCode::Rejected, text))
        }
    }
}

/// M3 and M4: proves the code and returns the SRP session key.
async fn hap_setup_prove(
    wire: &Wire,
    start: &SetupStart,
    code: &str,
    hkp: u8,
    random: Random,
) -> Result<Vec<u8>> {
    let name = wire.name().to_owned();
    let (public, proof) = srp(
        Variant::HomeKit,
        "Pair-Setup".into(),
        code.to_owned(),
        start.salt.clone(),
        start.server_key.clone(),
        random,
        &name,
    )
    .await?;
    let items: [(u8, &[u8]); 3] = [
        (kind::STATE, &[3]),
        (kind::PUBLIC_KEY, &public),
        (kind::PROOF, &proof.proof),
    ];
    let m4 = hap_post(wire, "/pair-setup", hkp, &items, 4).await?;
    if !m4
        .get(&kind::PROOF)
        .is_some_and(|p| same_bytes(p, &proof.expected_proof))
    {
        let text = format!("{name} could not prove its identity.");
        return Err(error(ErrorCode::AuthFailed, text));
    }
    Ok(proof.session_key)
}

/// M3 to M6 with a code (PIN or password). Returns the long-term pairing.
pub async fn hap_setup_finish(
    wire: &Wire,
    start: &SetupStart,
    code: &str,
    display_name: &str,
    random: Random,
) -> Result<HapCredential> {
    let name = wire.name().to_owned();
    let k = hap_setup_prove(wire, start, code, 3, random).await?;
    let mut ltsk = [0u8; 32];
    random(&mut ltsk);
    let ltpk = ed25519_public_key(&ltsk).map_err(crypto_failed)?;
    let pairing_id = uuid(random);
    let key =
        hkdf(&k, "Pair-Setup-Encrypt-Salt", "Pair-Setup-Encrypt-Info").map_err(crypto_failed)?;
    let device_x = hkdf(
        &k,
        "Pair-Setup-Controller-Sign-Salt",
        "Pair-Setup-Controller-Sign-Info",
    )
    .map_err(crypto_failed)?;
    let signed = [&device_x[..], pairing_id.as_bytes(), &ltpk].concat();
    let signature = ed25519_sign(&ltsk, &signed).map_err(crypto_failed)?;
    let sub = tlv8::encode(&[
        (kind::IDENTIFIER, pairing_id.as_bytes()),
        (kind::PUBLIC_KEY, &ltpk),
        (kind::SIGNATURE, &signature),
        (kind::NAME, &tlv8::opack_name(display_name)),
    ]);
    let sealed = seal(&key, named_nonce(b"PS-Msg05"), &sub, &[]).map_err(crypto_failed)?;
    let items: [(u8, &[u8]); 2] = [(kind::STATE, &[5]), (kind::ENCRYPTED_DATA, &sealed)];
    let m6 = hap_post(wire, "/pair-setup", 3, &items, 6).await?;
    let unproven = || {
        let text = format!("{name} could not prove its identity.");
        error(ErrorCode::AuthFailed, text)
    };
    let Some(enc) = m6.get(&kind::ENCRYPTED_DATA) else {
        let text = format!("{name} sent an incomplete pairing answer.");
        return Err(error(ErrorCode::Rejected, text));
    };
    let plain = open(&key, named_nonce(b"PS-Msg06"), enc, &[]).map_err(|_| unproven())?;
    let inner = tlv8::decode(&plain).map_err(|_| unproven())?;
    let accessory_x = hkdf(
        &k,
        "Pair-Setup-Accessory-Sign-Salt",
        "Pair-Setup-Accessory-Sign-Info",
    )
    .map_err(crypto_failed)?;
    let (Some(id), Some(ltpk_acc), Some(sig)) = (
        inner.get(&kind::IDENTIFIER),
        inner.get(&kind::PUBLIC_KEY),
        inner.get(&kind::SIGNATURE),
    ) else {
        return Err(unproven());
    };
    let signed = [&accessory_x[..], id, ltpk_acc].concat();
    if !ed25519_verify(ltpk_acc, &signed, sig) {
        return Err(unproven());
    }
    Ok(HapCredential {
        ltsk: hex(&ltsk),
        pairing_id,
        accessory_id: hex(id),
        accessory_ltpk: hex(ltpk_acc),
    })
}

/// Transient pairing (M1 to M4 with code 3939). Returns the SRP key, the base of the channel keys.
pub async fn transient_pair(wire: &Wire, random: Random) -> Result<Vec<u8>> {
    let _ = pin_start(wire, Some(4)).await;
    let start = hap_setup_start(wire, true).await?;
    hap_setup_prove(wire, &start, TRANSIENT_PIN, 4, random).await
}

/// Pair-verify with a stored pairing. Returns the X25519 secret, the base of the channel keys.
pub async fn hap_pair_verify(
    wire: &Wire,
    credential: &HapCredential,
    random: Random,
) -> Result<Vec<u8>> {
    let name = wire.name().to_owned();
    let (Some(ltsk), Some(accessory_ltpk)) = (
        unhex32(&credential.ltsk),
        unhex32(&credential.accessory_ltpk),
    ) else {
        let text = "The stored pairing is damaged. Pair again.";
        return Err(error(ErrorCode::AuthFailed, text));
    };
    let unproven = || {
        let text = format!("{name} could not prove its identity. Pair again.");
        error(ErrorCode::AuthFailed, text)
    };
    let mut private = [0u8; 32];
    random(&mut private);
    let public = x25519_public_key(&private).map_err(crypto_failed)?;
    let items: [(u8, &[u8]); 2] = [(kind::STATE, &[1]), (kind::PUBLIC_KEY, &public)];
    let m2 = hap_post(wire, "/pair-verify", 3, &items, 2).await?;
    let (Some(peer), Some(enc)) = (
        m2.get(&kind::PUBLIC_KEY).filter(|p| p.len() == 32),
        m2.get(&kind::ENCRYPTED_DATA),
    ) else {
        let text = format!("{name} sent an incomplete answer.");
        return Err(error(ErrorCode::Rejected, text));
    };
    let shared = x25519(&private, peer).map_err(|_| unproven())?;
    let key = hkdf(
        &shared,
        "Pair-Verify-Encrypt-Salt",
        "Pair-Verify-Encrypt-Info",
    )
    .map_err(crypto_failed)?;
    let plain = open(&key, named_nonce(b"PV-Msg02"), enc, &[]).map_err(|_| unproven())?;
    let inner = tlv8::decode(&plain).map_err(|_| unproven())?;
    let (Some(id), Some(sig)) = (inner.get(&kind::IDENTIFIER), inner.get(&kind::SIGNATURE)) else {
        return Err(unproven());
    };
    let signed = [&peer[..], id, &public].concat();
    if hex(id) != credential.accessory_id.to_lowercase()
        || !ed25519_verify(&accessory_ltpk, &signed, sig)
    {
        return Err(unproven());
    }
    let pairing_id = credential.pairing_id.as_bytes();
    let ours =
        ed25519_sign(&ltsk, &[&public[..], pairing_id, peer].concat()).map_err(crypto_failed)?;
    let sub = tlv8::encode(&[(kind::IDENTIFIER, pairing_id), (kind::SIGNATURE, &ours)]);
    let sealed = seal(&key, named_nonce(b"PV-Msg03"), &sub, &[]).map_err(crypto_failed)?;
    let items: [(u8, &[u8]); 2] = [(kind::STATE, &[3]), (kind::ENCRYPTED_DATA, &sealed)];
    hap_post(wire, "/pair-verify", 3, &items, 4).await?;
    Ok(shared.to_vec())
}

/// Switches the control connection to the encrypted framing.
pub fn encrypt_control(wire: &Wire, secret: &[u8]) -> Result<()> {
    let out =
        hkdf(secret, "Control-Salt", "Control-Write-Encryption-Key").map_err(crypto_failed)?;
    let inn = hkdf(secret, "Control-Salt", "Control-Read-Encryption-Key").map_err(crypto_failed)?;
    wire.enable_encryption(out, inn);
    Ok(())
}

/// Keys of the event channel: opened by us, owned by the receiver, hence read and write swapped.
/// Returns (ours to write, ours to read).
pub fn event_keys(secret: &[u8]) -> Result<([u8; 32], [u8; 32])> {
    let out = hkdf(secret, "Events-Salt", "Events-Read-Encryption-Key").map_err(crypto_failed)?;
    let inn = hkdf(secret, "Events-Salt", "Events-Write-Encryption-Key").map_err(crypto_failed)?;
    Ok((out, inn))
}
