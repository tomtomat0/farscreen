//! A network with a speed limit, for testing on one computer: a relay between the page and the
//! sender that forwards media only as fast as it is told.
//!
//! Both sides are told nothing of each other's addresses, only the relay's, so that no traffic
//! can go around it. The receive buffer of each relay socket is the queue of the slow link: it
//! holds 64 KB, and what does not fit is lost, like in a router.

use std::collections::HashMap;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use farscreen_rtc::rtc::RtcSignal;
use parking_lot::Mutex;

const POLL: Duration = Duration::from_millis(500);
/// Time saved up while nothing was sent. Waking up late must not cost speed.
const BURST: Duration = Duration::from_millis(20);

struct Shared {
    /// 0 means no limit.
    kbps: Arc<AtomicU32>,
    /// When the link has finished sending what it was given.
    free_at: Mutex<Instant>,
    stop: AtomicBool,
    page_side: UdpSocket,
}

/// One relay, for one connection. Dropping it cuts the connection.
pub struct SlowLink {
    shared: Arc<Shared>,
    address: SocketAddr,
    sender: Arc<Mutex<Option<SocketAddr>>>,
}

impl SlowLink {
    pub fn start(ip: Ipv4Addr, kbps: Arc<AtomicU32>) -> io::Result<Self> {
        let page_side = UdpSocket::bind((ip, 0))?;
        page_side.set_read_timeout(Some(POLL))?;
        let address = page_side.local_addr()?;
        let shared = Arc::new(Shared {
            kbps,
            free_at: Mutex::new(Instant::now()),
            stop: AtomicBool::new(false),
            page_side,
        });
        let sender = Arc::new(Mutex::new(None));
        let (link, target) = (shared.clone(), sender.clone());
        std::thread::spawn(move || from_page(ip, &link, &target));
        Ok(Self {
            shared,
            address,
            sender,
        })
    }

    /// Rewrites a signal from the sender for the page. None when the page must not see it.
    pub fn to_page(&self, signal: RtcSignal) -> Option<RtcSignal> {
        match signal {
            RtcSignal::Offer { sdp } => Some(RtcSignal::Offer {
                sdp: without_candidates(&sdp),
            }),
            RtcSignal::Candidate {
                candidate,
                sdp_mid,
                sdp_mline_index,
            } => {
                let address = candidate_address(&candidate)?;
                if address.ip() != self.address.ip() || self.sender.lock().is_some() {
                    return None;
                }
                *self.sender.lock() = Some(address);
                let (ip, port) = (self.address.ip(), self.address.port());
                Some(RtcSignal::Candidate {
                    candidate: format!("candidate:1 1 udp 2130706431 {ip} {port} typ host"),
                    sdp_mid,
                    sdp_mline_index,
                })
            }
            other => Some(other),
        }
    }

    /// Rewrites a signal from the page for the sender.
    pub fn to_sender(&self, signal: RtcSignal) -> Option<RtcSignal> {
        match signal {
            RtcSignal::Answer { sdp } => Some(RtcSignal::Answer {
                sdp: without_candidates(&sdp),
            }),
            RtcSignal::Candidate { .. } => None,
            other => Some(other),
        }
    }
}

impl Drop for SlowLink {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
    }
}

fn without_candidates(sdp: &str) -> String {
    sdp.split_inclusive("\r\n")
        .filter(|line| !line.starts_with("a=candidate:"))
        .collect()
}

fn candidate_address(candidate: &str) -> Option<SocketAddr> {
    let mut words = candidate.split(' ').skip(4);
    let ip = words.next()?.parse().ok()?;
    Some(SocketAddr::new(ip, words.next()?.parse().ok()?))
}

/// Every address of the page gets a socket of its own towards the sender, so that answers find
/// their way back.
fn from_page(ip: Ipv4Addr, shared: &Arc<Shared>, sender: &Mutex<Option<SocketAddr>>) {
    let mut ways: HashMap<SocketAddr, Arc<UdpSocket>> = HashMap::new();
    let mut buffer = [0; 2048];
    while !shared.stop.load(Ordering::Relaxed) {
        // Errors are timeouts, or replies that a closed port does not exist.
        let Ok((length, page)) = shared.page_side.recv_from(&mut buffer) else {
            continue;
        };
        let Some(to) = *sender.lock() else { continue };
        let way = match ways.get(&page) {
            Some(way) => way,
            None => match open_way(ip, shared, page) {
                Ok(way) => ways.entry(page).or_insert(way),
                Err(err) => {
                    tracing::warn!(%err, "the slow link cannot open a socket");
                    continue;
                }
            },
        };
        let _ = way.send_to(&buffer[..length], to);
    }
}

fn open_way(ip: Ipv4Addr, shared: &Arc<Shared>, page: SocketAddr) -> io::Result<Arc<UdpSocket>> {
    let socket = Arc::new(UdpSocket::bind((ip, 0))?);
    socket.set_read_timeout(Some(POLL))?;
    let (way, shared) = (socket.clone(), shared.clone());
    std::thread::spawn(move || {
        let mut buffer = [0; 2048];
        while !shared.stop.load(Ordering::Relaxed) {
            let Ok((length, _)) = way.recv_from(&mut buffer) else {
                continue;
            };
            let kbps = shared.kbps.load(Ordering::Relaxed);
            if kbps > 0 {
                let takes = Duration::from_secs_f64(length as f64 * 8.0 / 1000.0 / f64::from(kbps));
                let done = {
                    let mut free_at = shared.free_at.lock();
                    let earliest = Instant::now().checked_sub(BURST).unwrap_or(*free_at);
                    *free_at = (*free_at).max(earliest) + takes;
                    *free_at
                };
                std::thread::sleep(done.saturating_duration_since(Instant::now()));
            }
            let _ = shared.page_side.send_to(&buffer[..length], page);
        }
    });
    Ok(socket)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hides_candidates_in_descriptions() {
        let sdp = "v=0\r\na=candidate:1 1 udp 1 10.0.0.1 5 typ host\r\na=mid:0\r\n";
        assert_eq!(without_candidates(sdp), "v=0\r\na=mid:0\r\n");
    }

    #[test]
    fn reads_the_address_of_a_candidate() {
        let line = "candidate:1 1 udp 2130706431 10.0.0.1 4812 typ host";
        assert_eq!(
            candidate_address(line),
            Some("10.0.0.1:4812".parse().unwrap())
        );
        assert_eq!(
            candidate_address("candidate:1 1 udp 1 x.local 1 typ host"),
            None
        );
    }

    #[test]
    fn limits_the_speed() {
        let ip = Ipv4Addr::LOCALHOST;
        let link = SlowLink::start(ip, Arc::new(AtomicU32::new(8000))).unwrap();
        let sender = UdpSocket::bind((ip, 0)).unwrap();
        let page = UdpSocket::bind((ip, 0)).unwrap();
        *link.sender.lock() = Some(sender.local_addr().unwrap());
        page.send_to(b"hello", link.address).unwrap();
        let (_, way) = sender.recv_from(&mut [0; 64]).unwrap();
        let start = Instant::now();
        let second = Duration::from_secs(1);
        // Twice the limit, so the queue never runs empty.
        std::thread::spawn(move || {
            while start.elapsed() < second * 2 {
                for _ in 0..4 {
                    sender.send_to(&[0; 1000], way).unwrap();
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        let mut packets = 0;
        while start.elapsed() < second {
            page.recv_from(&mut [0; 2048]).unwrap();
            packets += 1;
        }
        assert!(
            (850..1050).contains(&packets),
            "{packets} packets of 1000 bytes"
        );
    }
}
