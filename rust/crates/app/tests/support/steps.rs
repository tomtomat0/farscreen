//! Steps of the tests that drive a copy through `--stdio`.

use super::{Farscreen, START_LIMIT};
use serde_json::{Value, json};
use std::path::Path;
use std::time::Duration;

/// Enough for anything that happens on this computer.
pub const SOON: Duration = Duration::from_secs(20);

/// Settings of a test copy: it leaves the desktop, the sound and the power plan alone.
pub fn seed(data: &Path, receivers: &[&Value]) {
    let file = json!({
        "version": 1,
        "settings": {
            "showNotifications": false, "panelShortcut": "", "stopShortcut": "",
            "keepAwake": false, "muteLocalAudio": false,
        },
        "pinned": receivers.iter().map(|r| json!({ "address": "127.0.0.1", "receivers": [r] })).collect::<Vec<_>>(),
        "values": { "launchedBefore": true },
    });
    std::fs::write(data.join("farscreen.json"), file.to_string()).unwrap();
}

/// A copy with `mode` that listens and has taken over the settings. It takes the next free port when
/// another program holds this one, so peers have to ask for [`port`].
pub fn start(data: &Path, port: u16, mode: &[&str]) -> Farscreen {
    let mut app = Farscreen::start(data, port, mode);
    let ready = app.report("ready", START_LIMIT);
    assert_eq!(ready["unhandled"], json!([]));
    app.until("listening", SOON, |s| {
        s["server"]["port"].as_u64() > Some(0)
    });
    app
}

/// Where the copy listens.
pub fn port(app: &Farscreen) -> String {
    app.state["server"]["port"].to_string()
}

/// The receiver of this family.
pub fn receiver<'a>(state: &'a Value, family: &str) -> Option<&'a Value> {
    let all = state["receivers"].as_array()?;
    all.iter().find(|r| r["family"] == family)
}

/// Finds the peer at its real port, as when somebody types the address.
pub fn add_by_address(app: &mut Farscreen, family: &str) -> String {
    app.must(json!({ "type": "receiver.addByAddress", "address": "127.0.0.1" }));
    let state = app.until("found", SOON, |s| receiver(s, family).is_some());
    let found = receiver(&state, family).unwrap();
    println!("found: {found}");
    found["id"].as_str().unwrap().to_owned()
}

/// Disconnects the only receiver.
pub fn leave(app: &mut Farscreen, id: &str) {
    app.must(json!({ "type": "receiver.disconnect", "receiverId": id }));
    app.until("disconnected", SOON, |s| s["sessions"] == json!([]));
}
