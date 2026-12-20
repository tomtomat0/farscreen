//! ChaCha20-Poly1305, the keys for it and the framing of an encrypted HomeKit connection.

use aws_lc_rs::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey};
use aws_lc_rs::hkdf::{HKDF_SHA512, KeyType, Salt};

use crate::CryptoError;

pub const TAG: usize = 16;

/// Upper bound of bytes of one direction that wait for the rest of their frame.
const MAX_PENDING: usize = 2 * 1024 * 1024;
/// Most plain bytes in one frame.
const MAX_FRAME: usize = 1024;

struct Bytes32;

impl KeyType for Bytes32 {
    fn len(&self) -> usize {
        32
    }
}

/// HKDF-SHA512, 32 bytes out.
pub fn hkdf(secret: &[u8], salt: &str, info: &str) -> Result<[u8; 32], CryptoError> {
    let mut out = [0; 32];
    Salt::new(HKDF_SHA512, salt.as_bytes())
        .extract(secret)
        .expand(&[info.as_bytes()], Bytes32)?
        .fill(&mut out)?;
    Ok(out)
}

/// Four zero bytes and a name, for example `PS-Msg05`.
pub fn named_nonce(name: &[u8; 8]) -> [u8; 12] {
    let mut nonce = [0; 12];
    nonce[4..].copy_from_slice(name);
    nonce
}

pub fn counter_nonce(count: u64) -> [u8; 12] {
    named_nonce(&count.to_le_bytes())
}

fn cipher(key: &[u8; 32]) -> Result<LessSafeKey, CryptoError> {
    Ok(LessSafeKey::new(UnboundKey::new(&CHACHA20_POLY1305, key)?))
}

/// Encrypts `data` in place and returns the tag. A nonce may serve only once per key.
pub fn seal_in_place(
    key: &[u8; 32],
    nonce: [u8; 12],
    data: &mut [u8],
    aad: &[u8],
) -> Result<[u8; TAG], CryptoError> {
    let nonce = Nonce::assume_unique_for_key(nonce);
    let sealed = cipher(key)?.seal_in_place_separate_tag(nonce, Aad::from(aad), data)?;
    let mut tag = [0; TAG];
    tag.copy_from_slice(sealed.as_ref());
    Ok(tag)
}

/// Returns the encrypted bytes followed by the tag. A nonce may serve only once per key.
pub fn seal(
    key: &[u8; 32],
    nonce: [u8; 12],
    plain: &[u8],
    aad: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    let mut out = Vec::with_capacity(plain.len() + TAG);
    out.extend_from_slice(plain);
    let tag = seal_in_place(key, nonce, &mut out, aad)?;
    out.extend_from_slice(&tag);
    Ok(out)
}

/// Undoes [`seal`]. [`CryptoError::Authentication`] when the tag does not match.
pub fn open(
    key: &[u8; 32],
    nonce: [u8; 12],
    sealed: &[u8],
    aad: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    let nonce = Nonce::assume_unique_for_key(nonce);
    let mut out = sealed.to_vec();
    let plain = cipher(key)?
        .open_in_place(nonce, Aad::from(aad), &mut out)
        .map_err(|_| CryptoError::Authentication)?
        .len();
    out.truncate(plain);
    Ok(out)
}

/// The framing of an encrypted HomeKit connection: length (16 bits, little endian), encrypted
/// bytes, tag. Each direction has its own key and counts its frames for the nonce.
pub struct HapCipher {
    out_key: [u8; 32],
    in_key: [u8; 32],
    sent: u64,
    received: u64,
    pending: Vec<u8>,
}

impl HapCipher {
    pub fn new(out_key: [u8; 32], in_key: [u8; 32]) -> Self {
        Self {
            out_key,
            in_key,
            sent: 0,
            received: 0,
            pending: Vec::new(),
        }
    }

    pub fn encrypt(&mut self, plain: &[u8]) -> Result<Vec<u8>, CryptoError> {
        let frames = plain.len().div_ceil(MAX_FRAME);
        let mut out = Vec::with_capacity(plain.len() + frames * (2 + TAG));
        for chunk in plain.chunks(MAX_FRAME) {
            let length = (chunk.len() as u16).to_le_bytes();
            out.extend_from_slice(&length);
            let start = out.len();
            out.extend_from_slice(chunk);
            let nonce = counter_nonce(self.sent);
            self.sent += 1;
            let tag = seal_in_place(&self.out_key, nonce, &mut out[start..], &length)?;
            out.extend_from_slice(&tag);
        }
        Ok(out)
    }

    /// Takes bytes as they arrive and returns the content of all complete frames. An error is
    /// final: the connection has to be closed.
    pub fn decrypt(&mut self, data: &[u8]) -> Result<Vec<u8>, CryptoError> {
        self.pending.extend_from_slice(data);
        if self.pending.len() > MAX_PENDING {
            return Err(CryptoError::Authentication);
        }
        let mut out = Vec::new();
        let mut rest = &self.pending[..];
        while let Some((length, after)) = rest.split_first_chunk::<2>() {
            let sealed = usize::from(u16::from_le_bytes(*length)) + TAG;
            if sealed == TAG {
                return Err(CryptoError::Authentication);
            }
            let Some((frame, next)) = after.split_at_checked(sealed) else {
                break;
            };
            let nonce = counter_nonce(self.received);
            self.received += 1;
            out.extend(open(&self.in_key, nonce, frame, length)?);
            rest = next;
        }
        let used = self.pending.len() - rest.len();
        self.pending.drain(..used);
        Ok(out)
    }
}
