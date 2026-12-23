//! The UDP sockets of mDNS and SSDP, one set per local address, and the tasks that read them.

use crate::dns::{DnsMessage, DnsQuestion, decode_message, query_packets};
use crate::ssdp::{SsdpMessage, parse_ssdp, search_request};
use farscreen_core::{Lease, spawn_scoped};
use socket2::{Domain, Protocol, SockAddr, Socket, Type};
use std::cell::Cell;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::rc::Rc;
use tokio::net::UdpSocket;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;
#[cfg(target_os = "linux")]
pub(crate) use linux::adapter_index;
#[cfg(target_os = "linux")]
use linux::{bind_address, bind_shared, goes_on};
#[cfg(windows)]
pub(crate) use windows::adapter_index;
#[cfg(windows)]
use windows::{bind_address, bind_shared, goes_on};

/// For tests: from now on every adapter seems to have this number.
#[cfg(all(test, target_os = "linux"))]
pub(crate) fn adapter_number_for_tests(index: u32) {
    linux::ADAPTER.set(Some(index));
}

/// Where discovery listens and sends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SocketOptions {
    /// Open sockets at all. A development copy without `--lan` looks for nobody.
    pub enabled: bool,
    /// Listen on every address, as the installed app does. Otherwise only on the addresses that
    /// `NetworkInfo` lists, so a test run with 127.0.0.1 never makes Windows ask about the firewall.
    /// On Linux the shared ports are bound to their group either way and join it only on the
    /// addresses that `NetworkInfo` lists.
    pub listen_any: bool,
    /// Group and port of mDNS.
    pub mdns: SocketAddrV4,
    /// Group and port of SSDP.
    pub ssdp: SocketAddrV4,
}

impl Default for SocketOptions {
    fn default() -> Self {
        Self {
            enabled: true,
            listen_any: true,
            mdns: SocketAddrV4::new(Ipv4Addr::new(224, 0, 0, 251), 5353),
            ssdp: SocketAddrV4::new(Ipv4Addr::new(239, 255, 255, 250), 1900),
        }
    }
}

/// What came in.
pub(crate) enum Packet {
    Mdns {
        message: DnsMessage,
        /// Came to our own port: TTLs are capped by the responder.
        legacy: bool,
    },
    Ssdp(SsdpMessage),
}

/// Hands a packet to the owner; false once it takes nothing any more.
pub(crate) type Deliver = Rc<dyn Fn(Packet) -> bool>;

const MAX_PACKET: usize = 1400;
const MDNS_TTL: u32 = 255;
const SSDP_TTL: u32 = 4;

struct MdnsLink {
    /// Shares the mDNS port: hears announcements and multicast answers. `None` when it is taken.
    shared: Option<Rc<UdpSocket>>,
    /// Own port: answers come back by unicast. Works when the mDNS port is not available, and on
    /// Windows also when the firewall drops inbound multicast, because replies to our own
    /// datagrams are let in. Linux does not see an answer from another address than the group as
    /// such a reply: a firewall that drops everything unasked drops it too.
    own: Option<Rc<UdpSocket>>,
}

/// The open sockets. Dropping this closes them and ends their readers.
pub(crate) struct Sockets {
    options: SocketOptions,
    mdns: Vec<MdnsLink>,
    searchers: Vec<Rc<UdpSocket>>,
    /// Kept only to be listed in tests; their readers keep them open.
    _listeners: Vec<Rc<UdpSocket>>,
    _readers: Vec<Lease>,
}

fn udp(
    bind: SocketAddrV4,
    shared: bool,
    interface: Ipv4Addr,
    ttl: u32,
    join: &[(Ipv4Addr, Ipv4Addr)],
) -> io::Result<UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    let bind = SockAddr::from(bind);
    if shared {
        bind_shared(&socket, &bind)?;
    } else {
        socket.bind(&bind)?;
    }
    // Without its interface a multicast send would leave through the default one, to the LAN.
    socket.set_multicast_if_v4(&interface)?;
    socket.set_multicast_ttl_v4(ttl)?;
    for (group, on) in join {
        if let Err(error) = socket.join_multicast_v4(group, on) {
            tracing::debug!("cannot join {group} on {on}: {error}");
        }
    }
    socket.set_nonblocking(true)?;
    UdpSocket::from_std(socket.into())
}

fn open(what: &str, made: io::Result<UdpSocket>) -> Option<Rc<UdpSocket>> {
    match made {
        Ok(socket) => Some(Rc::new(socket)),
        Err(error) => {
            tracing::debug!("{what}: {error}");
            None
        }
    }
}

async fn read(
    socket: Rc<UdpSocket>,
    parse: impl Fn(&[u8], SocketAddr) -> Option<Packet>,
    deliver: Deliver,
) -> farscreen_core::Result<()> {
    let mut buffer = vec![0; 9000];
    loop {
        match socket.recv_from(&mut buffer).await {
            Ok((size, from)) => {
                let Some(packet) = parse(&buffer[..size], from) else {
                    continue;
                };
                if !deliver(packet) {
                    return Ok(());
                }
            }
            Err(error) if goes_on(&error) => {}
            Err(error) => {
                tracing::debug!("a discovery socket stopped: {error}");
                return Ok(());
            }
        }
    }
}

impl Sockets {
    /// Opens what it can on each address. A socket that cannot be opened is left out.
    pub(crate) fn open(addresses: &[Ipv4Addr], options: &SocketOptions, deliver: &Deliver) -> Self {
        let (mdns_group, ssdp_group) = (*options.mdns.ip(), *options.ssdp.ip());
        let mut readers = Vec::new();
        // Anybody can send us junk; it is mentioned once.
        let bad_packets = Rc::new(Cell::new(0_u32));
        let mut listen_mdns = |socket: &Rc<UdpSocket>, legacy: bool| {
            let bad = bad_packets.clone();
            let parse = move |data: &[u8], from: SocketAddr| match decode_message(data) {
                Ok(message) => Some(Packet::Mdns { message, legacy }),
                Err(error) => {
                    if bad.replace(bad.get() + 1) == 0 {
                        tracing::debug!("ignoring a malformed packet from {}: {error}", from.ip());
                    }
                    None
                }
            };
            let task = read(socket.clone(), parse, deliver.clone());
            readers.push(spawn_scoped("reading mDNS", task));
        };
        let mut mdns = Vec::new();
        for &address in addresses {
            let shared_at = SocketAddrV4::new(
                bind_address(mdns_group, address, options.listen_any),
                options.mdns.port(),
            );
            let join = [(mdns_group, address)];
            let shared = udp(shared_at, true, address, MDNS_TTL, &join);
            let shared = open(&format!("mDNS port on {address}"), shared);
            let own = udp(SocketAddrV4::new(address, 0), false, address, MDNS_TTL, &[]);
            let own = open(&format!("own mDNS port on {address}"), own);
            for (socket, legacy) in [(&shared, false), (&own, true)] {
                if let Some(socket) = socket {
                    listen_mdns(socket, legacy);
                }
            }
            mdns.push(MdnsLink { shared, own });
        }

        let mut listen_ssdp = |socket: &Rc<UdpSocket>| {
            let parse =
                |data: &[u8], from: SocketAddr| parse_ssdp(data, from.ip()).map(Packet::Ssdp);
            readers.push(spawn_scoped(
                "reading SSDP",
                read(socket.clone(), parse, deliver.clone()),
            ));
        };
        let mut searchers = Vec::new();
        for &address in addresses {
            let searcher = udp(SocketAddrV4::new(address, 0), false, address, SSDP_TTL, &[]);
            if let Some(socket) = open(&format!("SSDP search on {address}"), searcher) {
                listen_ssdp(&socket);
                searchers.push(socket);
            }
        }
        // Devices are still found by searching when the port of announcements is taken.
        let port = options.ssdp.port();
        let listeners: Vec<(Ipv4Addr, Vec<(Ipv4Addr, Ipv4Addr)>)> = if options.listen_any {
            let join = addresses.iter().map(|&a| (ssdp_group, a)).collect();
            match addresses.first() {
                Some(&first) => vec![(first, join)],
                None => Vec::new(),
            }
        } else {
            addresses
                .iter()
                .map(|&a| (a, vec![(ssdp_group, a)]))
                .collect()
        };
        let mut kept = Vec::new();
        for (interface, join) in listeners {
            let at = bind_address(ssdp_group, interface, options.listen_any);
            let listener = udp(
                SocketAddrV4::new(at, port),
                true,
                interface,
                SSDP_TTL,
                &join,
            );
            if let Some(socket) = open(&format!("SSDP port on {at}"), listener) {
                listen_ssdp(&socket);
                kept.push(socket);
            }
        }
        Self {
            options: options.clone(),
            mdns,
            searchers,
            _listeners: kept,
            _readers: readers,
        }
    }

    /// Every open socket: where it is bound and its multicast interface.
    #[cfg(test)]
    pub(crate) fn opened(&self) -> Vec<(SocketAddr, Ipv4Addr)> {
        let links = self.mdns.iter().flat_map(|l| [&l.shared, &l.own]).flatten();
        let all = links.chain(&self.searchers).chain(&self._listeners);
        all.map(|s| {
            let interface = socket2::SockRef::from(&**s).multicast_if_v4();
            (s.local_addr().unwrap(), interface.unwrap())
        })
        .collect()
    }

    /// Asks every link: from the shared port for multicast answers, from our own for unicast ones.
    pub(crate) fn query(&self, questions: &[DnsQuestion]) {
        if questions.is_empty() {
            return;
        }
        let to = SocketAddr::V4(self.options.mdns);
        let multicast = query_packets(questions, false, MAX_PACKET);
        let unicast = query_packets(questions, true, MAX_PACKET);
        for link in &self.mdns {
            let pairs = [(&link.shared, &multicast), (&link.own, &unicast)];
            for (socket, packets) in pairs {
                let Some(socket) = socket else { continue };
                for packet in packets {
                    // Not ready or just closed: the schedule asks again soon.
                    let _ = socket.try_send_to(packet, to);
                }
            }
        }
    }

    /// One M-SEARCH per target on every address.
    pub(crate) fn search(&self, targets: &[String]) {
        let to = SocketAddr::V4(self.options.ssdp);
        for socket in &self.searchers {
            for target in targets {
                let request = search_request(self.options.ssdp, target);
                let _ = socket.try_send_to(request.as_bytes(), to);
            }
        }
    }
}
