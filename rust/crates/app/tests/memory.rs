//! The memory table (ARCHITECTURE.md 10, WP25): what the real Farscreen.exe and everything it
//! started keep in their private working sets, state by state, with peers on 127.0.0.1.
//!
//! `cargo test --release -p farscreen-app --test memory -- --ignored --nocapture`, 17 minutes.
//! The limits count only in a release build; a debug build prints the table and checks nothing.
//!
//! These copies have the tray and, for a while, the panel, unlike those of `end_to_end.rs`: that is
//! what the user has. The panel does not take the focus. Discovery is off, as in every development
//! copy, so its sockets and cache are missing in all rows.

mod support;

use farscreen_core::testing::TempFolder;
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use support::Farscreen;
use support::peers::{Peer, TestWindow, alone, memory, mkv, movie, panel_and_focus, program, tone};
use support::steps::{SOON, add_by_address, leave, receiver, seed, start};

/// Time for a state to settle before it is measured.
const SETTLED: Duration = Duration::from_secs(12);
/// The encoder is kept warm for a while after a session.
const AFTER: Duration = Duration::from_secs(60);
/// Single figures lie between 8.5 and 13.7 MB and do not grow over 14 sessions (ARCHITECTURE.md 10).
const AFTER_LIMIT: f64 = 16.0;

#[derive(Default)]
struct Table(Vec<(String, Value, Option<f64>)>);

impl Table {
    /// Waits for `settle`, then takes the median of five samples a second apart.
    fn measure(
        &mut self,
        app: &mut Farscreen,
        state: &str,
        settle: Duration,
        limit: Option<f64>,
    ) -> Value {
        let transport = app.state["sessions"][0]["transport"].clone();
        app.watch(settle);
        let mut samples = Vec::new();
        for _ in 0..5 {
            app.watch(Duration::from_secs(1));
            samples.push(memory(app.child.id()));
        }
        samples.sort_by(|a, b| size(a).total_cmp(&size(b)));
        let range = (size(&samples[0]), size(&samples[4]));
        let median = samples.swap_remove(2);
        println!("{state}: {range:?} {median}");
        println!("  {}", app.state["sessions"]);
        // The drivers of AirPlay and many Chromecasts allow 30 pictures a second, whatever is set.
        let stats = &app.state["sessions"][0]["stats"];
        let rate = match (stats["fps"].as_f64(), stats["bitrateKbps"].as_f64()) {
            (Some(fps), Some(kbps)) => format!(" ({fps:.0} fps, {:.1} Mbit/s)", kbps / 1000.0),
            _ => String::new(),
        };
        // A session that broke off or stands still needs little memory.
        let session = &app.state["sessions"][0];
        assert_eq!(session["transport"], transport, "{state}: {session}");
        assert!(
            session.is_null() || session["state"] == "active",
            "{state}: {session}"
        );
        if let Some(fps) = stats["fps"].as_f64() {
            assert!(cfg!(debug_assertions) || fps > 25.0, "{state}: {fps} fps");
        }
        (self.0).push((format!("{state}{rate}"), median.clone(), limit));
        median
    }

    fn print(&self) {
        println!(
            "\n| State | Private working set, MB | Private bytes, MB | Processes | Handles | Limit, MB |"
        );
        println!("|---|---|---|---|---|---|");
        for (state, m, limit) in &self.0 {
            let limit = limit.map_or("-".to_owned(), |l| l.to_string());
            let processes = m["processes"].as_array().map_or(0, Vec::len);
            let (set, bytes, handles) = (size(m), &m["privateBytes"], &m["handles"]);
            println!("| {state} | {set} | {bytes} | {processes} | {handles} | {limit} |");
        }
    }

    fn check(&self) {
        let over: Vec<_> = (self.0.iter())
            .filter(|(_, m, limit)| limit.is_some_and(|limit| size(m) > limit))
            .map(|(state, m, limit)| format!("{state}: {} MB, limit {limit:?}", size(m)))
            .collect();
        assert!(cfg!(debug_assertions) || over.is_empty(), "{over:#?}");
    }
}

fn size(memory: &Value) -> f64 {
    memory["privateWorkingSet"].as_f64().expect("a size")
}

fn processes_named(memory: &Value, name: &str) -> usize {
    let all = memory["processes"].as_array().expect("a list");
    all.iter().filter(|p| p["name"] == name).count()
}

/// Asks for 1080p with 60 pictures a second, the most that is usual.
fn full_speed(app: &mut Farscreen) {
    app.must(json!({ "type": "settings.update", "patch": { "frameRate": 60, "maxHeight": 1080 } }));
}

fn connect(app: &mut Farscreen, source: Value, id: &str, transport: &str) {
    app.must(json!({ "type": "source.select", "source": source }));
    app.must(json!({ "type": "receiver.connect", "receiverId": id }));
    app.until(transport, Duration::from_secs(40), |s| {
        s["sessions"][0]["state"] == "active" && s["sessions"][0]["transport"] == transport
    });
}

/// Plays `file` to `id`, which need not be connected.
fn play(app: &mut Farscreen, file: &std::path::Path, id: &str, transport: &str) {
    app.must(json!({ "type": "media.add", "paths": [file], "play": false }));
    let known = app.until("probed", SOON, |s| {
        s["queue"]["items"][0]["durationSec"].is_number()
    });
    println!("  {}", known["queue"]["items"][0]);
    app.must(json!({ "type": "source.select", "source": { "kind": "media" } }));
    if app.state["sessions"] == json!([]) {
        app.must(json!({ "type": "receiver.connect", "receiverId": id }));
    }
    app.must(json!({ "type": "media.play" }));
    app.until("playing the file", SOON, |s| {
        s["queue"]["playback"]["state"] == "playing" && s["sessions"][0]["transport"] == transport
    });
}

/// The peer got what it was promised while the memory was measured.
fn without_errors(peer: Peer) {
    let seen = peer.finish();
    assert_eq!(seen["errors"], json!([]), "{seen}");
}

fn still_playing(app: &Farscreen) {
    let playback = &app.state["queue"]["playback"];
    assert_eq!(playback["state"], "playing", "{playback}");
}

fn frames_per_second(app: &Farscreen) -> f64 {
    let stats = &app.state["sessions"][0]["stats"];
    stats["fps"].as_f64().unwrap_or(0.0)
}

fn tray_panel_and_browser(table: &mut Table) {
    let (data, out) = (TempFolder::new(), TempFolder::new());
    seed(data.path(), &[]);
    let viewer = program("viewer");
    let window = TestWindow::open(&["--seconds", "300"]);
    let mut app = start(data.path(), 4830, &[]);
    let idle = table.measure(&mut app, "Tray only", SETTLED, Some(8.0));
    assert_eq!(processes_named(&idle, "msedgewebview2.exe"), 0);

    let args = ["--connect", "4830", "--viewer", viewer.to_str().unwrap()];
    let mut peer = Peer::start("browser", out.path(), &args);
    let id = peer.listening()["receiverId"].as_str().unwrap().to_owned();
    app.until("known", SOON, |s| receiver(s, "browser").is_some());
    full_speed(&mut app);

    // Pinned: otherwise it hides as soon as another window becomes active.
    app.must(json!({ "type": "app.setPanelPinned", "pinned": true }));
    app.send(json!({ "control": "showPanel" }));
    let panel = table.measure(&mut app, "Panel open", SETTLED, Some(75.0));
    assert!(processes_named(&panel, "msedgewebview2.exe") > 2, "{panel}");
    assert_eq!(panel_and_focus(app.child.id()), (true, false));
    connect(&mut app, window.source(), &id, "webrtc");
    table.measure(&mut app, "Panel open, 1080p to a browser", SETTLED, None);
    assert_eq!(panel_and_focus(app.child.id()), (true, false));
    app.send(json!({ "control": "hidePanel" }));
    // It is kept for a minute, in case it is opened again.
    let hidden = Instant::now();
    while processes_named(&memory(app.child.id()), "msedgewebview2.exe") > 0 {
        assert!(hidden.elapsed() < Duration::from_secs(75), "still there");
        app.watch(Duration::from_secs(1));
    }
    println!("WebView2 left {:?} after the panel", hidden.elapsed());
    table.measure(&mut app, "Tray, 1080p to a browser", SETTLED, Some(155.0));
    let fps = frames_per_second(&app);
    assert!(cfg!(debug_assertions) || fps > 50.0, "{fps} fps");
    leave(&mut app, &id);
    window.close();
    table.measure(
        &mut app,
        "Tray, 60 s after the session, panel was open too",
        AFTER,
        Some(AFTER_LIMIT),
    );
    app.quit();
    without_errors(peer);
}

fn airplay_mirroring_and_file(table: &mut Table) {
    let (data, out) = (TempFolder::new(), TempFolder::new());
    let file = movie(out.path(), "1920x1080", 60);
    seed(data.path(), &[]);
    let mut peer = Peer::start("airplay", out.path(), &["--port", "7000"]);
    peer.listening();
    let window = TestWindow::open(&[]);
    let mut app = start(data.path(), 4831, &[]);
    let id = add_by_address(&mut app, "airplay");
    full_speed(&mut app);
    connect(&mut app, window.source(), &id, "airplay-mirror");
    table.measure(&mut app, "Mirroring to AirPlay", SETTLED, Some(155.0));
    leave(&mut app, &id);
    window.close();
    table.measure(
        &mut app,
        "Tray, 60 s after the session",
        AFTER,
        Some(AFTER_LIMIT),
    );
    app.quit();
    without_errors(peer);

    // A copy of its own: nothing is left of the encoder.
    let (data, out) = (TempFolder::new(), TempFolder::new());
    seed(data.path(), &[]);
    let mut peer = Peer::start("airplay", out.path(), &["--port", "7000"]);
    peer.listening();
    let mut app = start(data.path(), 4832, &[]);
    let id = add_by_address(&mut app, "airplay");
    play(&mut app, &file, &id, "media-url");
    table.measure(&mut app, "File to AirPlay, played there", SETTLED, None);
    still_playing(&app);
    leave(&mut app, &id);
    app.quit();
    without_errors(peer);
}

fn hls(table: &mut Table) {
    let (data, out) = (TempFolder::new(), TempFolder::new());
    seed(data.path(), &[]);
    let args = ["--port", "7000", "--refuse", "500"];
    let mut peer = Peer::start("airplay", out.path(), &args);
    peer.listening();
    let window = TestWindow::open(&["--seconds", "120"]);
    let mut app = start(data.path(), 4833, &[]);
    let id = add_by_address(&mut app, "airplay");
    full_speed(&mut app);
    connect(&mut app, window.source(), &id, "hls");
    // All 12 segments of 2 s are there.
    let settle = Duration::from_secs(30);
    table.measure(&mut app, "HLS to AirPlay", settle, Some(195.0));
    leave(&mut app, &id);
    app.quit();
    window.close();
    without_errors(peer);
}

fn live_http(table: &mut Table) {
    let (data, out) = (TempFolder::new(), TempFolder::new());
    seed(data.path(), &[]);
    let mut peer = Peer::start("cast", out.path(), &["--port", "8009"]);
    peer.listening();
    let window = TestWindow::open(&[]);
    let mut app = start(data.path(), 4834, &[]);
    let id = add_by_address(&mut app, "cast");
    full_speed(&mut app);
    connect(&mut app, window.source(), &id, "live-http");
    table.measure(&mut app, "Live HTTP to a Chromecast", SETTLED, None);
    leave(&mut app, &id);
    app.quit();
    window.close();
    without_errors(peer);
}

fn speaker(table: &mut Table) {
    let (data, out) = (TempFolder::new(), TempFolder::new());
    let file = tone(out.path(), 60);
    let mut peer = Peer::start("raop", out.path(), &[]);
    let listening = peer.listening();
    seed(data.path(), &[&listening["receiver"]]);
    let id = "airplay:AABBCC001144";
    let mut app = start(data.path(), 4835, &[]);
    connect(&mut app, json!({ "kind": "audio" }), id, "pcm");
    table.measure(
        &mut app,
        "Computer's sound to an AirPlay speaker",
        SETTLED,
        Some(25.0),
    );
    play(&mut app, &file, id, "pcm");
    table.measure(&mut app, "File to an AirPlay speaker", SETTLED, Some(25.0));
    still_playing(&app);
    leave(&mut app, id);
    app.quit();
    without_errors(peer);
}

fn file_as_live_picture(table: &mut Table) {
    let (data, out) = (TempFolder::new(), TempFolder::new());
    let file = mkv(&movie(out.path(), "1920x1080", 60));
    seed(data.path(), &[]);
    let viewer = program("viewer");
    let mut app = start(data.path(), 4836, &[]);
    // A file this browser cannot open is converted, or else sent as a live picture.
    app.must(json!({ "type": "settings.update", "patch": { "convertUnsupportedMedia": false } }));
    let args = [
        "--connect",
        "4836",
        "--viewer",
        viewer.to_str().unwrap(),
        "--no-mkv",
    ];
    let mut peer = Peer::start("browser", out.path(), &args);
    let id = peer.listening()["receiverId"].as_str().unwrap().to_owned();
    app.until("known", SOON, |s| receiver(s, "browser").is_some());
    play(&mut app, &file, &id, "webrtc");
    table.measure(
        &mut app,
        "File as a live picture to a browser",
        SETTLED,
        None,
    );
    still_playing(&app);
    leave(&mut app, &id);
    app.quit();
    without_errors(peer);
}

#[test]
#[ignore = "needs a screen, an encoder, sound, node and ffmpeg; takes eight minutes"]
fn memory_in_every_state() {
    let _alone = alone();
    let mut table = Table::default();
    tray_panel_and_browser(&mut table);
    airplay_mirroring_and_file(&mut table);
    hls(&mut table);
    live_http(&mut table);
    speaker(&mut table);
    file_as_live_picture(&mut table);
    table.print();
    table.check();
}

/// What stays after a session must not pile up with every further one. No panel here.
#[test]
#[ignore = "needs a screen, an encoder, node and ffmpeg; takes eight minutes"]
fn memory_after_sessions_does_not_pile_up() {
    let _alone = alone();
    let mut table = Table::default();
    let (data, out) = (TempFolder::new(), TempFolder::new());
    seed(data.path(), &[]);
    let viewer = program("viewer");
    let window = TestWindow::open(&["--seconds", "900"]);
    let mut app = start(data.path(), 4837, &[]);
    let args = ["--connect", "4837", "--viewer", viewer.to_str().unwrap()];
    let mut peer = Peer::start("browser", out.path(), &args);
    let id = peer.listening()["receiverId"].as_str().unwrap().to_owned();
    app.until("known", SOON, |s| receiver(s, "browser").is_some());
    full_speed(&mut app);
    for session in 1..=4 {
        connect(&mut app, window.source(), &id, "webrtc");
        app.watch(SETTLED);
        leave(&mut app, &id);
        let state = format!("Tray, 60 s after session {session} to a browser");
        table.measure(&mut app, &state, AFTER, None);
    }
    // Many short ones, so that a little from each shows.
    for _ in 0..10 {
        connect(&mut app, window.source(), &id, "webrtc");
        app.watch(Duration::from_secs(3));
        leave(&mut app, &id);
        app.watch(Duration::from_secs(1));
    }
    let state = "Tray, 60 s after 10 more in a row";
    table.measure(&mut app, state, AFTER, None);
    app.quit();
    window.close();
    without_errors(peer);
    table.print();
    let (first, last) = (size(&table.0[0].1), size(&table.0[4].1));
    // Single figures differ by up to 2 MB.
    let grown = last - first;
    assert!(cfg!(debug_assertions) || grown < 3.0, "{grown} MB more");
}

/// Only sound: a session with pictures leaves about five more, for a reason not yet known.
#[test]
#[ignore = "needs sound and node"]
fn sessions_with_sound_leave_no_handles() {
    let _alone = alone();
    let (data, out) = (TempFolder::new(), TempFolder::new());
    let mut peer = Peer::start("raop", out.path(), &[]);
    let listening = peer.listening();
    seed(data.path(), &[&listening["receiver"]]);
    let id = "airplay:AABBCC001144";
    let mut app = start(data.path(), 4838, &["--headless"]);
    let mut handles_after = |sessions: u32| {
        for _ in 0..sessions {
            connect(&mut app, json!({ "kind": "audio" }), id, "pcm");
            app.watch(Duration::from_secs(1));
            leave(&mut app, id);
        }
        app.watch(SETTLED);
        memory(app.child.id())["handles"].as_u64().expect("a count")
    };
    // The first ones load what stays loaded.
    let before = handles_after(2);
    let after = handles_after(10);
    println!("handles: {before}, after 10 more sessions {after}");
    app.quit();
    without_errors(peer);
    assert!(after < before + 6, "{before} handles, then {after}");
}
