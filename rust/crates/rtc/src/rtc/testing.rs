//! The receiver's part of a connection, played by str0m. Only 127.0.0.1 is used: Windows would ask
//! about the firewall for every new test program that listens anywhere else.

use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, unbounded};
use str0m::change::SdpOffer;
use str0m::media::{KeyframeRequestKind, MediaKind, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, Input, Output, Rtc};

use super::{RtcEvent, RtcOptions, RtcPeer, RtcSignal, RtcState};

pub(crate) fn options() -> RtcOptions {
    RtcOptions {
        network: false,
        ..RtcOptions::default()
    }
}

pub(crate) struct Page {
    rtc: Rtc,
    socket: UdpSocket,
    address: SocketAddr,
    medias: Vec<(Mid, MediaKind)>,
    /// RTP time and content of everything that arrived.
    pub audio: Vec<(u64, Vec<u8>)>,
    pub video: Vec<(u64, Vec<u8>)>,
}

impl Page {
    pub fn new() -> Self {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        // Not a read timeout: Windows may lose a datagram that comes in the moment it runs out.
        socket.set_nonblocking(true).unwrap();
        let address = socket.local_addr().unwrap();
        let mut rtc = Rtc::builder().build(Instant::now());
        rtc.add_local_candidate(Candidate::host(address, Protocol::Udp).unwrap());
        Self {
            rtc,
            socket,
            address,
            medias: Vec::new(),
            audio: Vec::new(),
            video: Vec::new(),
        }
    }

    /// Answers like a browser. An error means that it would refuse the offer.
    pub fn answer(&mut self, offer: &str) -> Result<RtcSignal, str0m::RtcError> {
        let offer = SdpOffer::from_sdp_string(offer).unwrap();
        let answer = self.rtc.sdp_api().accept_offer(offer)?;
        Ok(RtcSignal::Answer {
            sdp: answer.to_sdp_string(),
        })
    }

    pub fn candidate(&mut self, line: &str) {
        self.rtc
            .add_remote_candidate(Candidate::from_sdp_string(line).unwrap());
    }

    pub fn ask_for_key_frame(&mut self) {
        let (mid, _) = *self
            .medias
            .iter()
            .find(|(_, kind)| *kind == MediaKind::Video)
            .unwrap();
        self.rtc
            .writer(mid)
            .unwrap()
            .request_keyframe(None, KeyframeRequestKind::Pli)
            .unwrap();
    }

    /// Sends, receives for a millisecond at most and keeps the timers going.
    pub fn turn(&mut self) {
        let due = loop {
            match self.rtc.poll_output().unwrap() {
                Output::Timeout(at) => break at,
                Output::Transmit(packet) => {
                    let _ = self.socket.send_to(&packet.contents, packet.destination);
                }
                Output::Event(Event::MediaAdded(media)) => {
                    self.medias.push((media.mid, media.kind));
                }
                Output::Event(Event::MediaData(data)) => {
                    let entry = (data.time.numer(), data.data.to_vec());
                    match self.medias.iter().find(|(mid, _)| *mid == data.mid) {
                        Some((_, MediaKind::Audio)) => self.audio.push(entry),
                        _ => self.video.push(entry),
                    }
                }
                Output::Event(_) => {}
            }
        };
        let mut buffer = [0; 2048];
        let input = match self.socket.recv_from(&mut buffer) {
            Ok((length, source)) => {
                let Ok(contents) = buffer[..length].try_into() else {
                    return;
                };
                Input::Receive(
                    Instant::now(),
                    Receive {
                        proto: Protocol::Udp,
                        source,
                        destination: self.address,
                        contents,
                    },
                )
            }
            Err(_) if Instant::now() >= due => Input::Timeout(Instant::now()),
            Err(_) => return std::thread::sleep(Duration::from_millis(1)),
        };
        self.rtc.handle_input(input).unwrap();
    }
}

/// One sending end and what it says.
pub(crate) struct Sender {
    pub peer: RtcPeer,
    pub events: Receiver<RtcEvent>,
    pub states: Vec<RtcState>,
}

impl Sender {
    pub fn new(options: RtcOptions) -> Self {
        let (tell, events) = unbounded();
        let peer = RtcPeer::start(options, move |event| {
            let _ = tell.send(event);
        })
        .unwrap();
        Self {
            peer,
            events,
            states: Vec::new(),
        }
    }

    /// The next offer. Candidates on the way are passed on.
    pub fn offer(&mut self) -> Option<String> {
        let end = Instant::now() + Duration::from_secs(2);
        while let Ok(event) = self.events.recv_deadline(end) {
            match event {
                RtcEvent::Signal(RtcSignal::Offer { sdp }) => return Some(sdp),
                RtcEvent::State(state) => self.states.push(state),
                _ => {}
            }
        }
        None
    }

    /// Lets the page answer whatever comes until `done`, or false after 12 seconds.
    pub fn until(&mut self, page: &mut Page, mut done: impl FnMut(&Self, &Page) -> bool) -> bool {
        let end = Instant::now() + Duration::from_secs(12);
        while Instant::now() < end {
            while let Ok(event) = self.events.try_recv() {
                match event {
                    RtcEvent::Signal(RtcSignal::Offer { sdp }) => {
                        // Like the real page, which shows nothing any more after a refused offer.
                        match page.answer(&sdp) {
                            Ok(answer) => self.peer.signal(answer),
                            Err(err) => panic!("the page refuses the offer: {err}"),
                        }
                    }
                    RtcEvent::Signal(RtcSignal::Candidate { candidate, .. }) => {
                        page.candidate(&candidate);
                    }
                    RtcEvent::State(state) => self.states.push(state),
                    _ => {}
                }
            }
            page.turn();
            if done(self, page) {
                return true;
            }
        }
        false
    }

    pub fn connects(&mut self, page: &mut Page) -> bool {
        self.until(page, |s, _| s.states.last() == Some(&RtcState::Connected))
    }
}
