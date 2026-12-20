//! Local addresses and one non-blocking UDP socket per address.

use std::io::{self, ErrorKind};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::ops::RangeInclusive;
use std::os::windows::io::AsRawSocket;
use std::sync::Arc;

use windows::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_NO_DATA, NO_ERROR};
use windows::Win32::NetworkManagement::IpHelper::{
    GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses,
    IF_TYPE_SOFTWARE_LOOPBACK, IP_ADAPTER_ADDRESSES_LH,
};
use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows::Win32::Networking::WinSock::{
    AF_INET, FD_READ, IpDadStatePreferred, SO_RCVBUF, SO_SNDBUF, SOCKADDR_IN, SOCKET, SOL_SOCKET,
    WSAEVENT, WSAEventSelect, setsockopt,
};

use crate::wait::Event;

/// Room for a large key frame in one burst.
const SOCKET_BUFFER: i32 = 2 << 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalAddress {
    pub ip: Ipv4Addr,
    /// Name of the adapter as Windows shows it.
    pub adapter: String,
    /// Windows prefers the route with the lowest metric.
    pub metric: u32,
}

/// IPv4 addresses other devices might reach, best first. Self-assigned ones (169.254.x.x) are
/// left out because ICE refuses them.
pub fn local_addresses() -> io::Result<Vec<LocalAddress>> {
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut bytes = 16 * 1024u32;
    // Adapters can appear between two calls, so the size may have to grow more than once.
    for _ in 0..4 {
        let mut buffer = vec![0u64; bytes.div_ceil(8) as usize];
        let first = buffer.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        // SAFETY: the buffer is aligned and has at least the size passed along.
        let status =
            unsafe { GetAdaptersAddresses(AF_INET.0.into(), flags, None, Some(first), &mut bytes) };
        if status == NO_ERROR.0 {
            // SAFETY: the list lives in `buffer`, which outlives the call.
            let mut found = unsafe { read_adapters(first) };
            found.sort_by_key(|a| a.metric);
            return Ok(found);
        }
        if status == ERROR_NO_DATA.0 {
            return Ok(Vec::new());
        }
        if status != ERROR_BUFFER_OVERFLOW.0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
    }
    Err(io::Error::from(ErrorKind::Interrupted))
}

/// # Safety
/// `adapter` must be null or the start of a list written by `GetAdaptersAddresses`.
unsafe fn read_adapters(mut adapter: *const IP_ADAPTER_ADDRESSES_LH) -> Vec<LocalAddress> {
    let mut found = Vec::new();
    unsafe {
        while let Some(a) = adapter.as_ref() {
            adapter = a.Next;
            if a.OperStatus != IfOperStatusUp || a.IfType == IF_TYPE_SOFTWARE_LOOPBACK {
                continue;
            }
            let mut unicast = a.FirstUnicastAddress;
            while let Some(u) = unicast.as_ref() {
                unicast = u.Next;
                if u.DadState != IpDadStatePreferred {
                    continue; // duplicate or not ready: binding would fail
                }
                let Some(address) = u.Address.lpSockaddr.cast::<SOCKADDR_IN>().as_ref() else {
                    continue;
                };
                if address.sin_family != AF_INET {
                    continue;
                }
                let ip = Ipv4Addr::from(u32::from_be(address.sin_addr.S_un.S_addr));
                if ip.is_link_local() || ip.is_loopback() || ip.is_unspecified() {
                    continue;
                }
                let adapter = a.FriendlyName.to_string().unwrap_or_default();
                found.push(LocalAddress {
                    ip,
                    adapter,
                    metric: a.Ipv4Metric,
                });
            }
        }
    }
    found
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
        let raw = SOCKET(socket.as_raw_socket() as usize);
        // SAFETY: the socket and the event are valid. Both are kept until the socket is closed.
        unsafe {
            for option in [SO_SNDBUF, SO_RCVBUF] {
                // Only an optimisation, so a refusal does not matter.
                let _ = setsockopt(raw, SOL_SOCKET, option, Some(&SOCKET_BUFFER.to_ne_bytes()));
            }
            // This also makes the socket non-blocking.
            if WSAEventSelect(
                raw,
                Some(WSAEVENT(ready.handle().0 as isize)),
                FD_READ as i32,
            ) != 0
            {
                return Err(io::Error::last_os_error());
            }
        }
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
        self.socket.send_to(data, to).map(drop)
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
