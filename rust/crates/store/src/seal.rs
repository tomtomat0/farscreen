//! Secrets in the form of Electron's `safeStorage` on Windows (Chromium's OSCrypt).
//!
//! A sealed secret is `v10`, a 12-byte nonce, the ciphertext and a 16-byte tag: AES-256-GCM. The
//! key is in `Local State` at `os_crypt.encrypted_key`: base64 of `DPAPI` followed by the key
//! wrapped with `CryptProtectData`. Electron and this crate open each other's secrets.

use crate::dpapi;
use aws_lc_rs::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};
use std::cell::RefCell;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

const PREFIX: &[u8] = b"v10";
const KEY_PREFIX: &[u8] = b"DPAPI";
const KEY_LEN: usize = 32;
const TAG_LEN: usize = 16;

/// Why a secret could not be sealed or opened.
#[derive(Debug, thiserror::Error)]
pub enum SealError {
    /// There is no key, or none can be made.
    #[error("no key for secrets: {0}")]
    NoKey(&'static str),
    /// `Local State` exists but holds no usable key.
    #[error("Local State cannot be used: {0}")]
    LocalState(String),
    /// `Local State` could not be read or made.
    #[error("Local State cannot be read or written")]
    Io(#[from] io::Error),
    /// DPAPI failed, for example for data of another Windows account.
    #[error("Windows refused to protect or unprotect data")]
    Dpapi(#[from] windows::core::Error),
    /// The secret does not open with this key.
    #[error("the secret is damaged or was sealed with another key")]
    Damaged,
}

/// Seals and opens secrets. The store takes one so that tests can use a key of their own.
pub trait Sealer {
    /// Whether [`seal`](Sealer::seal) can work now. Without it secrets stay in memory only.
    fn available(&self) -> bool;
    /// Encrypts `plain`; every call gives a different result.
    fn seal(&self, plain: &[u8]) -> Result<Vec<u8>, SealError>;
    /// Undoes [`seal`](Sealer::seal).
    fn open(&self, sealed: &[u8]) -> Result<Vec<u8>, SealError>;
}

enum KeyState {
    NotRead,
    /// No `Local State` yet: one is made at the first seal.
    Missing,
    Ready(Box<LessSafeKey>),
    /// The file exists but gives no key. It is never replaced, so secrets stay unavailable.
    Unusable,
}

/// The sealer of Electron's `safeStorage`, with the key in `<data>\Local State`.
///
/// Rules (section 6): an existing `Local State` is never changed or deleted. One is created only
/// when it is missing, before the first secret. The file is read once, on first use, on the
/// calling thread: it is small and read at most once per run.
pub struct OsCrypt {
    local_state: Option<PathBuf>,
    key: RefCell<KeyState>,
}

impl OsCrypt {
    /// Uses `Local State` in the data folder.
    pub fn new(data_dir: &Path) -> Self {
        Self {
            local_state: Some(data_dir.join(crate::LOCAL_STATE)),
            key: RefCell::new(KeyState::NotRead),
        }
    }

    /// Uses a known key and no file: for tests and fixtures.
    pub fn from_key(key: [u8; KEY_LEN]) -> Self {
        let state = match aes_key(&key) {
            Ok(key) => KeyState::Ready(Box::new(key)),
            Err(_) => KeyState::Unusable,
        };
        Self {
            local_state: None,
            key: RefCell::new(state),
        }
    }

    fn load(&self) {
        if !matches!(*self.key.borrow(), KeyState::NotRead) {
            return;
        }
        let state = match &self.local_state {
            None => KeyState::Missing,
            Some(path) => match read_key(path) {
                Ok(Some(key)) => KeyState::Ready(Box::new(key)),
                Ok(None) => KeyState::Missing,
                Err(error) => {
                    tracing::warn!("secrets are unavailable: {error}");
                    KeyState::Unusable
                }
            },
        };
        *self.key.borrow_mut() = state;
    }

    /// Makes a key and writes a new `Local State` with it. Never replaces a file.
    fn create(&self) -> Result<(), SealError> {
        let path = self
            .local_state
            .as_ref()
            .ok_or(SealError::NoKey("no file"))?;
        let mut raw = [0u8; KEY_LEN];
        aws_lc_rs::rand::fill(&mut raw).map_err(|_| SealError::NoKey("no random numbers"))?;
        let key = aes_key(&raw)?;
        let mut wrapped = KEY_PREFIX.to_vec();
        wrapped.extend(dpapi::protect(&raw)?);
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
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                // Somebody else made one in the meantime: use theirs, never replace it.
                *self.key.borrow_mut() = KeyState::NotRead;
                self.load();
                return Ok(());
            }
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
        tracing::info!("made a new key for secrets");
        *self.key.borrow_mut() = KeyState::Ready(Box::new(key));
        Ok(())
    }
}

impl Sealer for OsCrypt {
    fn available(&self) -> bool {
        self.load();
        match *self.key.borrow() {
            KeyState::Ready(_) => true,
            KeyState::Missing => self.local_state.is_some(),
            KeyState::NotRead | KeyState::Unusable => false,
        }
    }

    fn seal(&self, plain: &[u8]) -> Result<Vec<u8>, SealError> {
        self.load();
        if matches!(*self.key.borrow(), KeyState::Missing) {
            self.create()?;
        }
        match &*self.key.borrow() {
            KeyState::Ready(key) => seal_with(key, plain),
            KeyState::Missing | KeyState::NotRead => Err(SealError::NoKey("no Local State")),
            KeyState::Unusable => Err(SealError::NoKey("Local State has no usable key")),
        }
    }

    fn open(&self, sealed: &[u8]) -> Result<Vec<u8>, SealError> {
        if !sealed.starts_with(PREFIX) {
            // Chromium before version 80 wrapped each secret with DPAPI itself; it still opens
            // those, so this does too.
            return Ok(dpapi::unprotect(sealed)?);
        }
        self.load();
        match &*self.key.borrow() {
            KeyState::Ready(key) => open_with(key, sealed),
            KeyState::Missing | KeyState::NotRead => Err(SealError::NoKey("no Local State")),
            KeyState::Unusable => Err(SealError::NoKey("Local State has no usable key")),
        }
    }
}

fn aes_key(raw: &[u8]) -> Result<LessSafeKey, SealError> {
    let key = UnboundKey::new(&AES_256_GCM, raw).map_err(|_| SealError::Damaged)?;
    Ok(LessSafeKey::new(key))
}

/// `Ok(None)` when there is no file. A file without a usable key is an error.
fn read_key(path: &Path) -> Result<Option<LessSafeKey>, SealError> {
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
    aes_key(&raw).map(Some)
}

fn seal_with(key: &LessSafeKey, plain: &[u8]) -> Result<Vec<u8>, SealError> {
    let mut nonce = [0u8; NONCE_LEN];
    aws_lc_rs::rand::fill(&mut nonce).map_err(|_| SealError::NoKey("no random numbers"))?;
    let mut body = plain.to_vec();
    key.seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce), Aad::empty(), &mut body)
        .map_err(|_| SealError::Damaged)?;
    let mut sealed = Vec::with_capacity(PREFIX.len() + NONCE_LEN + body.len());
    sealed.extend_from_slice(PREFIX);
    sealed.extend_from_slice(&nonce);
    sealed.extend(body);
    Ok(sealed)
}

fn open_with(key: &LessSafeKey, sealed: &[u8]) -> Result<Vec<u8>, SealError> {
    let rest = sealed.get(PREFIX.len()..).ok_or(SealError::Damaged)?;
    if rest.len() < NONCE_LEN + TAG_LEN {
        return Err(SealError::Damaged);
    }
    let (nonce, body) = rest.split_at(NONCE_LEN);
    let nonce = Nonce::try_assume_unique_for_key(nonce).map_err(|_| SealError::Damaged)?;
    let mut body = body.to_vec();
    let plain = key
        .open_in_place(nonce, Aad::empty(), &mut body)
        .map_err(|_| SealError::Damaged)?;
    Ok(plain.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sealed_form_is_prefix_nonce_ciphertext_tag() {
        let sealer = OsCrypt::from_key([7; 32]);
        let sealed = sealer.seal(b"secret").unwrap();
        assert!(sealed.starts_with(b"v10"));
        assert_eq!(sealed.len(), 3 + 12 + 6 + 16);
        assert_eq!(sealer.open(&sealed).unwrap(), b"secret");
        let other = sealer.seal(b"secret").unwrap();
        assert_ne!(sealed, other, "every seal has its own nonce");
    }

    /// A `Local State` that appears after the first look is used or left alone, never replaced.
    #[test]
    fn a_local_state_made_by_somebody_else_meanwhile_survives() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = std::env::temp_dir().join(format!("farscreen-seal-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("Local State");
        let _ = fs::remove_file(&path);

        let sealer = OsCrypt::new(&dir);
        assert!(sealer.available(), "missing: one can be made");
        fs::write(&path, "made by somebody else").unwrap();
        assert!(sealer.seal(b"x").is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "made by somebody else");

        let sealer = OsCrypt::new(&dir);
        fs::remove_file(&path).unwrap();
        assert!(sealer.available());
        fs::write(&path, "held open").unwrap();
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        assert!(sealer.seal(b"x").is_err());
        drop(held);
        assert_eq!(fs::read_to_string(&path).unwrap(), "held open");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn damaged_or_foreign_secrets_do_not_open() {
        let sealer = OsCrypt::from_key([7; 32]);
        let mut sealed = sealer.seal(b"secret").unwrap();
        assert!(OsCrypt::from_key([8; 32]).open(&sealed).is_err());
        let last = sealed.len() - 1;
        sealed[last] ^= 1;
        assert!(sealer.open(&sealed).is_err());
        assert!(sealer.open(b"v10short").is_err());
    }
}
