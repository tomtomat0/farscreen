//! Random identifiers, codes and tokens.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use std::hint::black_box;

/// Text of 22 URL-safe characters that nobody can guess.
pub fn new_id() -> String {
    random_id(16)
}

/// URL-safe text made from `bytes` random bytes.
pub fn random_id(bytes: usize) -> String {
    let mut random = vec![0; bytes];
    fill(&mut random);
    URL_SAFE_NO_PAD.encode(random)
}

/// Decimal code with leading zeros.
///
/// # Panics
/// With more than 9 digits.
pub fn random_code(digits: u32) -> String {
    assert!(digits <= 9, "a code has at most 9 digits");
    let mut random = [0; 8];
    fill(&mut random);
    // 64 random bits for at most 30: the lower codes are not noticeably more likely.
    let code = u64::from_le_bytes(random) % 10_u64.pow(digits);
    format!("{code:0width$}", width = digits as usize)
}

/// Compares secrets in a time that does not tell where they differ.
pub fn safe_equal(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let pairs = a.iter().zip(b);
    let difference = pairs.fold(0, |all, (x, y)| black_box(all | (x ^ y)));
    a.len() == b.len() && difference == 0
}

fn fill(bytes: &mut [u8]) {
    // Cannot fail on Windows 10 and later. Going on with a key that can be guessed would be worse
    // than stopping.
    getrandom::fill(bytes).expect("Windows provides random numbers");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_and_helpers() {
        assert_ne!(new_id(), new_id());
        assert_eq!(new_id().len(), 22);
        assert_eq!(random_id(8).len(), 11);
        for _ in 0..200 {
            let code = random_code(6);
            let digits = code.bytes().all(|b| b.is_ascii_digit());
            assert!(code.len() == 6 && digits, "{code}");
        }
        assert!(safe_equal("abc", "abc"));
        assert!(!safe_equal("abc", "abd"));
        assert!(!safe_equal("abc", "abcd"));
        assert!(!safe_equal("", "a"));
    }
}
