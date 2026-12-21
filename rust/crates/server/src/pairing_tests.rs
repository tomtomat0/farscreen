//! Ported from the `Pairing` cases of test/server/remote.test.ts, with paused time.

use super::{CodeResult, Pairing};
use farscreen_core::testing::{FakeClock, FakeStore};
use farscreen_core::{Store, StoredCredential};
use serde_json::json;
use std::net::{IpAddr, Ipv4Addr};
use std::rc::Rc;
use std::time::Duration;
use tokio::time::advance;

const MINUTE: Duration = Duration::from_secs(60);

fn pairing(store: &Rc<FakeStore>) -> Pairing {
    Pairing::new(store.clone(), FakeClock::new(1_000_000))
}

fn code(p: &Pairing) -> String {
    p.info().1
}

fn key(p: &Pairing) -> String {
    p.info().0
}

fn wrong(p: &Pairing) -> String {
    if code(p) == "000000" {
        "000001"
    } else {
        "000000"
    }
    .into()
}

fn ip(a: u8, b: u8, c: u8, d: u8) -> IpAddr {
    IpAddr::V4(Ipv4Addr::new(a, b, c, d))
}

fn values(store: &FakeStore) -> String {
    serde_json::to_string(&*store.values.borrow()).unwrap()
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn code_entry_lock_per_address_rotation_one_time_use() {
    let p = pairing(&FakeStore::new());
    p.set_code_entry_open(true);
    let (a, b) = (ip(10, 0, 0, 1), ip(10, 0, 0, 2));
    let first = code(&p);
    for _ in 0..4 {
        assert_eq!(p.try_code(&wrong(&p), a).0, CodeResult::Wrong);
    }
    assert_eq!(code(&p), first);
    assert_eq!(p.try_code(&wrong(&p), a).0, CodeResult::Locked(MINUTE));
    assert_ne!(code(&p), first, "code rotates after repeated failures");
    let right = code(&p);
    assert!(
        matches!(p.try_code(&right, a).0, CodeResult::Locked(_)),
        "even the right code is refused while locked"
    );
    let used = code(&p);
    assert_eq!(
        p.try_code(&used, b),
        (CodeResult::Accepted, true),
        "other phones are not affected"
    );
    assert_ne!(
        p.try_code(&used, b).0,
        CodeResult::Accepted,
        "a code works once"
    );
    advance(Duration::from_secs(61)).await;
    assert_eq!(p.try_code(&code(&p), a).0, CodeResult::Accepted);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn code_entry_lock_for_everybody_grows_keys_keep_working() {
    let store = FakeStore::new();
    let p = pairing(&store);
    p.set_code_entry_open(true);
    let issued = p.issue("Phone".into());
    for i in 0..20 {
        p.try_code(&wrong(&p), ip(10, 0, 0, i));
    }
    let locked = p.try_code(&code(&p), ip(10, 0, 1, 1)).0;
    assert_eq!(locked, CodeResult::Locked(5 * MINUTE));
    assert!(p.is_valid_key(&issued));
    advance(5 * MINUTE).await;
    for i in 0..20 {
        p.try_code(&wrong(&p), ip(10, 0, 2, i));
    }
    let locked = p.try_code(&code(&p), ip(10, 0, 1, 1)).0;
    assert_eq!(locked, CodeResult::Locked(10 * MINUTE));

    // Persistence: only hashes of issued keys are stored, and the long key only sealed.
    assert!(!values(&store).contains(&issued));
    assert!(
        !values(&store).contains(&key(&p)),
        "the plain values do not hold the pairing key"
    );
    let again = pairing(&store);
    assert_eq!(key(&again), key(&p));
    assert!(again.is_valid_key(&issued));
    again.reset();
    assert!(!again.is_valid_key(&issued));
    assert_ne!(key(&again), key(&p));
    assert_eq!(key(&pairing(&store)), key(&again));
    store.set_value("remote.issuedKeys", Some(json!("corrupt")));
    store.credentials.borrow_mut().clear();
    assert!(key(&pairing(&store)).len() >= 20);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_pairing_key_kept_in_plain_text_by_older_versions_is_sealed_and_removed() {
    const OLD: &str = "OLDPLAINKEY_0123456789ab";
    let store = FakeStore::new();
    store.set_value("remote.pairingKey", Some(json!(OLD)));
    let p = pairing(&store);
    assert_eq!(key(&p), OLD, "phones holding the old QR code still pair");
    assert!(!store.values.borrow().contains_key("remote.pairingKey"));
    let sealed = store.credential("farscreen.remote.pairing");
    assert_eq!(sealed.and_then(|c| c.password).as_deref(), Some(OLD));
    assert_eq!(key(&pairing(&store)), OLD);
    store.set_value("remote.pairingKey", Some(json!(5)));
    assert_eq!(key(&pairing(&store)), OLD);
    assert!(!store.values.borrow().contains_key("remote.pairingKey"));
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn code_entry_the_longest_lock_out_stays_in_force_while_guessing_goes_on() {
    let p = pairing(&FakeStore::new());
    p.set_code_entry_open(true);
    let mut address = 0;
    let mut burst = || {
        for i in 0..20 {
            p.try_code(&wrong(&p), ip(10, 0, address, i));
        }
        address += 1;
        match p.try_code(&wrong(&p), ip(10, 1, address, 1)).0 {
            CodeResult::Locked(wait) => wait,
            other => panic!("not locked: {other:?}"),
        }
    };
    let mut locks = Vec::new();
    for _ in 0..7 {
        let lock = burst();
        locks.push(lock.as_secs() / 60);
        // The moment the lock ends.
        advance(lock + Duration::from_millis(1)).await;
    }
    assert_eq!(locks, [5, 10, 20, 40, 60, 60, 60]);
    // A quiet day forgets everything.
    advance(24 * 60 * MINUTE + Duration::from_millis(1)).await;
    assert_eq!(burst(), 5 * MINUTE);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn code_entry_is_open_only_while_the_pairing_card_is_shown_and_for_ten_minutes_after() {
    let p = pairing(&FakeStore::new());
    let a = ip(10, 0, 0, 1);
    let first = code(&p);
    for _ in 0..30 {
        assert_eq!(p.try_code(&wrong(&p), a), (CodeResult::Closed, false));
    }
    assert_eq!(p.try_code(&first, a), (CodeResult::Closed, false));
    assert_eq!(
        code(&p),
        first,
        "refused attempts neither rotate the code nor count towards a lock-out"
    );
    p.set_code_entry_open(true);
    advance(60 * MINUTE).await;
    assert!(p.code_entry_open(), "open as long as the card is shown");
    p.set_code_entry_open(false);
    advance(10 * MINUTE - Duration::from_millis(1)).await;
    assert_eq!(
        p.try_code(&first, a).0,
        CodeResult::Accepted,
        "still open just before the ten minutes are over"
    );
    advance(Duration::from_millis(2)).await;
    assert_eq!(p.try_code(&code(&p), a).0, CodeResult::Closed);
}

/// Not in the TypeScript: hostile sizes and the issued list's bound.
#[tokio::test(flavor = "local", start_paused = true)]
async fn oversized_keys_are_refused_and_at_most_twenty_phones_are_remembered() {
    let store = FakeStore::new();
    let p = pairing(&store);
    assert!(!p.is_valid_key(""));
    assert!(!p.is_valid_key(&"x".repeat(1_000_000)));
    let keys: Vec<String> = (0..25).map(|i| p.issue(format!("Phone {i}"))).collect();
    let stored = store.value("remote.issuedKeys").unwrap();
    assert_eq!(stored.as_array().unwrap().len(), 20);
    assert!(
        !p.is_valid_key(&keys[0]),
        "the least recently used made room"
    );
    assert!(p.is_valid_key(&keys[24]));
    // Using a key moves it to the front, so it survives new pairings.
    assert!(p.touch_issued(&keys[5]));
    for i in 0..19 {
        p.issue(format!("Later {i}"));
    }
    assert!(p.is_valid_key(&keys[5]));
    assert!(!p.is_valid_key(&keys[24]));
    // A sealed key that is too short is replaced.
    store.set_credential(
        "farscreen.remote.pairing",
        Some(StoredCredential {
            password: Some("short".into()),
            pairing: None,
        }),
    );
    assert!(key(&pairing(&store)).len() >= 20);
}

/// Phones paired under the TypeScript version keep working. The hash was made with Node:
/// `createHash('sha256').update(KEY).digest('base64url')`.
#[tokio::test(flavor = "local", start_paused = true)]
async fn keys_issued_by_the_typescript_version_still_work() {
    const KEY: &str = "KEYFROMTYPESCRIPT_0123456";
    const HASH: &str = "RR0X5A70U1RMrMR8JByRom6_w1qkw4PV-Z9rY8C5u3Y";
    let store = FakeStore::new();
    let entry = json!({ "hash": HASH, "name": "Phone", "lastUsed": 1_700_000_000_000_u64 });
    store.set_value("remote.issuedKeys", Some(json!([entry, { "hash": 5 }])));
    let p = pairing(&store);
    assert!(p.is_valid_key(KEY));
    assert!(p.touch_issued(KEY));
    let stored = store.value("remote.issuedKeys").unwrap();
    assert_eq!(stored[0]["hash"], HASH);
    assert_eq!(stored[0]["name"], "Phone");
    assert_eq!(stored[0]["lastUsed"], 1_000_000);
}
