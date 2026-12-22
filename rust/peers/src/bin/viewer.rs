//! The WebRTC end of a browser, played by str0m on 127.0.0.1. `browser.ts` starts it and speaks
//! the protocol of the receiver page; this program only answers offers and takes the pictures.
//!
//! `viewer <out.h264>` reads one JSON object per line on stdin: `{"offer": sdp}`,
//! `{"candidate": line}`. It prints `{"answer": sdp}`, `{"state": "connected"}`, once a second
//! `{"pictures": n, "keyFrames": n, "soundPackets": n, "soundBytes": n}`, the same with
//! `"final": true` at the end, and `{"error": text}`. The end of stdin ends it.

use std::error::Error;
use std::fs::File;
use std::io::{BufRead, BufWriter, Write};
use std::net::UdpSocket;
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use str0m::change::SdpOffer;
use str0m::media::{MediaKind, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, Input, Output, Rtc};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

fn say(line: &Value) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

#[derive(Default)]
struct Counts {
    pictures: u64,
    key_frames: u64,
    sound_packets: u64,
    sound_bytes: u64,
}

impl Counts {
    fn report(&self, last: bool) {
        say(&json!({
            "pictures": self.pictures,
            "keyFrames": self.key_frames,
            "soundPackets": self.sound_packets,
            "soundBytes": self.sound_bytes,
            "final": last,
        }));
    }
}

fn stdin_lines() -> Receiver<Value> {
    let (send, lines) = channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            match serde_json::from_str(&line) {
                Ok(value) => {
                    if send.send(value).is_err() {
                        break;
                    }
                }
                Err(error) => say(&json!({ "error": error.to_string() })),
            }
        }
    });
    lines
}

fn main() -> Result<()> {
    let path = std::env::args().nth(1).ok_or("viewer <out.h264>")?;
    let mut file = BufWriter::new(File::create(path)?);
    let lines = stdin_lines();
    let mut counts = Counts::default();
    let result = run(&lines, &mut file, &mut counts);
    file.flush()?;
    if let Err(error) = &result {
        say(&json!({ "error": error.to_string() }));
    }
    counts.report(true);
    result
}

fn run(lines: &Receiver<Value>, file: &mut impl Write, counts: &mut Counts) -> Result<()> {
    // Only 127.0.0.1: anywhere else Windows would ask about the firewall.
    let socket = UdpSocket::bind("127.0.0.1:0")?;
    // Not a read timeout: Windows may lose a datagram that comes in the moment it runs out.
    socket.set_nonblocking(true)?;
    let address = socket.local_addr()?;
    let mut rtc = Rtc::builder().build(Instant::now());
    rtc.add_local_candidate(Candidate::host(address, Protocol::Udp)?);
    let mut kinds: Vec<(Mid, MediaKind)> = Vec::new();
    let mut next_report = Instant::now() + Duration::from_secs(1);
    let mut buffer = [0; 2048];
    loop {
        match lines.try_recv() {
            Ok(line) => {
                if let Some(offer) = line["offer"].as_str() {
                    let answer = rtc
                        .sdp_api()
                        .accept_offer(SdpOffer::from_sdp_string(offer)?)?;
                    say(&json!({ "answer": answer.to_sdp_string() }));
                }
                if let Some(candidate) = line["candidate"].as_str() {
                    match Candidate::from_sdp_string(candidate) {
                        Ok(candidate) => rtc.add_remote_candidate(candidate),
                        Err(error) => say(&json!({ "error": error.to_string() })),
                    }
                }
            }
            Err(TryRecvError::Disconnected) => return Ok(()),
            Err(TryRecvError::Empty) => {}
        }
        let due = loop {
            match rtc.poll_output()? {
                Output::Timeout(at) => break at,
                Output::Transmit(packet) => {
                    // Lost like any other packet when the other end is gone.
                    let _ = socket.send_to(&packet.contents, packet.destination);
                }
                Output::Event(Event::Connected) => say(&json!({ "state": "connected" })),
                Output::Event(Event::MediaAdded(media)) => kinds.push((media.mid, media.kind)),
                Output::Event(Event::MediaData(data)) => {
                    let kind = kinds.iter().find(|(mid, _)| *mid == data.mid);
                    if matches!(kind, Some((_, MediaKind::Audio))) {
                        counts.sound_packets += 1;
                        counts.sound_bytes += data.data.len() as u64;
                    } else {
                        counts.pictures += 1;
                        counts.key_frames += u64::from(has_idr(&data.data));
                        file.write_all(&data.data)?;
                    }
                }
                Output::Event(_) => {}
            }
        };
        if Instant::now() >= next_report {
            next_report += Duration::from_secs(1);
            counts.report(false);
        }
        let input = match socket.recv_from(&mut buffer) {
            Ok((length, source)) => {
                let Ok(contents) = buffer[..length].try_into() else {
                    continue;
                };
                let receive = Receive {
                    proto: Protocol::Udp,
                    source,
                    destination: address,
                    contents,
                };
                Input::Receive(Instant::now(), receive)
            }
            Err(_) if Instant::now() >= due => Input::Timeout(Instant::now()),
            Err(_) => {
                std::thread::sleep(Duration::from_millis(1));
                continue;
            }
        };
        rtc.handle_input(input)?;
    }
}

/// Whether an Annex B picture is a key frame (NAL unit type 5).
fn has_idr(picture: &[u8]) -> bool {
    picture
        .windows(4)
        .any(|w| w[..3] == [0, 0, 1] && w[3] & 0x1f == 5)
}
