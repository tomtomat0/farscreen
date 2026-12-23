//! Local addresses from `getifaddrs`, and sockets in the epoll set of an event.

use std::cell::Cell;
use std::ffi::CStr;
use std::fs;
use std::io::{self, ErrorKind};
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::os::fd::{AsFd, AsRawFd};
use std::ptr::null_mut;

use super::{LocalAddress, SOCKET_BUFFER, is_usable};
use crate::wait::Event;

/// How long one packet may wait for room in the socket, in milliseconds.
const ROOM: i32 = 10;

/// In any order.
pub(super) fn addresses() -> io::Result<Vec<LocalAddress>> {
    // Without it, only the order is lost.
    let routes = fs::read_to_string("/proc/net/route").unwrap_or_default();
    let mut list = null_mut();
    // SAFETY: on success, the list is valid until it is freed below.
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let mut found = Vec::new();
    let mut next = list.cast_const();
    // SAFETY: see above. Addresses of the family AF_INET are a `sockaddr_in`.
    unsafe {
        while let Some(entry) = next.as_ref() {
            next = entry.ifa_next;
            // Running means that there is a carrier: a cable or a network.
            let up = (libc::IFF_UP | libc::IFF_RUNNING) as u32;
            if entry.ifa_flags & up != up || entry.ifa_flags & libc::IFF_LOOPBACK as u32 != 0 {
                continue;
            }
            let Some(address) = entry.ifa_addr.as_ref() else {
                continue;
            };
            if i32::from(address.sa_family) != libc::AF_INET {
                continue;
            }
            let address = entry.ifa_addr.cast::<libc::sockaddr_in>().read_unaligned();
            let ip = Ipv4Addr::from(u32::from_be(address.sin_addr.s_addr));
            if !is_usable(ip) {
                continue;
            }
            let adapter = CStr::from_ptr(entry.ifa_name)
                .to_string_lossy()
                .into_owned();
            found.push(LocalAddress {
                ip,
                metric: metric(&routes, &adapter),
                adapter,
            });
        }
        libc::freeifaddrs(list);
    }
    Ok(found)
}

/// The metric of the way out through this adapter. Adapters without one, such as those of
/// containers, come last.
fn metric(routes: &str, adapter: &str) -> u32 {
    let default_routes = routes.lines().skip(1).filter_map(|line| {
        let mut fields = line.split_ascii_whitespace();
        let (name, to) = (fields.next()?, fields.next()?);
        let metric = fields.nth(4)?.parse().ok()?;
        (name == adapter && to == "00000000").then_some(metric)
    });
    default_routes.min().unwrap_or(u32::MAX)
}

/// Room in the buffers, no waiting, and `ready` is set while there is something to read.
pub(super) fn prepare(socket: &UdpSocket, ready: &Event) -> io::Result<()> {
    let bytes = SOCKET_BUFFER;
    for option in [libc::SO_SNDBUF, libc::SO_RCVBUF] {
        // Only an optimisation. The system gives less than asked for, 208 kB usually.
        // SAFETY: the value is an int that outlives the call.
        unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                option,
                (&raw const bytes).cast(),
                size_of_val(&bytes) as libc::socklen_t,
            )
        };
    }
    socket.set_nonblocking(true)?;
    ready.watch(socket.as_fd())
}

thread_local! {
    /// The last packet of this thread found no room in time.
    static STUCK: Cell<bool> = const { Cell::new(false) };
}

/// The buffer is too small for a large key frame, so a packet may wait a moment for its turn. When
/// the network does not take anything at all, the packets are lost at once, like on the way.
pub(super) fn send(socket: &UdpSocket, data: &[u8], to: SocketAddr) -> io::Result<()> {
    let mut result = socket.send_to(data, to);
    let full = |result: &io::Result<usize>| matches!(result, Err(err) if err.kind() == ErrorKind::WouldBlock);
    if full(&result) && !STUCK.get() {
        let mut poll = libc::pollfd {
            fd: socket.as_raw_fd(),
            events: libc::POLLOUT,
            revents: 0,
        };
        // SAFETY: the socket is open. Whatever the call says, the next try decides.
        unsafe { libc::poll(&mut poll, 1, ROOM) };
        result = socket.send_to(data, to);
    }
    STUCK.set(full(&result));
    result.map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROUTES: &str = "\
Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT
wlan0\t00000000\t0100A8C0\t0003\t0\t0\t600\t00000000\t0\t0\t0
eth0\t00000000\t0100A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0
docker0\t000011AC\t00000000\t0001\t0\t0\t0\t0000FFFF\t0\t0\t0
eth0\t0000A8C0\t00000000\t0001\t0\t0\t50\t00FFFFFF\t0\t0\t0
";

    #[test]
    fn the_way_out_of_the_computer_comes_first() {
        assert_eq!(metric(ROUTES, "eth0"), 100);
        assert_eq!(metric(ROUTES, "wlan0"), 600);
        assert_eq!(metric(ROUTES, "docker0"), u32::MAX);
        assert_eq!(metric("", "eth0"), u32::MAX);
        assert_eq!(metric("a\nbroken line\neth0 00000000\n", "eth0"), u32::MAX);
    }

    /// Only lists. Nothing is bound to a real network.
    #[test]
    fn lists_no_address_that_others_cannot_reach() {
        let found = super::super::local_addresses().unwrap();
        println!("{found:?}");
        assert!(found.iter().all(|a| is_usable(a.ip) && a.adapter != "lo"));
        assert!(found.is_sorted_by_key(|a| a.metric));
    }

    /// More than fits into the buffers of the socket: the receiver takes it from another thread.
    #[test]
    fn a_burst_waits_for_room() {
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
        let event = Event::new().unwrap();
        prepare(&sender, &event).unwrap();
        let to = receiver.local_addr().unwrap();
        for _ in 0..2000 {
            send(&sender, &[1; 1200], to).unwrap();
        }
    }
}
