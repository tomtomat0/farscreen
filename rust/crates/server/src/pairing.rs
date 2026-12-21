//! Keys and codes that let a phone in. Port of `server/pairing.ts`.
//!
//! The long key of the QR code and the keys issued to paired phones carry 144 bits, so they are
//! never throttled: a phone with an old key must not lock its owner out of typing the code. The
//! six-digit code can be guessed, hence a lock-out per address, one for everybody after too many
//! failures, a new code after a few wrong ones and after every use, and codes only while the
//! pairing card is shown on this computer and for ten minutes after.
//!
//! Nothing in the plain settings file grants access: issued keys are stored as SHA-256, and the
//! long key, which must stay readable for the QR code, is sealed like receiver passwords.

use aws_lc_rs::digest::{SHA256, digest};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use farscreen_core::{
    Store, StoredCredential, WallClock,
    ids::{random_code, random_id, safe_equal},
};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::net::IpAddr;
use std::rc::Rc;
use std::time::Duration;
use tokio::time::Instant;

/// Where older versions kept the long key in plain text.
const LEGACY_KEY: &str = "remote.pairingKey";
/// Sealed slot of the long key; no receiver id looks like this.
const CREDENTIAL: &str = "farscreen.remote.pairing";
const ISSUED_KEYS: &str = "remote.issuedKeys";
const MAX_ISSUED: usize = 20;
const MAX_TRACKED_ADDRESSES: usize = 500;
/// Longer keys from a phone are refused before they are hashed or compared.
const MAX_KEY_BYTES: usize = 200;
/// Wrong codes from one address before it is locked out.
const PER_ADDRESS: u32 = 5;
/// Wrong codes from anybody before code entry is closed for everybody.
const GLOBAL: u32 = 20;
/// Wrong codes before the code changes.
const ROTATE_AFTER: u32 = 5;
const ADDRESS_LOCK: Duration = Duration::from_secs(60);
const GLOBAL_LOCK: Duration = Duration::from_secs(5 * 60);
const MAX_LOCK: Duration = Duration::from_secs(60 * 60);
/// Failures are forgotten after this quiet time, counted from the end of the last lock-out.
const FORGET: Duration = Duration::from_secs(24 * 60 * 60);
const CODE_ENTRY_GRACE: Duration = Duration::from_secs(10 * 60);

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct IssuedKey {
    hash: String,
    #[serde(default)]
    name: String,
    last_used: u64,
}

#[derive(Default)]
struct Attempts {
    failures: u32,
    locks: u32,
    locked_until: Option<Instant>,
    last_failure: Option<Instant>,
}

impl Attempts {
    fn forgotten(&self, now: Instant) -> bool {
        self.locked_until
            .max(self.last_failure)
            .is_none_or(|last| now > last + FORGET)
    }

    fn fail(&mut self, now: Instant, limit: u32, length: Duration) {
        self.last_failure = Some(now);
        self.failures += 1;
        if self.failures >= limit {
            self.failures = 0;
            self.locked_until = Some(now + MAX_LOCK.min(length.saturating_mul(1 << self.locks)));
            self.locks = (self.locks + 1).min(20);
        }
    }
}

struct State {
    key: String,
    code: String,
    issued: Vec<IssuedKey>,
    by_address: VecDeque<(IpAddr, Attempts)>,
    everybody: Attempts,
    since_rotation: u32,
    entry_open: bool,
    entry_until: Option<Instant>,
}

impl State {
    fn rotate_code(&mut self) {
        loop {
            let code = random_code(6);
            if code != self.code {
                self.code = code;
                break;
            }
        }
        self.since_rotation = 0;
    }

    fn address_index(&mut self, address: IpAddr, now: Instant) -> usize {
        self.by_address.retain(|(_, entry)| !entry.forgotten(now));
        if let Some(i) = self.by_address.iter().position(|(ip, _)| *ip == address) {
            return i;
        }
        if self.by_address.len() == MAX_TRACKED_ADDRESSES {
            self.by_address.pop_front();
        }
        self.by_address.push_back((address, Attempts::default()));
        self.by_address.len() - 1
    }

    fn issued_index(&self, key: &str) -> Option<usize> {
        let hash = hash_key(key);
        let mut found = None;
        // Compare every entry so the position of a match does not shorten the scan.
        for (i, entry) in self.issued.iter().enumerate() {
            if safe_equal(&entry.hash, &hash) {
                found = Some(i);
            }
        }
        found
    }
}

/// The outcome of a typed code.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum CodeResult {
    Accepted,
    Closed,
    Wrong,
    Locked(Duration),
}

/// Allows pairing by a long key or a short code and persists only sealed keys and hashes.
pub(super) struct Pairing {
    store: Rc<dyn Store>,
    clock: Rc<dyn WallClock>,
    state: RefCell<State>,
}

impl Pairing {
    pub(super) fn new(store: Rc<dyn Store>, clock: Rc<dyn WallClock>) -> Self {
        let sealed = store
            .credential(CREDENTIAL)
            .and_then(|entry| entry.password);
        let plain = store.value(LEGACY_KEY);
        let key = sealed
            .as_deref()
            .or_else(|| plain.as_ref().and_then(serde_json::Value::as_str))
            .filter(|key| (20..=MAX_KEY_BYTES).contains(&key.len()))
            .map_or_else(|| random_id(18), str::to_owned);
        if sealed.as_ref() != Some(&key) {
            seal(&*store, &key);
        }
        if plain.is_some() {
            store.set_value(LEGACY_KEY, None);
        }
        let mut issued: Vec<IssuedKey> = store
            .value(ISSUED_KEYS)
            .and_then(|value| match value {
                serde_json::Value::Array(entries) => Some(entries),
                _ => None,
            })
            .into_iter()
            .flatten()
            .filter_map(|entry| serde_json::from_value::<IssuedKey>(entry).ok())
            .filter(|entry| entry.hash.len() == 43 && URL_SAFE_NO_PAD.decode(&entry.hash).is_ok())
            .collect();
        issued.sort_by_key(|entry| std::cmp::Reverse(entry.last_used));
        issued.truncate(MAX_ISSUED);
        Self {
            store,
            clock,
            state: RefCell::new(State {
                key,
                code: random_code(6),
                issued,
                by_address: VecDeque::new(),
                everybody: Attempts::default(),
                since_rotation: 0,
                entry_open: false,
                entry_until: None,
            }),
        }
    }

    pub(super) fn info(&self) -> (String, String) {
        let state = self.state.borrow();
        (state.key.clone(), state.code.clone())
    }

    pub(super) fn is_pairing_key(&self, key: &str) -> bool {
        usable_key(key) && safe_equal(key, &self.state.borrow().key)
    }

    pub(super) fn is_valid_key(&self, key: &str) -> bool {
        if !usable_key(key) {
            return false;
        }
        let state = self.state.borrow();
        safe_equal(key, &state.key) | state.issued_index(key).is_some()
    }

    pub(super) fn touch_issued(&self, key: &str) -> bool {
        if !usable_key(key) {
            return false;
        }
        let now = self.clock.now_ms();
        let saved = {
            let mut state = self.state.borrow_mut();
            let Some(i) = state.issued_index(key) else {
                return false;
            };
            let mut entry = state.issued.remove(i);
            entry.last_used = now;
            state.issued.insert(0, entry);
            serialize_issued(&state.issued)
        };
        self.store.set_value(ISSUED_KEYS, saved);
        true
    }

    pub(super) fn issue(&self, name: String) -> String {
        let key = random_id(18);
        let entry = IssuedKey {
            hash: hash_key(&key),
            name,
            last_used: self.clock.now_ms(),
        };
        let saved = {
            let mut state = self.state.borrow_mut();
            state.issued.insert(0, entry);
            state.issued.truncate(MAX_ISSUED);
            serialize_issued(&state.issued)
        };
        self.store.set_value(ISSUED_KEYS, saved);
        key
    }

    /// The pairing card is shown (true) or was hidden (false: open for the grace time).
    pub(super) fn set_code_entry_open(&self, open: bool) {
        let mut state = self.state.borrow_mut();
        if state.entry_open != open {
            state.entry_open = open;
            state.entry_until = (!open).then(|| Instant::now() + CODE_ENTRY_GRACE);
        }
    }

    /// While the card is shown, and for the grace time after it was hidden.
    pub(super) fn code_entry_open(&self) -> bool {
        let state = self.state.borrow();
        state.entry_open
            || state
                .entry_until
                .is_some_and(|until| Instant::now() < until)
    }

    /// Checks a typed code. Also says whether the code changed, which the panel shows.
    pub(super) fn try_code(&self, code: &str, address: IpAddr) -> (CodeResult, bool) {
        // Nobody was shown a code: refused before it counts as a guess, so it locks nobody out.
        if !self.code_entry_open() {
            return (CodeResult::Closed, false);
        }
        let now = Instant::now();
        let mut state = self.state.borrow_mut();
        if state.everybody.forgotten(now) {
            state.everybody = Attempts::default();
        }
        let global = state.everybody.locked_until;
        let i = state.address_index(address.to_canonical(), now);
        let locked = global.max(state.by_address[i].1.locked_until);
        if let Some(until) = locked.filter(|until| *until > now) {
            return (CodeResult::Locked(until - now), false);
        }
        if safe_equal(code, &state.code) {
            state.by_address.remove(i);
            state.rotate_code();
            return (CodeResult::Accepted, true);
        }
        state.by_address[i].1.fail(now, PER_ADDRESS, ADDRESS_LOCK);
        state.everybody.fail(now, GLOBAL, GLOBAL_LOCK);
        state.since_rotation += 1;
        let rotated = state.since_rotation >= ROTATE_AFTER;
        if rotated {
            state.rotate_code();
        }
        let locked = state
            .everybody
            .locked_until
            .max(state.by_address[i].1.locked_until);
        let result = locked
            .filter(|until| *until > now)
            .map_or(CodeResult::Wrong, |until| CodeResult::Locked(until - now));
        (result, rotated)
    }

    pub(super) fn reset(&self) {
        let key = random_id(18);
        {
            let mut state = self.state.borrow_mut();
            state.key.clone_from(&key);
            state.issued.clear();
            state.rotate_code();
        }
        seal(&*self.store, &key);
        self.store
            .set_value(ISSUED_KEYS, Some(serde_json::json!([])));
    }
}

fn usable_key(key: &str) -> bool {
    (1..=MAX_KEY_BYTES).contains(&key.len())
}

fn hash_key(key: &str) -> String {
    URL_SAFE_NO_PAD.encode(digest(&SHA256, key.as_bytes()).as_ref())
}

fn serialize_issued(issued: &[IssuedKey]) -> Option<serde_json::Value> {
    serde_json::to_value(issued).ok()
}

fn seal(store: &dyn Store, key: &str) {
    store.set_credential(
        CREDENTIAL,
        Some(StoredCredential {
            password: Some(key.to_owned()),
            pairing: None,
        }),
    );
}

#[cfg(test)]
#[path = "pairing_tests.rs"]
mod tests;
