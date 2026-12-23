//! Windows: `Local State`, shared with Electron. JSON with base64 of `DPAPI` and the wrapped key.

use super::{KEY_LEN, SealError};
use crate::dpapi;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};
use std::fs;
use std::io::{self, Write};
use std::path::Path;

/// Name of the file inside the data folder.
pub(super) const FILE: &str = crate::LOCAL_STATE;
pub(super) const NO_FILE: &str = "no Local State";
pub(super) const NO_USABLE_KEY: &str = "Local State has no usable key";

const KEY_PREFIX: &[u8] = b"DPAPI";

/// `Ok(None)` when there is no file. A file without a usable key is an error.
pub(super) fn read(path: &Path) -> Result<Option<Vec<u8>>, SealError> {
    let text = match fs::read(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let bad = |why: &str| SealError::LocalState(why.to_owned());
    let state: Value = serde_json::from_slice(&text).map_err(|_| bad("not JSON"))?;
    let encoded = state
        .pointer("/os_crypt/encrypted_key")
        .and_then(Value::as_str)
        .ok_or_else(|| bad("no os_crypt.encrypted_key"))?;
    let wrapped = STANDARD
        .decode(encoded)
        .map_err(|_| bad("the key is not base64"))?;
    let wrapped = wrapped
        .strip_prefix(KEY_PREFIX)
        .ok_or_else(|| bad("the key is not wrapped with DPAPI"))?;
    let raw = dpapi::unprotect(wrapped)?;
    if raw.len() != KEY_LEN {
        return Err(bad("the key has the wrong length"));
    }
    Ok(Some(raw))
}

/// Writes a new file with the key. `false` when somebody else made one in the meantime, which is
/// left as it is.
pub(super) fn create(path: &Path, raw: &[u8; KEY_LEN]) -> Result<bool, SealError> {
    let mut wrapped = KEY_PREFIX.to_vec();
    wrapped.extend(dpapi::protect(raw)?);
    let text = json!({ "os_crypt": { "encrypted_key": STANDARD.encode(&wrapped) } });
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let opened = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path);
    let mut file = match opened {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => return Ok(false),
        // The file was not made by this call, so it is left alone.
        Err(error) => return Err(error.into()),
    };
    let written = file
        .write_all(text.to_string().as_bytes())
        .and_then(|()| file.sync_all());
    drop(file);
    if let Err(error) = written {
        // Only this call made the file. Half written it would block secrets for good.
        let _ = fs::remove_file(path);
        return Err(error.into());
    }
    Ok(true)
}

/// A secret without the `v10` prefix. Chromium before version 80 wrapped each secret with DPAPI
/// itself; it still opens those, so this does too.
pub(super) fn open_unprefixed(sealed: &[u8]) -> Result<Vec<u8>, SealError> {
    Ok(dpapi::unprotect(sealed)?)
}
