//! The real Farscreen.exe with every kind of receiver, all on 127.0.0.1 (ARCHITECTURE.md 9, WP25):
//! it sends the test window, then a file over the same connection, to a peer of `rust/peers`, and
//! ffmpeg says what the peer got.
//!
//! `cargo test -p farscreen-app --test end_to_end -- --ignored`. They need a screen, an H.264
//! encoder, node and ffmpeg, and run one after the other. On Linux put
//! `crates/engine/tests/desktop.sh` in front, which makes a desktop that nobody sees or hears.
//!
//! The AirPlay receiver and the Chromecast are found by address, on their real ports 7000 and
//! 8009. The others are pinned in the settings, as if the user had added them before: Windows
//! holds the port of SSDP, and a speaker without a screen is only ever found by mDNS.

mod support;

use farscreen_core::testing::TempFolder;
use serde_json::{Value, json};
use std::path::Path;
use std::time::{Duration, Instant};
use support::peers::{Peer, TestWindow, alone, movie, program, tone};
use support::steps::{SOON, add_by_address, leave, port, receiver, seed, start};
use support::{Farscreen, log};

/// Long enough for several key frames and HLS segments.
const LIVE: Duration = Duration::from_secs(6);
const FILE_SECONDS: u32 = 5;

/// Goes on for `time`, and longer until `pictures` were sent by the app's own count. A computer
/// that is busy encodes fewer pictures a second, which the app is meant to do then.
fn send(app: &mut Farscreen, time: Duration, pictures: u32) {
    let began = Instant::now();
    let (mut last, mut sent) = (began, 0.0);
    while began.elapsed() < time || sent < f64::from(pictures) {
        assert!(
            began.elapsed() < 4 * time,
            "{sent:.0} pictures: {}",
            app.state["sessions"]
        );
        app.watch(Duration::from_millis(500));
        let fps = app.state["sessions"][0]["stats"]["fps"]
            .as_f64()
            .unwrap_or(0.0);
        sent += fps * last.elapsed().as_secs_f64();
        last = Instant::now();
    }
}

/// Sends the test window to `id` for [`LIVE`] or longer, see [`send`], and returns the session at the
/// end.
fn show_window(app: &mut Farscreen, window: &TestWindow, id: &str) -> Value {
    app.must(json!({ "type": "source.select", "source": window.source() }));
    app.must(json!({ "type": "receiver.connect", "receiverId": id }));
    app.until("active", SOON, |s| s["sessions"][0]["state"] == "active");
    let transport = &app.state["sessions"][0]["transport"];
    let pictures = if transport == "pcm" { 0 } else { 130 };
    send(app, LIVE, pictures);
    let session = app.state["sessions"][0].clone();
    println!("live: {session}");
    assert_eq!(session["state"], "active", "{session}");
    session
}

/// Plays a file in the same session, from its start to its end.
fn play_file(app: &mut Farscreen, file: &Path, transport: &str) {
    app.must(json!({ "type": "media.add", "paths": [file], "play": true }));
    let playback = |s: &Value, state: &str| s["queue"]["playback"]["state"] == state;
    let state = app.until("playing the file", SOON, |s| {
        playback(s, "playing")
            && s["sessions"][0]["transport"] == transport
            && s["queue"]["playback"]["positionSec"].as_f64() > Some(1.0)
    });
    let session = &state["sessions"][0];
    assert_eq!(session["source"]["kind"], "media", "{session}");
    let length = state["queue"]["playback"]["durationSec"].as_f64().unwrap();
    assert!(
        (length - f64::from(FILE_SECONDS)).abs() < 0.3,
        "{length} s long"
    );
    // Not "idle", which is also what is left of a file that was given up.
    let end = app.until("at the end of the file", SOON, |s| playback(s, "ended"));
    println!("end of the file: {}", end["queue"]["playback"]);
}

/// The pictures are those of the window, in order and undamaged.
fn check_pictures(inspection: &Value, at_least: u64) {
    let pictures = &inspection["pictures"];
    println!("pictures: {inspection}");
    let of = |key: &str| pictures[key].as_u64().unwrap_or(0);
    assert_eq!(pictures["codec"], "h264");
    assert_eq!((of("width"), of("height")), (1920, 1080), "{pictures}");
    assert!(of("count") >= at_least, "{pictures}");
    assert_eq!(of("readable"), of("count"), "a damaged picture: {pictures}");
    assert_eq!(of("backwards"), 0, "{pictures}");
    assert!(of("distinct") * 10 >= of("count") * 8, "still: {pictures}");
    // The strip shows damage only in itself, the decoder says it of the rest. Two pictures in one
    // tick of the raw output are no damage.
    let complaints = inspection["complaints"].as_array().unwrap();
    let bad: Vec<_> = (complaints.iter())
        .filter(|c| {
            !c.as_str()
                .unwrap()
                .contains("non monotonically increasing dts")
        })
        .collect();
    assert!(bad.is_empty(), "{bad:#?}");
}

/// The sound of the computer arrived: the tone of the test window, and nothing else when nothing
/// else was playing.
fn check_live_sound(sound: &Value) {
    let of = |key: &str| sound[key].as_f64().unwrap_or(0.0);
    assert!(of("middlePeak") > 0.0005, "silent: {sound}");
    if of("peak") > 0.0015 {
        println!("other sound at {} s: {sound}", of("peakAt"));
    }
    if of("middlePeak") < 0.0015 {
        let hz = sound["hz"].as_f64().unwrap_or(0.0);
        assert!((hz - 20.0).abs() < 1.5, "{sound}");
    }
}

/// The whole file arrived, byte for byte, and part of it when a receiver asks for a part.
fn check_file(played: &Value, file: &Path, mime: &str) {
    println!("file: {played}");
    assert_eq!(played["whole"], true);
    let kept = std::fs::read(played["file"].as_str().unwrap()).unwrap();
    assert!(kept == std::fs::read(file).unwrap(), "other bytes arrived");
    assert_eq!(played["headers"]["content-type"], mime);
    assert_eq!(played["range"]["status"], 206);
    assert_eq!(played["range"]["bytes"], 1000);
    assert_eq!(played["range"]["same"], true, "bytes of another place");
    let (from, size) = (played["range"]["from"].as_u64().unwrap(), kept.len());
    let range = format!("bytes {from}-{}/{size}", from + 999);
    assert_eq!(played["range"]["contentRange"], range);
    let hz = played["inspection"]["sound"]["hz"].as_f64().unwrap();
    assert!((hz - 440.0).abs() < 3.0, "{hz} Hz");
    assert_eq!(played["inspection"]["complaints"], json!([]));
    assert_eq!(played["inspection"]["pictures"]["count"], FILE_SECONDS * 30);
}

fn check_log(data: &Path) {
    let log = log(data);
    let bad: Vec<_> = (log.lines())
        .filter(|l| l.contains("ERROR") || l.contains("panicked"))
        .collect();
    assert!(bad.is_empty(), "{bad:#?}");
    for line in log.lines().filter(|l| l.contains("WARN")) {
        println!("log: {line}");
    }
    assert!(log.contains("shut down"));
}

#[test]
#[ignore = "needs a screen, an encoder, node and ffmpeg"]
fn a_chromecast_plays_the_window_and_a_file() {
    let _alone = alone();
    let (data, out) = (TempFolder::new(), TempFolder::new());
    let file = movie(out.path(), "1280x720", FILE_SECONDS);
    seed(data.path(), &[]);
    let mut peer = Peer::start("cast", out.path(), &["--port", "8009"]);
    peer.listening();
    let window = TestWindow::open(&["--tone"]);
    let mut app = start(data.path(), 4820, &["--headless"]);
    let id = add_by_address(&mut app, "cast");
    let session = show_window(&mut app, &window, &id);
    assert_eq!(session["transport"], "live-http");
    play_file(&mut app, &file, "media-url");
    leave(&mut app, &id);
    app.quit();
    window.close();
    let seen = peer.finish();
    assert_eq!(seen["errors"], json!([]));
    check_pictures(&seen["plays"][0]["inspection"], 100);
    check_live_sound(&seen["plays"][0]["inspection"]["sound"]);
    check_file(&seen["plays"][1], &file, "video/mp4");
    check_log(data.path());
}

#[test]
#[ignore = "needs a screen, an encoder, node and ffmpeg"]
fn a_dlna_tv_plays_the_window_and_a_file() {
    let _alone = alone();
    let (data, out) = (TempFolder::new(), TempFolder::new());
    let file = movie(out.path(), "1280x720", FILE_SECONDS);
    let mut peer = Peer::start("dlna", out.path(), &[]);
    let listening = peer.listening();
    seed(data.path(), &[&listening["receiver"]]);
    let window = TestWindow::open(&["--tone"]);
    let mut app = start(data.path(), 4821, &["--headless"]);
    let id = "dlna:peer-tv";
    let session = show_window(&mut app, &window, id);
    assert_eq!(session["transport"], "live-http");
    play_file(&mut app, &file, "media-url");
    leave(&mut app, id);
    app.quit();
    window.close();
    let seen = peer.finish();
    assert_eq!(seen["errors"], json!([]));
    check_pictures(&seen["plays"][0]["inspection"], 100);
    check_live_sound(&seen["plays"][0]["inspection"]["sound"]);
    check_file(&seen["plays"][1], &file, "video/mp4");
    check_log(data.path());
}

#[test]
#[ignore = "needs a screen, an encoder, node and ffmpeg"]
fn an_airplay_receiver_mirrors_the_window_and_plays_a_file() {
    let _alone = alone();
    let (data, out) = (TempFolder::new(), TempFolder::new());
    let file = movie(out.path(), "1280x720", FILE_SECONDS);
    seed(data.path(), &[]);
    let mut peer = Peer::start("airplay", out.path(), &["--port", "7000"]);
    peer.listening();
    let window = TestWindow::open(&["--tone"]);
    let mut app = start(data.path(), 4822, &["--headless"]);
    let id = add_by_address(&mut app, "airplay");
    let session = show_window(&mut app, &window, &id);
    assert_eq!(session["transport"], "airplay-mirror");
    play_file(&mut app, &file, "media-url");
    leave(&mut app, &id);
    app.quit();
    window.close();
    let seen = peer.finish();
    let mirror = &seen["mirror"];
    println!("mirroring: {mirror}");
    assert_eq!(seen["errors"], json!([]));
    check_pictures(&mirror["inspection"], 100);
    assert_eq!(mirror["teardowns"], 1);
    assert_eq!(mirror["sound"]["gaps"], 0);
    check_live_sound(&mirror["sound"]);
    let sound = mirror["sound"]["seconds"].as_f64().unwrap();
    assert!(sound > LIVE.as_secs_f64() - 1.5, "{sound} s of sound");
    check_file(&seen["plays"][0], &file, "video/mp4");
    check_log(data.path());
}

#[test]
#[ignore = "needs a screen, an encoder, node and ffmpeg"]
fn an_airplay_receiver_that_refuses_mirroring_gets_hls() {
    let _alone = alone();
    let (data, out) = (TempFolder::new(), TempFolder::new());
    seed(data.path(), &[]);
    let mut peer = Peer::start(
        "airplay",
        out.path(),
        &["--port", "7000", "--refuse", "500"],
    );
    peer.listening();
    let window = TestWindow::open(&["--tone"]);
    let mut app = start(data.path(), 4823, &["--headless"]);
    let id = add_by_address(&mut app, "airplay");
    app.must(json!({ "type": "source.select", "source": window.source() }));
    app.must(json!({ "type": "receiver.connect", "receiverId": id }));
    app.until("sending HLS", Duration::from_secs(40), |s| {
        s["sessions"][0]["state"] == "active" && s["sessions"][0]["transport"] == "hls"
    });
    peer.event("playing", SOON);
    send(&mut app, Duration::from_secs(10), 260);
    println!(
        "live: {} {}",
        app.state["sessions"][0], app.state["notices"]
    );
    leave(&mut app, &id);
    app.quit();
    window.close();
    let seen = peer.finish();
    assert_eq!(seen["errors"], json!([]));
    assert!(seen["refused"].as_u64() > Some(0));
    assert_eq!(seen["mirror"]["pictures"], 0);
    let play = &seen["plays"][0];
    println!("HLS: {play}");
    assert_eq!(play["how"], "hls");
    assert_eq!(play["missed"], 0);
    assert!(play["segments"].as_u64() >= Some(4));
    check_pictures(&play["inspection"], 200);
    check_live_sound(&play["inspection"]["sound"]);
    check_log(data.path());
}

#[test]
#[ignore = "needs a screen, sound, node and ffmpeg"]
fn an_airplay_speaker_plays_the_sound_of_the_screen_and_a_file() {
    let _alone = alone();
    let (data, out) = (TempFolder::new(), TempFolder::new());
    let file = tone(out.path(), FILE_SECONDS);
    let mut peer = Peer::start("raop", out.path(), &[]);
    let listening = peer.listening();
    seed(data.path(), &[&listening["receiver"]]);
    let window = TestWindow::open(&["--tone"]);
    let mut app = start(data.path(), 4824, &["--headless"]);
    let id = "airplay:AABBCC001144";
    let session = show_window(&mut app, &window, id);
    assert_eq!(session["transport"], "pcm");
    peer.0.tell(&json!({ "mark": "file" }));
    play_file(&mut app, &file, "pcm");
    leave(&mut app, id);
    app.quit();
    window.close();
    let seen = peer.finish();
    println!("speaker: {seen}");
    assert_eq!(seen["errors"], json!([]));
    assert_eq!(seen["timingValid"], true);
    assert_eq!(seen["lastRequest"], "TEARDOWN");
    let live = seen["parts"][0]["seconds"].as_f64().unwrap();
    assert!(live > LIVE.as_secs_f64() - 1.0, "{live} s of live sound");
    check_live_sound(&seen["parts"][0]);
    // A little live sound can come before the file.
    let of = |key: &str| seen["parts"][1][key].as_f64().unwrap();
    assert!((of("hz") - 440.0).abs() < 3.0, "{} Hz", of("hz"));
    assert!(of("seconds") > f64::from(FILE_SECONDS) - 0.1, "cut short");
    check_log(data.path());
}

#[test]
#[ignore = "needs a screen, an encoder, node and ffmpeg"]
fn a_browser_shows_the_window_and_plays_a_file() {
    let _alone = alone();
    let (data, out) = (TempFolder::new(), TempFolder::new());
    let file = movie(out.path(), "1280x720", FILE_SECONDS);
    seed(data.path(), &[]);
    let viewer = program("viewer");
    let window = TestWindow::open(&["--tone"]);
    let mut app = start(data.path(), 4825, &["--headless"]);
    let port = port(&app);
    let args = ["--connect", &port, "--viewer", viewer.to_str().unwrap()];
    let mut peer = Peer::start("browser", out.path(), &args);
    let id = peer.listening()["receiverId"].as_str().unwrap().to_owned();
    app.until("known", SOON, |s| receiver(s, "browser").is_some());
    let session = show_window(&mut app, &window, &id);
    assert_eq!(session["transport"], "webrtc");
    play_file(&mut app, &file, "media-url");
    leave(&mut app, &id);
    app.quit();
    window.close();
    let seen = peer.finish();
    println!("browser: {seen}");
    assert_eq!(seen["errors"], json!([]));
    assert_eq!(
        seen["pages"],
        json!({ "/": 200, "/receiver.js": 200, "/receiver.css": 200 })
    );
    check_pictures(&seen["lives"][0]["inspection"], 100);
    // Silence takes 3 bytes a packet; the tone of the window takes more.
    let of = |key: &str| seen["lives"][0][key].as_u64().unwrap_or(0);
    assert!(of("soundPackets") > 200 && of("soundBytes") > of("soundPackets") * 6);
    check_file(&seen["plays"][0], &file, "video/mp4");
    check_log(data.path());
}

/// The page in a real browser: pictures and sound are decoded by it, not by our own code.
#[test]
#[ignore = "needs a screen, an encoder, node, ffmpeg and Chrome"]
fn a_real_browser_shows_the_window_and_plays_a_file() {
    let _alone = alone();
    let (data, out) = (TempFolder::new(), TempFolder::new());
    let file = movie(out.path(), "1280x720", FILE_SECONDS);
    seed(data.path(), &[]);
    let window = TestWindow::open(&["--tone"]);
    let mut app = start(data.path(), 4826, &["--headless"]);
    let mut peer = Peer::start("chrome", out.path(), &["--connect", &port(&app)]);
    peer.listening();
    let state = app.until("known", SOON, |s| receiver(s, "browser").is_some());
    let id = receiver(&state, "browser").unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let session = show_window(&mut app, &window, &id);
    assert_eq!(session["transport"], "webrtc");
    play_file(&mut app, &file, "media-url");
    leave(&mut app, &id);
    let seen = peer.finish();
    app.quit();
    window.close();
    println!("real browser: {seen}");
    assert_eq!(seen["errors"], json!([]));
    assert_eq!(
        (&seen["width"], &seen["height"]),
        (&json!(1920), &json!(1080))
    );
    let of = |key: &str| seen[key].as_f64().unwrap();
    assert!(of("pictures") >= 60.0, "{seen}");
    assert!(of("readable") >= of("pictures") * 0.9, "damaged: {seen}");
    assert!(of("distinct") >= of("pictures") * 0.8, "still: {seen}");
    assert_eq!(of("backwards"), 0.0, "{seen}");
    assert!(of("peak") > 0.0005, "silent: {seen}");
    if of("peak") < 0.0015 {
        assert!((of("hz") - 20.0).abs() < 3.0, "{seen}");
    }
    check_log(data.path());
}

/// The phone remote in a real browser: it pairs, shows what can be sent, starts sending, and moves
/// the pointer once that is allowed. Not on Windows, where that would be the pointer of whoever runs
/// the tests.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs a screen, an encoder, node and Chrome"]
fn a_phone_starts_sending_and_moves_the_pointer() {
    use support::linux::{move_pointer, pointer};

    let _alone = alone();
    let (data, out) = (TempFolder::new(), TempFolder::new());
    seed(data.path(), &[]);
    let window = TestWindow::open(&[]);
    let mut app = start(data.path(), 4827, &["--headless"]);
    app.must(json!({ "type": "source.select", "source": window.source() }));
    let viewer = program("viewer");
    let port = port(&app);
    let args = ["--connect", &port, "--viewer", viewer.to_str().unwrap()];
    let mut screen = Peer::start("browser", &out.path().join("screen"), &args);
    screen.listening();
    let state = app.until("a remote address", SOON, |s| {
        receiver(s, "browser").is_some() && s["server"]["remoteUrl"] != ""
    });
    let key = state["server"]["remoteUrl"].as_str().unwrap();
    let key = key.split_once('#').expect("the key of the QR code").1;
    let address = format!("http://127.0.0.1:{port}/remote#{key}");
    let mut phone = Peer::start("chrome", &out.path().join("phone"), &["--remote", &address]);
    phone.listening();
    app.until("paired", SOON, |s| s["remotes"] == 1);

    phone.obey(&json!({ "tap": "Connect" }));
    app.until("sending", SOON, |s| s["sessions"][0]["state"] == "active");
    screen.event("playing", SOON);

    app.must(json!({ "type": "settings.update", "patch": { "remoteInputEnabled": true } }));
    move_pointer(600, 500);
    phone.obey(&json!({ "tap": "Control" }));
    phone.obey(&json!({ "drag": [100, 0] }));
    support::linux::wait_until("the pointer further right", || pointer().0 > 650);
    assert!((pointer().1 - 500).abs() < 20, "{:?}", pointer());

    app.must(json!({ "type": "sessions.stopAll" }));
    let seen = phone.finish();
    assert_eq!(seen["errors"], json!([]));
    assert_eq!(screen.finish()["errors"], json!([]));
    app.quit();
    window.close();
    check_log(data.path());
}
