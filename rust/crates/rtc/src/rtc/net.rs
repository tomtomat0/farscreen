//! Local addresses and one non-blocking UDP socket per address.

#[cfg_attr(windows, path = "net/windows.rs")]
#[cfg_attr(target_os = "linux", path = "net/linux.rs")]
mod system;

use std::io::{self, ErrorKind};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::ops::RangeInclusive;
use std::sync::Arc;

use crate::wait::Event;

/// Room for a large key frame in one burst.
const SOCKET_BUFFER: i32 = 2 << 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalAddress {
    pub ip: Ipv4Addr,
    /// Name of the adapter as the system shows it.
    pub adapter: String,
    /// The system prefers the route with the lowest metric.
    pub metric: u32,
}

/// IPv4 addresses other devices might reach, best first. Self-assigned ones (169.254.x.x) are
/// left out because ICE refuses them.
pub fn local_addresses() -> io::Result<Vec<LocalAddress>> {
    let mut found = system::addresses()?;
    found.sort_by_key(|a| a.metric);
    Ok(found)
}

fn is_usable(ip: Ipv4Addr) -> bool {
    !(ip.is_link_local() || ip.is_loopback() || ip.is_unspecified())
}

pub(super) struct Socket {
    pub address: SocketAddr,
    socket: UdpSocket,
    /// The socket is unregistered from the event before the event can go away.
    _ready: Arc<Event>,
}

impl Socket {
    /// `ready` is set whenever something arrives. One event can serve many sockets.
    pub fn bind(
        ip: Ipv4Addr,
        ports: Option<&RangeInclusive<u16>>,
        ready: &Arc<Event>,
    ) -> io::Result<Self> {
        let socket = match ports {
            None => UdpSocket::bind((ip, 0))?,
            Some(ports) => ports
                .clone()
                .find_map(|port| UdpSocket::bind(SocketAddrV4::new(ip, port)).ok())
                .ok_or(ErrorKind::AddrInUse)?,
        };
        system::prepare(&socket, ready)?;
        Ok(Self {
            address: socket.local_addr()?,
            socket,
            _ready: ready.clone(),
        })
    }

    /// The next waiting datagram, or None when there is none.
    pub fn receive(&self, buffer: &mut [u8]) -> Option<(usize, SocketAddr)> {
        // Windows reports a closed port at the other end as an error of the next receive call.
        // Those errors are skipped, with a limit in case one is permanent.
        for _ in 0..64 {
            match self.socket.recv_from(buffer) {
                Ok(received) => return Some(received),
                Err(e) if e.kind() == ErrorKind::WouldBlock => return None,
                Err(_) => {}
            }
        }
        None
    }

    pub fn send(&self, data: &[u8], to: SocketAddr) -> io::Result<()> {
        system::send(&self.socket, data, to)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wait::{Timer, wait};
    use std::time::{Duration, Instant};

    #[test]
    #[ignore = "needs the networks of this computer: Windows may ask about the firewall"]
    fn lists_addresses_that_can_be_bound() {
        let ready = Arc::new(Event::new().unwrap());
        for address in local_addresses().unwrap() {
            assert!(!address.ip.is_loopback());
            Socket::bind(address.ip, None, &ready).unwrap();
        }
    }

    #[test]
    fn two_sockets_share_an_event_and_survive_a_closed_port() {
        let (ready, timer) = (Arc::new(Event::new().unwrap()), Timer::new().unwrap());
        let soon = || Some(Instant::now() + Duration::from_secs(2));
        let a = Socket::bind(Ipv4Addr::LOCALHOST, None, &ready).unwrap();
        let b = Socket::bind(Ipv4Addr::LOCALHOST, None, &ready).unwrap();
        let gone = UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let mut buffer = [0; 16];
        assert!(a.receive(&mut buffer).is_none());
        a.send(b"lost", gone).unwrap();
        for (from, to) in [(&a, &b), (&b, &a)] {
            from.send(b"one", to.address).unwrap();
            from.send(b"two", to.address).unwrap();
            let mut got = 0;
            while got < 2 {
                assert!(wait(&ready, &timer, soon()), "only {got} arrived");
                while to.receive(&mut buffer).is_some() {
                    got += 1;
                }
            }
        }
    }
}
