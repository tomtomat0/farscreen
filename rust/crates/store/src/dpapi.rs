//! `CryptProtectData` for the current user, as Chromium's OSCrypt uses it for the key.

#![allow(unsafe_code)]

use std::ffi::c_void;
use windows::Win32::Foundation::{HLOCAL, LocalFree};
use windows::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};
use windows::core::w;

/// Wraps `data` so that only the current Windows user can unwrap it. No extra entropy, like
/// Chromium.
pub(crate) fn protect(data: &[u8]) -> windows::core::Result<Vec<u8>> {
    let input = blob(data)?;
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: `input` points into `data`, which outlives the call and is only read. `output` is
    // filled by the system and freed in `take`.
    unsafe {
        CryptProtectData(
            &input,
            w!(""),
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )?;
    }
    Ok(take(output))
}

/// Undoes [`protect`]. Fails for data of another user or another computer.
pub(crate) fn unprotect(data: &[u8]) -> windows::core::Result<Vec<u8>> {
    let input = blob(data)?;
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: as in `protect`. The description is not asked for, so nothing else is allocated.
    unsafe {
        CryptUnprotectData(
            &input,
            None,
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )?;
    }
    Ok(take(output))
}

fn blob(data: &[u8]) -> windows::core::Result<CRYPT_INTEGER_BLOB> {
    let size = u32::try_from(data.len()).map_err(|_| windows::core::Error::empty())?;
    Ok(CRYPT_INTEGER_BLOB {
        cbData: size,
        // The API takes a mutable pointer but does not write through the input.
        pbData: data.as_ptr().cast_mut(),
    })
}

/// Copies the system's buffer and frees it.
fn take(output: CRYPT_INTEGER_BLOB) -> Vec<u8> {
    if output.pbData.is_null() {
        return Vec::new();
    }
    // SAFETY: on success the system hands over `cbData` bytes at `pbData`, allocated with
    // `LocalAlloc`, which this function owns from now on and frees exactly once.
    unsafe {
        let bytes = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        LocalFree(Some(HLOCAL(output.pbData.cast::<c_void>())));
        bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_for_this_user() {
        let wrapped = protect(b"thirty-two bytes of key material").unwrap();
        assert_ne!(&wrapped[..], b"thirty-two bytes of key material");
        assert_eq!(
            unprotect(&wrapped).unwrap(),
            b"thirty-two bytes of key material"
        );
        assert!(unprotect(b"not a blob").is_err());
    }
}
