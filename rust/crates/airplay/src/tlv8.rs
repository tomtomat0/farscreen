//! TLV8 as HomeKit pairing uses it: type, length, value; long values split into items of 255 bytes.

use std::collections::BTreeMap;

/// The types of items.
pub mod kind {
    /// Pairing method.
    pub const METHOD: u8 = 0x00;
    /// Pairing identifier.
    pub const IDENTIFIER: u8 = 0x01;
    /// SRP salt.
    pub const SALT: u8 = 0x02;
    /// SRP or Curve25519 public key.
    pub const PUBLIC_KEY: u8 = 0x03;
    /// SRP proof.
    pub const PROOF: u8 = 0x04;
    /// Sealed sub-items.
    pub const ENCRYPTED_DATA: u8 = 0x05;
    /// Step of the procedure.
    pub const STATE: u8 = 0x06;
    /// Error, see [`super::error`].
    pub const ERROR: u8 = 0x07;
    /// Seconds to wait after a back-off.
    pub const RETRY_DELAY: u8 = 0x08;
    /// Ed25519 signature.
    pub const SIGNATURE: u8 = 0x0a;
    /// OPACK dictionary with our name.
    pub const NAME: u8 = 0x11;
    /// Pairing flags (transient).
    pub const FLAGS: u8 = 0x13;
    /// Between items of a list.
    pub const SEPARATOR: u8 = 0xff;
}

/// Pairing errors, the value of [`kind::ERROR`].
pub mod error {
    /// Wrong code or signature.
    pub const AUTHENTICATION: u8 = 2;
    /// Wait before the next try.
    pub const BACKOFF: u8 = 3;
    /// No more pairings fit.
    pub const MAX_PEERS: u8 = 4;
    /// Too many wrong codes.
    pub const MAX_TRIES: u8 = 5;
    /// Pairing is not possible now.
    pub const UNAVAILABLE: u8 = 6;
    /// Pairing with somebody else.
    pub const BUSY: u8 = 7;
}

/// A message that ends in the middle of an item, or is too large.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("broken TLV8")]
pub struct TlvError;

/// Encodes items in order.
pub fn encode(items: &[(u8, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    for (kind, value) in items {
        if value.is_empty() {
            out.extend_from_slice(&[*kind, 0]);
            continue;
        }
        for chunk in value.chunks(255) {
            out.extend_from_slice(&[*kind, chunk.len() as u8]);
            out.extend_from_slice(chunk);
        }
    }
    out
}

/// Decodes TLV8. Items of one type are joined.
pub fn decode(buf: &[u8]) -> Result<BTreeMap<u8, Vec<u8>>, TlvError> {
    if buf.len() > 64 * 1024 {
        return Err(TlvError);
    }
    let mut map: BTreeMap<u8, Vec<u8>> = BTreeMap::new();
    let mut p = 0;
    while p < buf.len() {
        let (kind, len) = match buf.get(p..p + 2) {
            Some(head) => (head[0], usize::from(head[1])),
            None => return Err(TlvError),
        };
        let value = buf.get(p + 2..p + 2 + len).ok_or(TlvError)?;
        map.entry(kind).or_default().extend_from_slice(value);
        p += 2 + len;
    }
    Ok(map)
}

/// OPACK encoding of `{ name: <text> }`, item 0x11 of pair-setup M5. At most 32 bytes of the name.
pub fn opack_name(name: &str) -> Vec<u8> {
    let mut end = name.len().min(32);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    let bytes = &name.as_bytes()[..end];
    let mut out = vec![0xe1, 0x44];
    out.extend_from_slice(b"name");
    out.push(0x40 + bytes.len() as u8);
    out.extend_from_slice(bytes);
    out
}
