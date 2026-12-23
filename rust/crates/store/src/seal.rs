//! Secrets in the form of Electron's `safeStorage` on Windows (Chromium's OSCrypt).
//!
//! A sealed secret is `v10`, a 12-byte nonce, the ciphertext and a 16-byte tag: AES-256-GCM. The
//! key is in `Local State` at `os_crypt.encrypted_key`: base64 of `DPAPI` followed by the key
//! wrapped with `CryptProtectData`. Electron and this crate open each other's secrets.
//!
//! On Linux the sealed form is the same, and the key is in a file of its own, `secret.key`.

#[cfg(target_os = "linux")]
#[path = "seal/linux.rs"]
mod key_file;
#[cfg(windows)]
#[path = "seal/windows.rs"]
mod key_file;

use aws_lc_rs::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use std::cell::RefCell;
use std::io;
use std::path::{Path, PathBuf};

const PREFIX: &[u8] = b"v10";
const KEY_LEN: usize = 32;
const TAG_LEN: usize = 16;

/// Why a secret could not be sealed or opened.
#[derive(Debug, thiserror::Error)]
pub enum SealError {
    /// There is no key, or none can be made.
    #[error("no key for secrets: {0}")]
    NoKey(&'static str),
    /// `Local State` exists but holds no usable key.
    #[cfg(windows)]
    #[error("Local State cannot be used: {0}")]
    LocalState(String),
    /// `secret.key` exists but holds no usable key.
    #[cfg(target_os = "linux")]
    #[error("secret.key cannot be used: {0}")]
    KeyFile(String),
    /// The file with the key could not be read or made.
    #[cfg_attr(windows, error("Local State cannot be read or written"))]
    #[cfg_attr(not(windows), error("secret.key cannot be read or written"))]
    Io(#[from] io::Error),
    /// DPAPI failed, for example for data of another Windows account.
    #[cfg(windows)]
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
    /// No file with a key yet: one is made at the first seal.
    Missing,
    Ready(Box<LessSafeKey>),
    /// The file exists but gives no key. It is never replaced, so secrets stay unavailable.
    Unusable,
}

/// The sealer of Electron's `safeStorage`, with the key in `<data>\Local State`, on Linux in
/// `<data>/secret.key`.
///
/// Rules (section 6): an existing file is never replaced or deleted. One is created only
/// when it is missing, before the first secret. The file is read once, on first use, on the
/// calling thread: it is small and read at most once per run.
pub struct OsCrypt {
    key_file: Option<PathBuf>,
    key: RefCell<KeyState>,
}

impl OsCrypt {
    /// Uses `Local State` in the data folder, on Linux `secret.key`.
    pub fn new(data_dir: &Path) -> Self {
        Self {
            key_file: Some(data_dir.join(key_file::FILE)),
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
            key_file: None,
            key: RefCell::new(state),
        }
    }

    fn load(&self) {
        if !matches!(*self.key.borrow(), KeyState::NotRead) {
            return;
        }
        let state = match &self.key_file {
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

    /// Makes a key and a new file with it. Never replaces a file.
    fn create(&self) -> Result<(), SealError> {
        let path = self.key_file.as_ref().ok_or(SealError::NoKey("no file"))?;
        let mut raw = [0u8; KEY_LEN];
        aws_lc_rs::rand::fill(&mut raw).map_err(|_| SealError::NoKey("no random numbers"))?;
        let key = aes_key(&raw)?;
        if !key_file::create(path, &raw)? {
            // Somebody else made one in the meantime: use theirs, never replace it.
            *self.key.borrow_mut() = KeyState::NotRead;
            self.load();
            return Ok(());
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
            KeyState::Missing => self.key_file.is_some(),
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
            KeyState::Missing | KeyState::NotRead => Err(SealError::NoKey(key_file::NO_FILE)),
            KeyState::Unusable => Err(SealError::NoKey(key_file::NO_USABLE_KEY)),
        }
    }

    fn open(&self, sealed: &[u8]) -> Result<Vec<u8>, SealError> {
        if !sealed.starts_with(PREFIX) {
            return key_file::open_unprefixed(sealed);
        }
        self.load();
        match &*self.key.borrow() {
            KeyState::Ready(key) => open_with(key, sealed),
            KeyState::Missing | KeyState::NotRead => Err(SealError::NoKey(key_file::NO_FILE)),
            KeyState::Unusable => Err(SealError::NoKey(key_file::NO_USABLE_KEY)),
        }
    }
}

fn aes_key(raw: &[u8]) -> Result<LessSafeKey, SealError> {
    let key = UnboundKey::new(&AES_256_GCM, raw).map_err(|_| SealError::Damaged)?;
    Ok(LessSafeKey::new(key))
}

/// `Ok(None)` when there is no file. A file without a usable key is an error.
fn read_key(path: &Path) -> Result<Option<LessSafeKey>, SealError> {
    key_file::read(path)?.map(|raw| aes_key(&raw)).transpose()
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
    use std::fs;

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
    #[cfg(windows)]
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

    /// The same for `secret.key`, also when it cannot be read: a folder in its place gives an
    /// error to every user, root included.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_key_file_made_by_somebody_else_meanwhile_survives() {
        let dir = std::env::temp_dir().join(format!("farscreen-seal-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("secret.key");

        let sealer = OsCrypt::new(&dir);
        assert!(sealer.available(), "missing: one can be made");
        fs::write(&path, "made by somebody else").unwrap();
        assert!(sealer.seal(b"x").is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "made by somebody else");

        // A usable one is used.
        fs::remove_file(&path).unwrap();
        let sealer = OsCrypt::new(&dir);
        assert!(sealer.available());
        fs::write(&path, [9; KEY_LEN]).unwrap();
        let sealed = sealer.seal(b"x").unwrap();
        assert_eq!(OsCrypt::from_key([9; 32]).open(&sealed).unwrap(), b"x");

        // Root reads it all the same.
        let locked = <fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o0);
        fs::set_permissions(&path, locked).unwrap();
        if fs::read(&path).is_err() {
            assert!(!OsCrypt::new(&dir).available(), "there, but not readable");
            assert!(OsCrypt::new(&dir).seal(b"x").is_err());
        }

        fs::remove_file(&path).unwrap();
        let sealer = OsCrypt::new(&dir);
        assert!(sealer.available());
        fs::create_dir(&path).unwrap();
        assert!(sealer.seal(b"x").is_err());
        assert!(!OsCrypt::new(&dir).available(), "there, but not readable");
        assert!(path.is_dir());
        assert_eq!(
            fs::read_dir(&dir).unwrap().count(),
            1,
            "no temp file is left"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Many at once: one file, complete, and every sealer uses its key.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_key_file_made_by_many_at_once_is_one_file() {
        let dir = std::env::temp_dir().join(format!("farscreen-seals-{}", std::process::id()));
        let start = std::sync::Barrier::new(8);
        let sealed: Vec<Vec<u8>> = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        let sealer = OsCrypt::new(&dir);
                        assert!(sealer.available());
                        start.wait();
                        sealer.seal(b"x").unwrap()
                    })
                })
                .collect();
            threads.into_iter().map(|t| t.join().unwrap()).collect()
        });
        let later = OsCrypt::new(&dir);
        for sealed in &sealed {
            assert_eq!(later.open(sealed).unwrap(), b"x");
        }
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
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
