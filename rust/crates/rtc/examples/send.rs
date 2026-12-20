//! Streams a looped H.264 file and the sound of this computer to the receiver page.
//!
//! `send <file.h264> <dist/web> [--port 4811] [--kbps 5000] [--mid-gop] [--lip-sync] [--no-sound] [--hide-addresses] [--lan]`
//!
//! The file needs access unit delimiters. `--mid-gop` starts between two key frames, so that the
//! page has to ask for one. `--kbps` is what the connection is told about the rate of the file.
//! Only 127.0.0.1 is used: the browser needs `--allow-loopback-in-peer-connection`. `--lan` also
//! offers the addresses of the networks, and Windows may ask about the firewall.
//! For tests: GET /test/status, /test/restart-ice, /test/outage?ms=5000.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use farscreen_rtc::audio::{SoundSource, SystemAudio};
use farscreen_rtc::rtc::h264::{H264Framing, nal_units};
use farscreen_rtc::rtc::{
    KeyFrameReason, MediaSender, RtcEvent, RtcOptions, RtcPeer, RtcSignal, RtcState, VideoFrame,
};
use farscreen_rtc::sound::SoundTrack;
use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

/// The messages of the page that matter here (`ReceiverToServer` in src/shared/web.ts).
#[derive(Deserialize)]
#[serde(tag = "t", rename_all_fields = "camelCase")]
enum FromPage {
    #[serde(rename = "hello")]
    Hello { name: String },
    #[serde(rename = "rtc.signal")]
    Signal {
        session_id: String,
        signal: RtcSignal,
    },
    #[serde(rename = "rtc.state")]
    State { session_id: String, state: String },
    #[serde(other)]
    Other,
}

struct Options {
    file: PathBuf,
    web: PathBuf,
    port: u16,
    kbps: u32,
    mid_gop: bool,
    hide_addresses: bool,
    lip_sync: bool,
    sound: bool,
    lan: bool,
}

fn options() -> Result<Options> {
    let mut args = std::env::args().skip(1);
    let mut plain = Vec::new();
    let mut options = Options {
        file: PathBuf::new(),
        web: PathBuf::new(),
        port: 4811,
        kbps: 5000,
        mid_gop: false,
        hide_addresses: false,
        lip_sync: false,
        sound: true,
        lan: false,
    };
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--port" => options.port = args.next().context("--port needs a number")?.parse()?,
            "--kbps" => options.kbps = args.next().context("--kbps needs a number")?.parse()?,
            "--mid-gop" => options.mid_gop = true,
            "--hide-addresses" => options.hide_addresses = true,
            "--lip-sync" => options.lip_sync = true,
            "--no-sound" => options.sound = false,
            "--lan" => options.lan = true,
            _ => plain.push(PathBuf::from(arg)),
        }
    }
    let Ok([file, web]) = <[PathBuf; 2]>::try_from(plain) else {
        bail!("usage: send <file.h264> <dist/web> [options]")
    };
    options.file = file;
    options.web = web;
    Ok(options)
}

/// Replaces the addresses of the page with a .local name, as browsers do that do not trust a page
/// with them. Electron never does it.
fn hide_addresses(signal: RtcSignal) -> RtcSignal {
    let hide = |line: &str| {
        let mut words: Vec<&str> = line.split(' ').collect();
        if words[0].contains("candidate:") && words.len() > 5 {
            words[4] = "3f1c2a4e-0b7d-4c55-9a53-6d1f0e8b7c21.local";
        }
        words.join(" ")
    };
    match signal {
        RtcSignal::Answer { sdp } => RtcSignal::Answer {
            sdp: sdp.split("\r\n").map(hide).collect::<Vec<_>>().join("\r\n"),
        },
        RtcSignal::Candidate {
            candidate,
            sdp_mid,
            sdp_mline_index,
        } => RtcSignal::Candidate {
            candidate: hide(&candidate),
            sdp_mid,
            sdp_mline_index,
        },
        other => other,
    }
}

/// What happened, for the tests.
struct Journal {
    start: Instant,
    entries: Mutex<Vec<Value>>,
}

impl Journal {
    fn add(&self, entry: Value) {
        let mut entry = entry;
        entry["atMs"] = json!(self.start.elapsed().as_millis() as u64);
        println!("{entry}");
        self.entries.lock().push(entry);
    }
}

struct Session {
    id: String,
    peer: RtcPeer,
    sound: Option<SoundTrack>,
}

struct App {
    options: Options,
    audio: SystemAudio,
    session: Mutex<Option<Session>>,
    /// Where the player sends its pictures.
    media: Mutex<Option<MediaSender>>,
    key_frame_wanted: AtomicBool,
    /// For `--mid-gop`: go on right after a key frame, so that the next one is far away.
    skip_key_frame: AtomicBool,
    journal: Journal,
}

/// Access units of an Annex B file, each with its delimiter in front.
fn access_units(data: &[u8]) -> Vec<(Vec<u8>, bool)> {
    let mut units: Vec<(Vec<u8>, bool)> = Vec::new();
    for nal in nal_units(data, H264Framing::AnnexB) {
        let kind = nal[0] & 0x1f;
        if kind == 9 {
            units.push((Vec::new(), false));
        }
        if let Some((unit, key)) = units.last_mut() {
            *key |= kind == 5;
            unit.extend_from_slice(&[0, 0, 0, 1]);
            unit.extend_from_slice(nal);
        }
    }
    units
}

/// Plays the file in a loop, like a capture that never stops. A request for a key frame makes it
/// jump to the next one.
fn play(app: &App, units: &[(Vec<u8>, bool)]) {
    let start = Instant::now();
    let mut position = 0;
    for n in 0..=u32::MAX {
        let due = start + Duration::from_secs(1) * n / 30;
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
        let skip = app.skip_key_frame.swap(false, Ordering::Relaxed);
        if app.key_frame_wanted.swap(false, Ordering::Relaxed) || skip {
            while !units[position].1 {
                position = (position + 1) % units.len();
            }
            position = (position + usize::from(skip)) % units.len();
        }
        if let Some(media) = &*app.media.lock() {
            media.video(VideoFrame {
                data: units[position].0.clone(),
                framing: H264Framing::AnnexB,
                key: units[position].1,
                captured: due,
            });
        }
        position = (position + 1) % units.len();
    }
}

impl App {
    fn start_session(
        &self,
        to_page: &mpsc::UnboundedSender<Value>,
        number: usize,
    ) -> Result<String> {
        let id = format!("session-{number}");
        // The old connection goes first, or its last signals could follow the new start message.
        *self.media.lock() = None;
        drop(self.session.lock().take());
        let sound = self.options.sound;
        let _ = to_page
            .send(json!({ "t": "rtc.start", "sessionId": id, "audio": sound, "video": true }));
        let mut options = RtcOptions {
            video_kbps: self.options.kbps,
            ports: Some(4812..=4899),
            lip_sync: self.options.lip_sync,
            network: self.options.lan,
            start_with_key_frame: !self.options.mid_gop,
            ..RtcOptions::default()
        };
        options.media.audio = sound;
        let (events, mut inbox) = mpsc::unbounded_channel();
        let peer = RtcPeer::start(options, move |event| {
            let _ = events.send(event);
        })?;
        let media = peer.media();
        let track = sound
            .then(|| SoundTrack::start(&self.audio, media.clone(), 128, false))
            .transpose()?;
        *self.session.lock() = Some(Session {
            id: id.clone(),
            peer,
            sound: track,
        });
        *self.media.lock() = Some(media);
        let (session_id, to_page) = (id.clone(), to_page.clone());
        let app = APP.get().context("not running")?.clone();
        tokio::spawn(async move {
            while let Some(event) = inbox.recv().await {
                app.handle(event, &session_id, &to_page);
            }
        });
        Ok(id)
    }

    fn handle(&self, event: RtcEvent, id: &str, to_page: &mpsc::UnboundedSender<Value>) {
        match event {
            RtcEvent::Signal(signal) => {
                if matches!(signal, RtcSignal::Offer { .. }) {
                    self.journal
                        .add(json!({ "session": id, "signal": "offer" }));
                }
                let _ =
                    to_page.send(json!({ "t": "rtc.signal", "sessionId": id, "signal": signal }));
            }
            RtcEvent::State(state) => {
                self.journal.add(json!({ "session": id, "state": state }));
                if state == RtcState::Connected && self.options.mid_gop {
                    self.skip_key_frame.store(true, Ordering::Relaxed);
                }
            }
            RtcEvent::KeyFrame(reason) => {
                self.journal
                    .add(json!({ "session": id, "keyFrame": reason }));
                if reason != KeyFrameReason::Start || !self.options.mid_gop {
                    self.key_frame_wanted.store(true, Ordering::Relaxed);
                }
            }
            RtcEvent::Backlog(_) | RtcEvent::Bandwidth { .. } | RtcEvent::Stats(_) => {}
        }
    }

    async fn page(&self, stream: TcpStream) -> Result<()> {
        static COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let (mut out, mut inbox) = tokio_tungstenite::accept_async(stream).await?.split();
        let (to_page, mut outbox) = mpsc::unbounded_channel::<Value>();
        let mut ping = tokio::time::interval(Duration::from_secs(5));
        let mut session = String::new();
        loop {
            let message = tokio::select! {
                Some(value) = outbox.recv() => {
                    out.send(Message::text(value.to_string())).await?;
                    continue;
                }
                _ = ping.tick() => {
                    out.send(Message::text(json!({ "t": "ping" }).to_string())).await?;
                    continue;
                }
                message = inbox.next() => message,
            };
            let Some(Ok(message)) = message else { break };
            let Message::Text(text) = message else {
                continue;
            };
            match serde_json::from_str(&text) {
                Ok(FromPage::Hello { name }) => {
                    self.journal.add(json!({ "page": name }));
                    let _ = to_page.send(json!({ "t": "welcome", "v": 1, "hostName": "Example", "receiverId": "example" }));
                    session =
                        self.start_session(&to_page, COUNT.fetch_add(1, Ordering::Relaxed) + 1)?;
                }
                Ok(FromPage::Signal { session_id, signal }) => {
                    if matches!(signal, RtcSignal::Answer { .. }) {
                        self.journal
                            .add(json!({ "session": session_id, "signal": "answer" }));
                    }
                    if let Some(s) = self.session.lock().as_ref().filter(|s| s.id == session_id) {
                        let hide = self.options.hide_addresses;
                        s.peer
                            .signal(if hide { hide_addresses(signal) } else { signal });
                    }
                }
                Ok(FromPage::State { session_id, state }) => {
                    self.journal
                        .add(json!({ "session": session_id, "pageState": state }));
                }
                Ok(FromPage::Other) => {}
                Err(err) => eprintln!("unexpected message: {err}"),
            }
        }
        // A reloaded page may have taken over already.
        let mut current = self.session.lock();
        if current.as_ref().is_some_and(|s| s.id == session) {
            *self.media.lock() = None;
            let old = current.take();
            drop(current);
            drop(old);
        }
        Ok(())
    }

    fn test(&self, path: &str) -> Value {
        let session = self.session.lock();
        let Some(Session { id, peer, sound }) = &*session else {
            return json!({ "session": null });
        };
        match path.split_once('?').unwrap_or((path, "")) {
            ("/test/restart-ice", _) => peer.restart_ice(),
            ("/test/outage", query) => {
                let ms = query
                    .strip_prefix("ms=")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(5000);
                self.journal.add(json!({ "session": id, "outageMs": ms }));
                peer.simulate_outage(Duration::from_millis(ms));
            }
            _ => {}
        }
        let health = sound.as_ref().map(|s| format!("{:?}", s.health()));
        json!({ "session": id, "atMs": self.journal.start.elapsed().as_secs_f64() * 1000.0, "stats": peer.stats(), "sound": health, "journal": *self.journal.entries.lock() })
    }

    async fn serve(&self, mut stream: TcpStream) -> Result<()> {
        // Only a look: the WebSocket library has to read the request itself.
        let mut head = [0; 4096];
        let length = stream.peek(&mut head).await?;
        let head = String::from_utf8_lossy(&head[..length]).into_owned();
        let path = head.split(' ').nth(1).unwrap_or("/").to_owned();
        if path == "/ws" {
            return self.page(stream).await;
        }
        let file = match path.as_str() {
            "/" => Some(("receiver.html", "text/html; charset=utf-8")),
            "/receiver.js" => Some(("receiver.js", "text/javascript; charset=utf-8")),
            "/receiver.css" => Some(("receiver.css", "text/css; charset=utf-8")),
            _ => None,
        };
        let (status, mime, body) = match file {
            Some((name, mime)) => (
                "200 OK",
                mime,
                tokio::fs::read(self.options.web.join(name)).await?,
            ),
            None if path.starts_with("/test/") => (
                "200 OK",
                "application/json",
                self.test(&path).to_string().into_bytes(),
            ),
            None => ("404 Not Found", "text/plain", Vec::new()),
        };
        let mut request = vec![0; length];
        stream.read_exact(&mut request).await?;
        let head = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(head.as_bytes()).await?;
        stream.write_all(&body).await?;
        stream.shutdown().await?;
        Ok(())
    }
}

static APP: std::sync::OnceLock<Arc<App>> = std::sync::OnceLock::new();

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(std::env::var("RUST_LOG").unwrap_or_else(|_| "farscreen_rtc=debug".into()))
        .with_writer(std::io::stderr)
        .init();
    let options = options()?;
    let units = access_units(&std::fs::read(&options.file)?);
    ensure!(
        units.iter().any(|(_, key)| *key),
        "the file has no key frames or no access unit delimiters"
    );
    let port = options.port;
    let app = Arc::new(App {
        options,
        audio: SystemAudio::new(SoundSource::Programs, None)?,
        session: Mutex::new(None),
        media: Mutex::new(None),
        key_frame_wanted: AtomicBool::new(false),
        skip_key_frame: AtomicBool::new(false),
        journal: Journal {
            start: Instant::now(),
            entries: Mutex::new(Vec::new()),
        },
    });
    let _ = APP.set(app.clone());
    let player = app.clone();
    std::thread::spawn(move || play(&player, &units));
    let listener = TcpListener::bind(("127.0.0.1", port)).await?;
    println!("open http://127.0.0.1:{port}/");
    loop {
        let (stream, _) = listener.accept().await?;
        let app = app.clone();
        tokio::spawn(async move {
            if let Err(err) = app.serve(stream).await {
                eprintln!("connection ended: {err}");
            }
        });
    }
}
