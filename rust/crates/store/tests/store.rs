//! Cases of `test/shell/store.test.ts`, same names, plus what section 6 adds.
//!
//! Not ported:
//! - "returned objects are copies": every getter returns an owned value or an `Rc<Settings>`,
//!   which cannot be changed through it, so the compiler already enforces it.
//! - "shortcut validation" and "defaults are themselves valid": they test model, whose golden
//!   tests (`model/tests/golden.rs`, `golden/settings.json`) cover both.
//! - "the factory works without Electron" became "a new Local State is made once": there is no
//!   Electron to be without, the question is whether secrets work in a fresh data folder.

mod common;

use common::{Flip, file_in, open, open_with, read_json, read_text};
use farscreen_core::testing::{TempFolder, drain};
use farscreen_core::{Store, StoredCredential};
use farscreen_model::{FrameRate, QualityPreset, SettingsKey, SettingsPatch};
use farscreen_store::{JsonStore, OsCrypt};
use serde_json::{Value, json};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::fs;
use std::rc::Rc;
use std::time::Duration;

fn patch(value: Value) -> SettingsPatch {
    SettingsPatch(value)
}

fn password(text: &str) -> StoredCredential {
    StoredCredential {
        password: Some(text.into()),
        pairing: None,
    }
}

fn files_in(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// Ported with one difference: the contract refuses a patch with an unusable value as a whole
/// (as `settings.update` did before it reached the TypeScript store), so the bad values are
/// tried on their own first.
#[tokio::test(flavor = "local")]
async fn settings_survive_a_restart_and_only_valid_values_are_taken() {
    let temp = TempFolder::new();
    let file = file_in(temp.path());
    let store = open(&file);
    let mut events = store.events().subscribe();
    let bad = json!({"quality": "sharp", "frameRate": 24, "serverPort": 80, "bogus": 1});
    assert!(store.update_settings(patch(bad)).is_err());
    assert_eq!(
        store.settings().quality,
        QualityPreset::Auto,
        "nothing taken"
    );
    assert!(drain(&mut events).is_empty());

    let good = json!({"quality": "sharp", "underscanPercent": 99, "bogus": 1});
    store.update_settings(patch(good)).unwrap();
    let seen = drain(&mut events);
    assert_eq!(seen.len(), 1);
    assert_eq!(
        &*seen[0].changed,
        &[SettingsKey::Quality, SettingsKey::UnderscanPercent]
    );
    store
        .update_settings(patch(json!({"quality": "sharp"})))
        .unwrap();
    assert!(drain(&mut events).is_empty(), "no event without a change");
    store.flush().await.unwrap();

    let again = open(&file);
    let settings = again.settings();
    assert_eq!(settings.quality, QualityPreset::Sharp);
    assert_eq!(settings.underscan_percent, 10.0);
    assert_eq!(settings.frame_rate, FrameRate::Fps30);
    assert_eq!(settings.server_port, 0);
    assert!(!read_text(&file).contains("bogus"));
    assert_eq!(
        files_in(file.parent().unwrap()),
        ["farscreen.json"],
        "no temp file left"
    );
}

#[tokio::test(flavor = "local")]
async fn settings_that_were_removed_are_ignored_when_read_back_and_dropped_when_written() {
    let temp = TempFolder::new();
    let file = file_in(temp.path());
    let seed = open(&file);
    seed.set_value("x", Some(json!(1)));
    seed.flush().await.unwrap();
    let mut old = read_json(&file);
    old["settings"]["showCursor"] = json!(false);
    old["settings"]["castRealtimeExperiment"] = json!(true);
    old["settings"]["quality"] = json!("sharp");
    fs::write(&file, old.to_string()).unwrap();

    let store = open(&file);
    assert_eq!(store.settings().quality, QualityPreset::Sharp);
    let as_json = serde_json::to_value(&*store.settings()).unwrap();
    assert!(as_json.get("showCursor").is_none() && as_json.get("castRealtimeExperiment").is_none());
    let mut events = store.events().subscribe();
    let removed = json!({"showCursor": true, "castRealtimeExperiment": false});
    store.update_settings(patch(removed)).unwrap();
    assert!(
        drain(&mut events).is_empty(),
        "nothing changes, so nothing restarts"
    );
    store
        .update_settings(patch(json!({"quality": "max"})))
        .unwrap();
    store.flush().await.unwrap();
    let text = read_text(&file);
    assert!(!text.contains("showCursor") && !text.contains("castRealtimeExperiment"));
}

#[tokio::test(flavor = "local")]
async fn device_name_falls_back_to_the_computer_name() {
    let temp = TempFolder::new();
    let file = file_in(temp.path());
    let store = open(&file);
    assert_eq!(store.settings().device_name, "Desk");
    store
        .update_settings(patch(json!({"deviceName": "  Studio\n PC "})))
        .unwrap();
    assert_eq!(store.settings().device_name, "Studio  PC");
    store
        .update_settings(patch(json!({"deviceName": "   "})))
        .unwrap();
    assert_eq!(store.settings().device_name, "Desk");
    store.flush().await.unwrap();
    assert_eq!(read_json(&file)["settings"]["deviceName"], "");
}

#[tokio::test(flavor = "local")]
async fn writes_are_debounced_and_happen_on_their_own() {
    let temp = TempFolder::new();
    let file = file_in(temp.path());
    let store = open(&file);
    store.set_value("a", Some(json!(1)));
    assert!(!file.exists());
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(open(&file).value("a"), Some(json!(1)));
}

#[tokio::test(flavor = "local")]
async fn a_damaged_file_is_kept_aside_and_defaults_are_used() {
    let temp = TempFolder::new();
    let file = file_in(temp.path());
    let first = open(&file);
    first
        .update_settings(patch(json!({"quality": "max"})))
        .unwrap();
    first.flush().await.unwrap();
    fs::write(&file, r#"{"settings": {"quality": "ma"#).unwrap();

    let store = open(&file);
    assert_eq!(store.settings().quality, QualityPreset::Auto);
    let mut bad = file.clone().into_os_string();
    bad.push(".bad");
    assert_eq!(
        fs::read_to_string(bad).unwrap(),
        r#"{"settings": {"quality": "ma"#
    );
    store
        .update_settings(patch(json!({"quality": "balanced"})))
        .unwrap();
    store.flush().await.unwrap();
    assert_eq!(open(&file).settings().quality, QualityPreset::Balanced);
}

/// Such a file is there after one start as root. The next save would replace it.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "local")]
async fn a_file_that_cannot_be_read_is_kept_too() {
    let folder = TempFolder::new();
    let file = folder.path().join("farscreen.json");
    // Nobody can read this one, not even whoever runs the tests as root.
    fs::create_dir(&file).unwrap();
    let store = JsonStore::open(folder.path(), "PC");
    let bad = folder.path().join("farscreen.json.bad");
    assert_eq!(store.set_aside(), Some(&*bad));
    assert!(bad.is_dir() && !file.exists());
    store
        .update_settings(patch(json!({"remoteInputEnabled": true})))
        .unwrap();
    store.flush().await.unwrap();
    assert!(file.is_file() && bad.is_dir());
    assert_eq!(JsonStore::open(folder.path(), "PC").set_aside(), None);
}

#[tokio::test(flavor = "local")]
async fn valid_json_of_the_wrong_shape_does_not_crash() {
    let temp = TempFolder::new();
    let file = file_in(temp.path());
    let seed = open(&file);
    seed.set_value("x", Some(json!(1)));
    seed.flush().await.unwrap();
    for text in [
        "[]",
        "null",
        r#"{"settings":[],"credentials":4,"pinned":{"a":1},"values":[]}"#,
        r#"{"pinned":[null,{"address":"tv","receivers":[{},1]}]}"#,
    ] {
        fs::write(&file, text).unwrap();
        let store = open(&file);
        assert_eq!(store.settings().quality, QualityPreset::Auto, "{text}");
        assert_eq!(store.value("x"), None, "{text}");
        for pinned in store.pinned() {
            assert!(pinned.receivers.is_empty(), "{text}");
        }
    }
}

#[tokio::test(flavor = "local")]
async fn credentials_are_encrypted_on_disk_and_can_be_removed() {
    let temp = TempFolder::new();
    let file = file_in(temp.path());
    let store = open(&file);
    let credential = StoredCredential {
        password: Some("hunter2-secret".into()),
        pairing: Some(BTreeMap::from([("key".into(), "topsecretkey".into())])),
    };
    store.set_credential("airplay:1", Some(credential.clone()));
    store.flush().await.unwrap();
    let text = read_text(&file);
    assert!(!text.contains("hunter2") && !text.contains("topsecret"));

    let again = open(&file);
    assert_eq!(again.credential("airplay:1"), Some(credential));
    assert_eq!(again.credential("airplay:2"), None);
    again.set_credential("airplay:1", None);
    again.flush().await.unwrap();
    assert_eq!(open(&file).credential("airplay:1"), None);
}

#[tokio::test(flavor = "local")]
async fn without_encryption_nothing_secret_reaches_the_disk_and_nothing_stored_is_lost() {
    let temp = TempFolder::new();
    let file = file_in(temp.path());
    let state = Rc::new(Cell::new(true));
    let store = open_with(&file, Flip::sharing(&state));
    store.set_credential("a", Some(password("first-secret")));
    store.flush().await.unwrap();

    state.set(false);
    let locked = open_with(&file, Flip::sharing(&state));
    assert_eq!(locked.credential("a"), None);
    locked.set_credential("b", Some(password("second-secret")));
    assert_eq!(locked.credential("b"), Some(password("second-secret")));
    locked.flush().await.unwrap();
    assert!(!read_text(&file).contains("secret"));

    state.set(true);
    let open_again = open_with(&file, Flip::sharing(&state));
    assert_eq!(open_again.credential("a"), Some(password("first-secret")));
}

#[tokio::test(flavor = "local")]
async fn a_reset_keeps_the_port_the_remote_switch_and_start_at_sign_in() {
    let temp = TempFolder::new();
    let store = open(&file_in(temp.path()));
    let before = json!({"serverPort": 4811, "remoteEnabled": false, "remoteInputEnabled": true,
        "launchAtLogin": true, "quality": "sharp", "deviceName": "Studio"});
    store.update_settings(patch(before)).unwrap();
    let mut events = store.events().subscribe();
    store.reset_settings();
    let s = store.settings();
    // A changed port would stop every session and move the addresses; an enabled remote would
    // let paired phones back in.
    assert_eq!(
        (s.server_port, s.remote_enabled, s.launch_at_login),
        (4811, false, true)
    );
    assert_eq!(s.quality, QualityPreset::Auto);
    assert!(!s.remote_input_enabled);
    assert_eq!(s.device_name, "Desk");
    let seen = drain(&mut events);
    assert_eq!(seen.len(), 1);
    for key in [
        SettingsKey::ServerPort,
        SettingsKey::RemoteEnabled,
        SettingsKey::LaunchAtLogin,
    ] {
        assert!(!seen[0].changed.contains(&key), "{key:?}");
    }
}

// ---- beyond the TypeScript cases ----------------------------------------------------------------

#[tokio::test(flavor = "local")]
async fn a_value_set_to_none_is_gone_from_the_file() {
    let temp = TempFolder::new();
    let file = file_in(temp.path());
    let store = open(&file);
    store.set_value("server.pairingKey", Some(json!("plain-text-key")));
    store.set_value("kept", Some(json!([1, 2])));
    store.flush().await.unwrap();
    assert_eq!(
        read_json(&file)["values"]["server.pairingKey"],
        "plain-text-key"
    );

    let again = open(&file);
    again.set_value("server.pairingKey", None);
    again.flush().await.unwrap();
    let text = read_text(&file);
    assert!(!text.contains("server.pairingKey") && !text.contains("plain-text-key"));
    assert_eq!(read_json(&file)["values"], json!({"kept": [1, 2]}));
    assert_eq!(open(&file).value("server.pairingKey"), None);
}

#[tokio::test(flavor = "local")]
async fn unknown_top_level_fields_are_written_back() {
    let temp = TempFolder::new();
    let file = file_in(temp.path());
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    let future = json!({"version": 1, "settings": {"quality": "max"}, "credentials": {},
        "pinned": [], "values": {}, "addedLater": {"a": [1, "b"]}});
    fs::write(&file, future.to_string()).unwrap();
    let store = open(&file);
    store.set_value("x", Some(json!(true)));
    store.flush().await.unwrap();
    let written = read_json(&file);
    assert_eq!(written["addedLater"], json!({"a": [1, "b"]}));
    assert_eq!(written["version"], 1);
    assert_eq!(written["settings"]["quality"], "max");
    assert_eq!(written["values"]["x"], true);
}

#[tokio::test(flavor = "local")]
async fn flushes_and_debounced_writes_never_overlap() {
    let temp = TempFolder::new();
    let file = file_in(temp.path());
    let store = open(&file);
    let mut flushes = Vec::new();
    for i in 0..20 {
        store.set_value("n", Some(json!(i)));
        if i % 3 == 0 {
            // Started now, so they run while later changes and writes happen.
            flushes.push(tokio::task::spawn_local(store.flush()));
        }
        if i % 7 == 0 {
            tokio::time::sleep(Duration::from_millis(12)).await;
        }
    }
    for flush in flushes {
        flush.await.unwrap().unwrap();
    }
    store.flush().await.unwrap();
    assert_eq!(read_json(&file)["values"]["n"], 19);
    assert_eq!(files_in(file.parent().unwrap()), ["farscreen.json"]);
}

#[tokio::test(flavor = "local")]
async fn flush_without_changes_writes_nothing() {
    let temp = TempFolder::new();
    let file = file_in(temp.path());
    open(&file).flush().await.unwrap();
    assert!(!file.exists());
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_failed_write_is_tried_again() {
    let temp = TempFolder::new();
    let file = file_in(temp.path());
    // A file where the folder should be makes every write fail.
    fs::write(file.parent().unwrap(), b"in the way").unwrap();
    let store = open(&file);
    store.set_value("a", Some(json!(1)));
    let failed = store.flush().await.unwrap_err();
    assert_eq!(failed.message, "Farscreen could not save its settings.");
    fs::remove_file(file.parent().unwrap()).unwrap();
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert_eq!(open(&file).value("a"), Some(json!(1)), "written 5 s later");
}

#[tokio::test(flavor = "local")]
async fn secrets_that_cannot_be_opened_are_kept() {
    let temp = TempFolder::new();
    let file = file_in(temp.path());
    let first = open_with(&file, Rc::new(OsCrypt::from_key([1; 32])));
    first.set_credential("tv", Some(password("pw")));
    first.flush().await.unwrap();
    let blob = read_json(&file)["credentials"]["tv"].clone();

    let other_key = open_with(&file, Rc::new(OsCrypt::from_key([2; 32])));
    assert_eq!(other_key.credential("tv"), None);
    other_key.set_value("x", Some(json!(1)));
    other_key.flush().await.unwrap();
    assert_eq!(read_json(&file)["credentials"]["tv"], blob);
}

/// The port of "the factory works without Electron".
#[cfg(windows)]
#[tokio::test(flavor = "local")]
async fn a_new_local_state_is_made_once() {
    let temp = TempFolder::new();
    let local_state = temp.path().join("Local State");
    let store = JsonStore::open(temp.path(), "Desk");
    assert!(!local_state.exists(), "not before the first secret");
    store.set_credential("a", Some(password("p")));
    assert_eq!(store.credential("a"), Some(password("p")));
    store.flush().await.unwrap();

    let made = fs::read(&local_state).unwrap();
    let state: Value = serde_json::from_slice(&made).unwrap();
    let key = state["os_crypt"]["encrypted_key"].as_str().unwrap();
    assert!(
        key.starts_with("RFBBUEk"),
        "base64 of DPAPI and the wrapped key"
    );
    assert_eq!(state.as_object().unwrap().len(), 1);

    let again = JsonStore::open(temp.path(), "Desk");
    assert_eq!(again.credential("a"), Some(password("p")));
    again.set_credential("b", Some(password("q")));
    again.flush().await.unwrap();
    assert_eq!(fs::read(&local_state).unwrap(), made, "never changed");
    let sealed = read_json(&temp.path().join("farscreen.json"))["credentials"]["b"].clone();
    assert!(
        sealed.as_str().unwrap().starts_with("djEw"),
        "base64 of v10"
    );
}

#[cfg(windows)]
#[tokio::test(flavor = "local")]
async fn an_existing_local_state_is_never_changed() {
    for content in [
        "not json",
        r#"{"os_crypt":{}}"#,
        r#"{"os_crypt":{"encrypted_key":"eA=="}}"#,
    ] {
        let temp = TempFolder::new();
        let local_state = temp.path().join("Local State");
        fs::write(&local_state, content).unwrap();
        let store = JsonStore::open(temp.path(), "Desk");
        store.set_credential("a", Some(password("in-memory-secret")));
        assert_eq!(
            store.credential("a"),
            Some(password("in-memory-secret")),
            "kept for this run"
        );
        store.flush().await.unwrap();
        assert_eq!(fs::read_to_string(&local_state).unwrap(), content);
        let written = read_json(&temp.path().join("farscreen.json"));
        assert_eq!(written["credentials"], json!({}), "{content}");
    }
}

/// Mode bits of a file or folder.
#[cfg(target_os = "linux")]
fn mode(path: &std::path::Path) -> u32 {
    use std::os::unix::fs::MetadataExt;
    fs::metadata(path).unwrap().mode() & 0o7777
}

/// As `a_new_local_state_is_made_once`, for the key file of Linux.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "local")]
async fn a_new_key_file_is_made_once() {
    let temp = TempFolder::new();
    let data = temp.path().join("Farscreen");
    let key_file = data.join("secret.key");
    let store = JsonStore::open(&data, "Desk");
    store.set_value("x", Some(json!(1)));
    store.flush().await.unwrap();
    assert!(!key_file.exists(), "not before the first secret");
    store.set_credential("a", Some(password("p")));
    assert_eq!(store.credential("a"), Some(password("p")));
    store.flush().await.unwrap();

    let made = fs::read(&key_file).unwrap();
    assert_eq!((made.len(), mode(&key_file)), (32, 0o600));
    assert_eq!(files_in(&data), ["farscreen.json", "secret.key"]);

    let again = JsonStore::open(&data, "Desk");
    assert_eq!(again.credential("a"), Some(password("p")));
    again.set_credential("b", Some(password("q")));
    again.flush().await.unwrap();
    assert_eq!(fs::read(&key_file).unwrap(), made, "never changed");
    let sealed = read_json(&data.join("farscreen.json"))["credentials"]["b"].clone();
    assert!(
        sealed.as_str().unwrap().starts_with("djEw"),
        "base64 of v10"
    );
}

/// As `an_existing_local_state_is_never_changed`.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "local")]
async fn an_existing_key_file_is_never_changed() {
    for content in [
        "",
        "too short",
        "a key that is longer than the 32 bytes it has",
    ] {
        let temp = TempFolder::new();
        let key_file = temp.path().join("secret.key");
        fs::write(&key_file, content).unwrap();
        let store = JsonStore::open(temp.path(), "Desk");
        store.set_credential("a", Some(password("in-memory-secret")));
        assert_eq!(
            store.credential("a"),
            Some(password("in-memory-secret")),
            "kept for this run"
        );
        store.flush().await.unwrap();
        assert_eq!(fs::read_to_string(&key_file).unwrap(), content);
        let written = read_json(&temp.path().join("farscreen.json"));
        assert_eq!(written["credentials"], json!({}), "{content}");
    }
}

/// Other users of the computer read neither the folder nor the settings, also when both, or a
/// temporary file of a crash, were there before with other rights.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "local")]
async fn settings_are_for_their_owner_only() {
    use std::os::unix::fs::PermissionsExt;
    let temp = TempFolder::new();
    let file = file_in(temp.path());
    let folder = file.parent().unwrap();
    let store = open(&file);
    store.set_value("x", Some(json!(1)));
    store.flush().await.unwrap();
    assert_eq!((mode(folder), mode(&file)), (0o700, 0o600));

    let left = folder.join("farscreen.json.tmp");
    fs::write(&left, "left by a crash").unwrap();
    for path in [&left, &file] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
    }
    fs::set_permissions(folder, fs::Permissions::from_mode(0o755)).unwrap();
    let store = open(&file);
    assert_eq!(mode(&file), 0o600, "closed when it is read");
    assert_eq!(store.value("x"), Some(json!(1)));
    store.set_value("x", Some(json!(2)));
    store.flush().await.unwrap();
    assert_eq!((mode(folder), mode(&file)), (0o700, 0o600));
    assert_eq!(read_json(&file)["values"]["x"], 2);
    assert_eq!(files_in(folder), ["farscreen.json"]);
}
