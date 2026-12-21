//! Small helpers: hex, ids and errors.

use farscreen_crypto::{CryptoError, Random};
use farscreen_model::{ErrorCode, FarscreenError};

/// Lower-case hex.
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Bytes from hex of either case; `None` for anything else.
pub fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok())
        .collect()
}

/// Exactly 32 bytes from hex.
pub fn unhex32(text: &str) -> Option<[u8; 32]> {
    unhex(text)?.try_into().ok()
}

/// A random UUID (version 4) in lower case, like `crypto.randomUUID()`.
pub fn uuid(random: Random) -> String {
    let mut b = [0u8; 16];
    random(&mut b);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h = hex(&b);
    format!(
        "{}-{}-{}-{}-{}",
        &h[..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..]
    )
}

/// A random number from 1 to 2^31 - 1.
pub fn random_u31(random: Random) -> u32 {
    let mut b = [0u8; 4];
    random(&mut b);
    (u32::from_be_bytes(b) & 0x7fff_ffff).max(1)
}

/// An error with a sentence for the user.
pub fn error(code: ErrorCode, text: impl Into<String>) -> FarscreenError {
    FarscreenError::new(code, text)
}

/// A failure of our own key arithmetic, which should not happen.
pub fn crypto_failed(cause: CryptoError) -> FarscreenError {
    error(
        ErrorCode::Internal,
        "The keys for this connection could not be made.",
    )
    .with_source(cause)
}
