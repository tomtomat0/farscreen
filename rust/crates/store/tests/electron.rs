//! Files of Electron 45 read and written back, in both directions.
//!
//! `data/electron45` was made by `tests/electron-store.cjs --mode=make`: Electron 45.8.1 from
//! `node_modules`, with its own `--user-data-dir` in a temp folder, ran the real `JsonStore` of
//! `src/main/shell/store.ts` with `safeStorage`. `key.hex` is the AES key of that throwaway
//! `Local State`, unwrapped once with DPAPI, so the secrets open on any computer. The `Local State`
//! itself only opens for the Windows account that made it, hence the ignored test.
//!
//! The tests that start Electron are ignored without it: run them with
//! `cargo test -p farscreen-store -- --ignored` after `npm install`. They are for Windows: on
//! Linux Electron keeps its key in the desktop's keyring, and no Electron version was released.

mod common;

use common::{open_with, read_json};
use farscreen_core::testing::TempFolder;
use farscreen_core::{PinnedReceiver, Store, StoredCredential};
use farscreen_model::{QualityPreset, ReceiverFamily, Theme};
use farscreen_store::OsCrypt;
#[cfg(windows)]
use farscreen_store::{JsonStore, LockFile};
#[cfg(windows)]
use serde_json::Value;
use serde_json::json;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::process::{Command, Stdio};
use std::rc::Rc;
#[cfg(windows)]
use std::time::Duration;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data/electron45")
        .join(name)
}

fn fixture_key() -> [u8; 32] {
    let hex = fs::read_to_string(fixture("key.hex")).unwrap();
    let bytes: Vec<u8> = (0..64)
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex.trim()[i..i + 2], 16).unwrap())
        .collect();
    bytes.try_into().unwrap()
}

/// A copy of the fixture's `farscreen.json` (and `Local State` if asked) in a temp folder.
fn copy_fixture(with_local_state: bool) -> TempFolder {
    let temp = TempFolder::new();
    fs::copy(
        fixture("farscreen.json"),
        temp.path().join("farscreen.json"),
    )
    .unwrap();
    if with_local_state {
        fs::copy(fixture("Local State"), temp.path().join("Local State")).unwrap();
    }
    temp
}

fn airplay_credential() -> StoredCredential {
    StoredCredential {
        password: Some("hunter2 ünïcode".into()),
        pairing: Some(BTreeMap::from([
            ("ltsk".into(), "c2VjcmV0LWx0c2s=".into()),
            ("ltpk".into(), "cHVibGlj".into()),
        ])),
    }
}

fn password(text: &str) -> StoredCredential {
    StoredCredential {
        password: Some(text.into()),
        pairing: None,
    }
}

fn check_fixture_contents(store: &dyn Store) {
    let settings = store.settings();
    assert_eq!(settings.device_name, "Studio");
    assert_eq!(settings.quality, QualityPreset::Sharp);
    assert_eq!(settings.underscan_percent, 2.5);
    assert_eq!(settings.server_port, 4811);
    assert!(!settings.remote_enabled);
    assert_eq!(settings.theme, Theme::Dark);
    assert_eq!(settings.panel_shortcut, "Alt+F9");

    assert_eq!(
        store.credential("airplay:AA:BB"),
        Some(airplay_credential())
    );
    assert_eq!(store.credential("raop:CC"), Some(password("speaker-pw")));
    assert_eq!(
        store.credential("remote.pairing"),
        Some(password(&"k".repeat(43)))
    );
    assert_eq!(store.credential("none"), None);

    let pinned: Vec<PinnedReceiver> = store.pinned();
    assert_eq!(pinned.len(), 2);
    assert_eq!(pinned[0].address, "192.168.1.50");
    let tv = &pinned[0].receivers[0];
    assert_eq!(
        (tv.id.as_str(), tv.family),
        ("dlna:uuid-1", ReceiverFamily::Dlna)
    );
    assert_eq!((tv.port, tv.last_seen), (1400, 1_766_000_000_123));
    assert_eq!(pinned[1].address, "tv.local");
    assert!(pinned[1].receivers.is_empty());

    assert_eq!(store.value("launchedBefore"), Some(json!(true)));
    assert_eq!(store.value("airplay.senderId"), Some(json!("A1B2C3D4E5F6")));
    let nested = json!({"list": [1, 2.5, "x", null, true, {"deep": {}}], "ünï": "cödé"});
    assert_eq!(store.value("nested"), Some(nested));
}

#[tokio::test(flavor = "local")]
async fn a_file_written_by_electron_45_is_read() {
    let temp = copy_fixture(false);
    let file = temp.path().join("farscreen.json");
    let store = open_with(&file, Rc::new(OsCrypt::from_key(fixture_key())));
    check_fixture_contents(&*store);
}

#[tokio::test(flavor = "local")]
async fn a_file_written_by_electron_45_is_written_back_with_the_same_meaning() {
    let temp = copy_fixture(false);
    let file = temp.path().join("farscreen.json");
    let before = read_json(&file);
    let store = open_with(&file, Rc::new(OsCrypt::from_key(fixture_key())));
    store.set_value("fromRust", Some(json!({"n": 1})));
    store.flush().await.unwrap();

    let mut after = read_json(&file);
    assert_eq!(after["values"]["fromRust"], json!({"n": 1}));
    after["values"].as_object_mut().unwrap().remove("fromRust");
    assert_eq!(after, before, "nothing else changed, secrets included");

    // And a second store, as after a restart, reads all of it again.
    let again = open_with(&file, Rc::new(OsCrypt::from_key(fixture_key())));
    check_fixture_contents(&*again);
}

#[tokio::test(flavor = "local")]
async fn secrets_sealed_here_open_with_the_key_of_electron() {
    let temp = copy_fixture(false);
    let file = temp.path().join("farscreen.json");
    let store = open_with(&file, Rc::new(OsCrypt::from_key(fixture_key())));
    store.set_credential("rust:1", Some(password("from rust")));
    store.flush().await.unwrap();
    let again = open_with(&file, Rc::new(OsCrypt::from_key(fixture_key())));
    assert_eq!(again.credential("rust:1"), Some(password("from rust")));
    let sealed = read_json(&file)["credentials"]["rust:1"].clone();
    assert!(
        sealed.as_str().unwrap().starts_with("djEw"),
        "base64 of v10"
    );
}

#[cfg(windows)]
#[tokio::test(flavor = "local")]
#[ignore = "needs the Windows account that made the fixture"]
async fn the_local_state_of_electron_45_gives_its_key() {
    let temp = copy_fixture(true);
    let store = JsonStore::open(temp.path(), "Desk");
    check_fixture_contents(&*store);
}

// ---- with Electron itself ------------------------------------------------------------------------

#[cfg(windows)]
fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

/// Runs the helper script in Electron with its own data folder and returns its one JSON line.
#[cfg(windows)]
fn electron(data_dir: &Path, args: &[&str]) -> Value {
    let exe = repo().join("node_modules/electron/dist/electron.exe");
    assert!(exe.exists(), "run npm install first: {}", exe.display());
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/electron-store.cjs");
    let output = Command::new(exe)
        .arg(script)
        .arg(format!("--user-data-dir={}", data_dir.display()))
        .arg(format!("--repo={}", repo().display()))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    let line = text
        .lines()
        .find(|l| l.starts_with('{'))
        .unwrap_or_else(|| panic!("no answer from Electron: {text}"));
    let answer: Value = serde_json::from_str(line).unwrap();
    assert!(answer.get("error").is_none(), "{answer}");
    answer
}

#[cfg(windows)]
async fn write_for_electron(data_dir: &Path) {
    let store = JsonStore::open(data_dir, "Desk");
    store.set_credential("rust:1", Some(password("sealed by rust")));
    store.set_value("fromRust", Some(json!([1, "two"])));
    store.flush().await.unwrap();
}

#[cfg(windows)]
#[tokio::test(flavor = "local")]
#[ignore = "needs Electron 45 from node_modules"]
async fn electron_45_reads_what_was_written_here_with_its_own_local_state() {
    let temp = copy_fixture(true);
    write_for_electron(temp.path()).await;
    let ids = "--ids=airplay:AA:BB,rust:1";
    let read = electron(temp.path(), &["--mode=read", ids]);
    assert_eq!(
        read["credentials"]["rust:1"],
        json!({"password": "sealed by rust"})
    );
    assert_eq!(
        read["credentials"]["airplay:AA:BB"]["password"],
        "hunter2 ünïcode"
    );
    assert_eq!(read["values"]["fromRust"], json!([1, "two"]));
    assert_eq!(read["values"]["nested"]["ünï"], "cödé");
    assert_eq!(read["settings"]["deviceName"], "Studio");
    assert_eq!(read["pinned"][0]["receivers"][0]["id"], "dlna:uuid-1");
}

#[cfg(windows)]
#[tokio::test(flavor = "local")]
#[ignore = "needs Electron 45 from node_modules"]
async fn electron_45_reads_what_was_written_here_with_a_local_state_made_here() {
    let temp = TempFolder::new();
    write_for_electron(temp.path()).await;
    let read = electron(temp.path(), &["--mode=read", "--ids=rust:1"]);
    assert_eq!(
        read["credentials"]["rust:1"],
        json!({"password": "sealed by rust"})
    );
    assert_eq!(read["values"]["fromRust"], json!([1, "two"]));
    assert_eq!(
        read["settings"]["deviceName"], "Desk",
        "'' became its computer name"
    );
}

#[cfg(windows)]
#[test]
#[ignore = "needs Electron 45 from node_modules"]
fn electron_45_does_not_start_while_the_lock_file_is_held() {
    let temp = TempFolder::new();
    let lock = LockFile::try_acquire(temp.path()).unwrap();
    assert_eq!(electron(temp.path(), &["--mode=lock"])["lock"], false);
    lock.release();
    assert!(!temp.path().join("lockfile").exists(), "deleted on close");
    assert_eq!(electron(temp.path(), &["--mode=lock"])["lock"], true);
}

#[cfg(windows)]
#[test]
#[ignore = "needs Electron 45 from node_modules"]
fn the_lock_file_is_refused_while_electron_45_runs() {
    let temp = TempFolder::new();
    let exe = repo().join("node_modules/electron/dist/electron.exe");
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/electron-store.cjs");
    let mut child = Command::new(exe)
        .arg(script)
        .arg(format!("--user-data-dir={}", temp.path().display()))
        .args(["--mode=lock", "--hold=6000"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // Wait until Electron has made its lock file.
    let lockfile = temp.path().join("lockfile");
    for _ in 0..100 {
        if lockfile.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(lockfile.exists(), "Electron made no lock file");
    assert!(LockFile::try_acquire(temp.path()).is_err());
    let waited = LockFile::acquire(temp.path(), Duration::from_secs(20));
    child.wait().unwrap();
    assert!(waited.is_ok(), "free once Electron has ended");
}
