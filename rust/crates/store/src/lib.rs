//! Settings file, stored secrets and the lock file.
//!
//! - [`JsonStore`]: `farscreen.json` in the data folder, in the form Electron versions read and
//!   write (ARCHITECTURE.md section 6), saved a little after each change.
//! - [`OsCrypt`]: seals secrets like Electron's `safeStorage` on Windows, with the key in
//!   `Local State`, so both versions can open what the other sealed.
//! - [`LockFile`]: `<data>\lockfile`, held while the program runs so that an Electron copy and
//!   this one never use the same folder at once.
//!
//! `unsafe` is only allowed in the small DPAPI module.

#![deny(unsafe_code)]
#![deny(clippy::await_holding_refcell_ref)]

mod dpapi;
mod file;
mod json_store;
mod lock;
mod seal;

pub use json_store::{DEBOUNCE, JsonStore, StoreOptions};
pub use lock::LockFile;
pub use seal::{OsCrypt, SealError, Sealer};

/// Name of the settings file inside the data folder.
pub const FILE_NAME: &str = "farscreen.json";
/// Name of the file that holds the key for secrets, shared with Electron.
pub const LOCAL_STATE: &str = "Local State";
