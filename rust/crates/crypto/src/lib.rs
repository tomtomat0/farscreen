//! Ciphers, key agreement and digest authentication for AirPlay.
//!
//! All pure functions and small state machines, no I/O. Everything comes from aws-lc-rs except for
//! three things that it lacks: AES-GCM with an IV of 16 bytes ([`legacy`]), MD5 ([`digest`]) and
//! the arithmetic of SRP ([`srp`], which says what that means for timing).
//!
//! Random numbers come in through a [`Random`], so tests can give fixed ones. One place cannot
//! take them: the padding of RSA-OAEP in [`raop`], which aws-lc fills by itself.

#![forbid(unsafe_code)]

pub mod aes;
pub mod chacha;
pub mod curves;
pub mod digest;
pub mod hash;
pub mod legacy;
pub mod raop;
pub mod srp;

/// Fills a buffer with random bytes from a source made for keys, in the program [`system_random`].
pub type Random = fn(&mut [u8]);

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CryptoError {
    /// Somebody changed the message or used another key. Fatal for a connection.
    #[error("authentication tag mismatch")]
    Authentication,
    /// The receiver's public value is one that nobody can have computed honestly.
    #[error("the public key of the other side is not valid")]
    PublicKey,
    #[error("the random numbers are not random")]
    Random,
    #[error("the cipher failed")]
    Cipher,
}

impl From<aws_lc_rs::error::Unspecified> for CryptoError {
    fn from(_: aws_lc_rs::error::Unspecified) -> Self {
        Self::Cipher
    }
}

impl From<aws_lc_rs::error::KeyRejected> for CryptoError {
    fn from(_: aws_lc_rs::error::KeyRejected) -> Self {
        Self::Cipher
    }
}

/// Random bytes from the generator of aws-lc.
pub fn system_random(bytes: &mut [u8]) {
    // Cannot fail on Windows 10 and later. Going on with a key that can be guessed would be worse
    // than stopping.
    aws_lc_rs::rand::fill(bytes).expect("Windows provides random numbers");
}

/// Compares in constant time, for proofs and tags. Only the lengths may show.
pub fn same_bytes(a: &[u8], b: &[u8]) -> bool {
    aws_lc_rs::constant_time::verify_slices_are_equal(a, b).is_ok()
}
