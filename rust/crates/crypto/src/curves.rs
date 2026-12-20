//! Ed25519 signatures and X25519 key agreement. Private keys are always the 32 raw bytes ("seed")
//! that the app stores.

use aws_lc_rs::agreement::{self, PrivateKey, UnparsedPublicKey, X25519};
use aws_lc_rs::signature::{self, ED25519, Ed25519KeyPair, KeyPair};

use crate::CryptoError;

fn array<const N: usize>(bytes: &[u8]) -> Result<[u8; N], CryptoError> {
    bytes.try_into().map_err(|_| CryptoError::Cipher)
}

pub fn ed25519_public_key(seed: &[u8; 32]) -> Result<[u8; 32], CryptoError> {
    array(
        Ed25519KeyPair::from_seed_unchecked(seed)?
            .public_key()
            .as_ref(),
    )
}

pub fn ed25519_sign(seed: &[u8; 32], message: &[u8]) -> Result<[u8; 64], CryptoError> {
    let pair = Ed25519KeyPair::from_seed_unchecked(seed)?;
    array(pair.try_sign(message)?.as_ref())
}

/// `false` also for a key or a signature that is not one.
pub fn ed25519_verify(public_key: &[u8], message: &[u8], signature: &[u8]) -> bool {
    signature::UnparsedPublicKey::new(&ED25519, public_key)
        .verify(message, signature)
        .is_ok()
}

pub fn x25519_public_key(seed: &[u8; 32]) -> Result<[u8; 32], CryptoError> {
    let key = PrivateKey::from_private_key(&X25519, seed)?;
    array(key.compute_public_key()?.as_ref())
}

/// The secret shared with the owner of `peer`. Fails for the few keys that would make it zero.
pub fn x25519(seed: &[u8; 32], peer: &[u8]) -> Result<[u8; 32], CryptoError> {
    let key = PrivateKey::from_private_key(&X25519, seed)?;
    let peer = UnparsedPublicKey::new(&X25519, peer);
    agreement::agree(&key, peer, CryptoError::PublicKey, array)
}
