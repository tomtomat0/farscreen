//! Helpers shared by the test files.

#![allow(dead_code)]

use farscreen_store::{JsonStore, SealError, Sealer, StoreOptions};
use serde_json::Value;
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

/// Like `fakeEncryptor` of `test/shell/store.test.ts`: XOR with 0x5a, switchable.
pub struct Flip(pub Rc<Cell<bool>>);

impl Flip {
    pub fn on() -> Rc<Self> {
        Rc::new(Self(Rc::new(Cell::new(true))))
    }
    pub fn sharing(state: &Rc<Cell<bool>>) -> Rc<Self> {
        Rc::new(Self(state.clone()))
    }
}

impl Sealer for Flip {
    fn available(&self) -> bool {
        self.0.get()
    }
    fn seal(&self, plain: &[u8]) -> Result<Vec<u8>, SealError> {
        Ok(plain.iter().map(|b| b ^ 0x5a).collect())
    }
    fn open(&self, sealed: &[u8]) -> Result<Vec<u8>, SealError> {
        Ok(sealed.iter().map(|b| b ^ 0x5a).collect())
    }
}

/// `<dir>\sub\farscreen.json`, as in the TypeScript tests: the folder does not exist yet.
pub fn file_in(dir: &Path) -> PathBuf {
    dir.join("sub").join("farscreen.json")
}

pub fn open_with(file: &Path, sealer: Rc<dyn Sealer>) -> Rc<JsonStore> {
    JsonStore::with_options(StoreOptions {
        file: file.to_owned(),
        computer_name: "Desk".into(),
        sealer,
        debounce: Duration::from_millis(10),
    })
}

pub fn open(file: &Path) -> Rc<JsonStore> {
    open_with(file, Flip::on())
}

pub fn read_json(file: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap()
}

pub fn read_text(file: &Path) -> String {
    std::fs::read_to_string(file).unwrap()
}
