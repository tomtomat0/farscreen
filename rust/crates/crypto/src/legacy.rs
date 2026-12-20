//! The AES steps of the old device verification (AirPlay 1).

use aes_gcm::aead::AeadInOut;
use aes_gcm::aead::consts::U16;
use aes_gcm::aes::Aes128;
use aes_gcm::{AesGcm, KeyInit};

use crate::CryptoError;
use crate::aes::AesCtr;
use crate::curves::{ed25519_sign, x25519, x25519_public_key};
use crate::hash::sha512;

/// The first 16 bytes of SHA-512 over a label and a secret.
fn derive(label: &str, secret: &[u8]) -> [u8; 16] {
    let hash = sha512(&[label.as_bytes(), secret]);
    std::array::from_fn(|i| hash[i])
}

pub struct SealedKey {
    pub encrypted: [u8; 32],
    pub tag: [u8; 16],
}

/// Encrypts our Ed25519 public key for step 3 of pair-setup. `session_key` is the one of SRP.
pub fn setup_seal(session_key: &[u8], public_key: &[u8; 32]) -> Result<SealedKey, CryptoError> {
    let key = derive("Pair-Setup-AES-Key", session_key);
    let mut iv = derive("Pair-Setup-AES-IV", session_key);
    iv[15] = iv[15].wrapping_add(1);
    let cipher = AesGcm::<Aes128, U16>::new(&key.into());
    let mut encrypted = *public_key;
    let tag = cipher
        .encrypt_inout_detached(&iv.into(), b"", encrypted.as_mut_slice().into())
        .map_err(|_| CryptoError::Cipher)?;
    Ok(SealedKey {
        encrypted,
        tag: tag.into(),
    })
}

/// Our encrypted signature for step 2 of pair-verify. `seed` is our Ed25519 key, `verify_seed` the
/// X25519 key whose public half went to the receiver in step 1 (Farscreen uses one seed for both).
/// `peer` and `data` are the receiver's answer. Its data is encrypted with the same key stream, so
/// the stream is moved past it.
pub fn verify_seal(
    seed: &[u8; 32],
    verify_seed: &[u8; 32],
    peer: &[u8; 32],
    data: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    let shared = x25519(verify_seed, peer)?;
    let signed = [x25519_public_key(verify_seed)?, *peer].concat();
    let mut stream = AesCtr::new(
        &derive("Pair-Verify-AES-Key", &shared),
        &derive("Pair-Verify-AES-IV", &shared),
    )?;
    stream.encrypt(data)?;
    stream.encrypt(&ed25519_sign(seed, &signed)?)
}
