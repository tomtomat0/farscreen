//! What the shared UDP ports need on Linux, where avahi-daemon, systemd-resolved and browsers
//! often have port 5353 open already.

use socket2::{SockAddr, Socket};
use std::io;
use std::net::Ipv4Addr;

/// "No such device": the adapter was unplugged. The standard library has no name for it.
const ENODEV: i32 = 19;

/// What the kernel knows about each adapter.
const ADAPTERS: &str = "/sys/class/net";

#[cfg(test)]
thread_local! {
    /// The number of every adapter, for tests that take one out and put it back.
    pub(super) static ADAPTER: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
}

/// The number the kernel gave this adapter, 0 when there is none of that name. One that was
/// unplugged and came back has the same name and address but another number, and everything a
/// socket was told about the old one is lost: its groups and where it sends.
pub(crate) fn adapter_index(name: &str) -> u32 {
    #[cfg(test)]
    if let Some(index) = ADAPTER.get() {
        return index;
    }
    let index = std::fs::read_to_string(format!("{ADAPTERS}/{name}/ifindex"));
    index.ok().and_then(|i| i.trim().parse().ok()).unwrap_or(0)
}

/// Binds a socket to a port that other programs use too.
pub(super) fn bind_shared(socket: &Socket, at: &SockAddr) -> io::Result<()> {
    // Otherwise a socket gets the packets of every group that any program joined on any
    // interface, and each of ours would hear what the others hear.
    socket.set_multicast_all_v4(false)?;
    socket.set_reuse_address(true)?;
    match socket.bind(at) {
        // Another program of this user has only SO_REUSEPORT set, and shares with nobody else.
        // Not the first choice: sockets that share this way are one group to the kernel, and
        // some multicast for one of them goes to another (seen with 6.18), so packets of one
        // interface arrive at the socket of the next.
        Err(error) if error.kind() == io::ErrorKind::AddrInUse => {
            socket.set_reuse_port(true)?;
            socket.bind(at)
        }
        bound => bound,
    }
}

/// Where a socket is bound that hears `group`: at the group itself, on whatever interface. Bound
/// to an address of this computer it would hear no multicast at all, and bound to every address
/// it would take unicast answers away from avahi-daemon. Which interfaces it hears is decided by
/// where it joins.
pub(super) fn bind_address(group: Ipv4Addr, _interface: Ipv4Addr, _listen_any: bool) -> Ipv4Addr {
    group
}

/// Whether a socket that reported `error` goes on reading. These tell of an earlier send or of an
/// adapter that went away; the kernel reports each once.
pub(super) fn goes_on(error: &io::Error) -> bool {
    use io::ErrorKind::{
        ConnectionRefused, ConnectionReset, HostUnreachable, Interrupted, NetworkDown,
        NetworkUnreachable,
    };
    matches!(
        error.kind(),
        ConnectionRefused
            | ConnectionReset
            | HostUnreachable
            | Interrupted
            | NetworkDown
            | NetworkUnreachable
    ) || error.raw_os_error() == Some(ENODEV)
}

#[cfg(test)]
mod tests {
    use super::super::{Deliver, Packet, SocketOptions, Sockets};
    use super::*;
    use crate::dns::{DnsMessage, encode_message};
    use socket2::{Domain, Protocol, SockRef, Type};
    use std::cell::Cell;
    use std::net::{SocketAddr, SocketAddrV4};
    use std::rc::Rc;
    use std::time::Duration;
    use tokio::net::UdpSocket;

    const LOOPBACK: Ipv4Addr = Ipv4Addr::LOCALHOST;

    /// Another program on the mDNS port, on every address like avahi-daemon. What it gets by
    /// unicast must stay its own.
    fn other_program(port: u16, options: impl Fn(&Socket) -> io::Result<()>) -> UdpSocket {
        let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).unwrap();
        options(&socket).unwrap();
        let at = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port);
        socket.bind(&SockAddr::from(at)).unwrap();
        socket.set_multicast_if_v4(&LOOPBACK).unwrap();
        socket.set_nonblocking(true).unwrap();
        UdpSocket::from_std(socket.into()).unwrap()
    }

    async fn soon(what: &str, done: impl Fn() -> bool) {
        for _ in 0..200 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("not within two seconds: {what}");
    }

    async fn beside(port: u16, only_reuse_port: bool, options: impl Fn(&Socket) -> io::Result<()>) {
        let mdns = SocketAddrV4::new(Ipv4Addr::new(224, 0, 0, 251), port);
        let other = other_program(port, options);
        other.join_multicast_v4(*mdns.ip(), LOOPBACK).unwrap();
        let heard = Rc::new(Cell::new(0));
        let deliver: Deliver = {
            let heard = heard.clone();
            Rc::new(move |packet| {
                if matches!(packet, Packet::Mdns { legacy: false, .. }) {
                    heard.set(heard.get() + 1);
                }
                true
            })
        };
        let options = SocketOptions {
            mdns,
            ssdp: SocketAddrV4::new(Ipv4Addr::new(239, 255, 255, 250), port + 1),
            ..SocketOptions::default()
        };
        let sockets = Sockets::open(&[LOOPBACK], &options, &deliver);
        assert_eq!(sockets.opened().len(), 4, "every port was free or shared");
        for shared in sockets.mdns.iter().filter_map(|l| l.shared.as_ref()) {
            let shared = SockRef::from(&**shared);
            assert!(!shared.multicast_all_v4().unwrap());
            assert_eq!(shared.reuse_port().unwrap(), only_reuse_port);
        }

        // Multicast reaches both programs.
        let answer = encode_message(&DnsMessage {
            response: true,
            ..DnsMessage::default()
        })
        .unwrap();
        let sender = UdpSocket::bind((LOOPBACK, 0)).await.unwrap();
        SockRef::from(&sender)
            .set_multicast_if_v4(&LOOPBACK)
            .unwrap();
        sender.send_to(&answer, mdns).await.unwrap();
        soon("multicast at our socket", || heard.get() == 1).await;
        let mut buffer = [0; 1500];
        let (size, _) = other.recv_from(&mut buffer).await.unwrap();
        assert_eq!(buffer[..size], answer[..]);

        // Unicast to the port belongs to the other program, although ours was opened later.
        for _ in 0..20 {
            sender.send_to(b"yours", (LOOPBACK, port)).await.unwrap();
        }
        for _ in 0..20 {
            let received = tokio::time::timeout(Duration::from_secs(2), other.recv(&mut buffer));
            assert_eq!(received.await.expect("not taken away").unwrap(), 5);
        }
        assert_eq!(heard.get(), 1);
    }

    #[tokio::test(flavor = "local")]
    async fn shares_the_port_with_a_program_that_reuses_the_address() {
        beside(4838, false, |s| s.set_reuse_address(true)).await;
    }

    #[tokio::test(flavor = "local")]
    async fn shares_the_port_with_a_program_that_reuses_the_port() {
        beside(4848, true, |s| s.set_reuse_port(true)).await;
    }

    #[tokio::test(flavor = "local")]
    async fn shares_the_port_with_a_program_that_does_both_as_avahi() {
        beside(4858, false, |s| {
            s.set_reuse_address(true)?;
            s.set_reuse_port(true)
        })
        .await;
    }

    /// Without the port of mDNS there is still our own one.
    #[tokio::test(flavor = "local")]
    async fn a_port_that_is_not_shared_leaves_the_others_working() {
        let port = 4868;
        let _other = other_program(port, |_| Ok(()));
        let options = SocketOptions {
            mdns: SocketAddrV4::new(Ipv4Addr::new(224, 0, 0, 251), port),
            ssdp: SocketAddrV4::new(Ipv4Addr::new(239, 255, 255, 250), port + 1),
            ..SocketOptions::default()
        };
        let deliver: Deliver = Rc::new(|_| true);
        let sockets = Sockets::open(&[LOOPBACK], &options, &deliver);
        let at = |a: &SocketAddr| a.port() == port;
        let opened = sockets.opened();
        assert_eq!(opened.len(), 3);
        assert!(!opened.iter().any(|(bound, _)| at(bound)));
    }

    /// A send to a port that nobody has open, and one to a network that is not there.
    #[tokio::test(flavor = "local")]
    async fn failed_sends_do_not_end_a_socket() {
        let heard = Rc::new(Cell::new(0));
        let deliver: Deliver = {
            let heard = heard.clone();
            Rc::new(move |_| {
                heard.set(heard.get() + 1);
                true
            })
        };
        let port = 4878;
        let options = SocketOptions {
            mdns: SocketAddrV4::new(Ipv4Addr::new(224, 0, 0, 251), port),
            ssdp: SocketAddrV4::new(Ipv4Addr::new(239, 255, 255, 250), port + 1),
            ..SocketOptions::default()
        };
        let sockets = Sockets::open(&[LOOPBACK], &options, &deliver);
        let own = sockets.mdns[0].own.clone().unwrap();
        let closed = UdpSocket::bind((LOOPBACK, 0)).await.unwrap();
        let nobody = closed.local_addr().unwrap();
        drop(closed);
        let _ = own.send_to(b"nobody", nobody).await;
        // Bound to loopback, so every other network is out of reach.
        assert!(own.send_to(b"away", "192.0.2.1:9").await.is_err());
        tokio::time::sleep(Duration::from_millis(50)).await;
        let sender = UdpSocket::bind((LOOPBACK, 0)).await.unwrap();
        let answer = encode_message(&DnsMessage {
            response: true,
            ..DnsMessage::default()
        });
        let to = own.local_addr().unwrap();
        sender.send_to(&answer.unwrap(), to).await.unwrap();
        soon("a packet after the failed sends", || heard.get() == 1).await;
    }

    #[test]
    fn news_about_the_network_does_not_end_a_socket() {
        // ENODEV, ENETDOWN, ENETUNREACH, ECONNRESET, ECONNREFUSED, EHOSTUNREACH.
        for number in [19, 100, 101, 104, 111, 113] {
            let error = io::Error::from_raw_os_error(number);
            assert!(goes_on(&error), "{error}");
        }
        // EBADF, ENOTSOCK: reading again would spin.
        for number in [9, 88] {
            let error = io::Error::from_raw_os_error(number);
            assert!(!goes_on(&error), "{error}");
        }
    }
}
