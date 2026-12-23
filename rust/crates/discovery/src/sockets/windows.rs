//! What the shared UDP ports need on Windows.

use socket2::{SockAddr, Socket};
use std::io;
use std::net::Ipv4Addr;

/// Windows reports a datagram larger than the buffer as an error (WSAEMSGSIZE).
const WSAEMSGSIZE: i32 = 10040;

/// Windows keeps the sockets of an adapter that comes back with its address, so nobody has to look.
pub(crate) fn adapter_index(_name: &str) -> u32 {
    0
}

/// Binds a socket to a port that other programs use too.
pub(super) fn bind_shared(socket: &Socket, at: &SockAddr) -> io::Result<()> {
    socket.set_reuse_address(true)?;
    socket.bind(at)
}

/// Where a socket is bound that hears `_group` on `interface`.
pub(super) fn bind_address(_group: Ipv4Addr, interface: Ipv4Addr, listen_any: bool) -> Ipv4Addr {
    if listen_any {
        Ipv4Addr::UNSPECIFIED
    } else {
        interface
    }
}

/// Whether a socket that reported `error` goes on reading.
pub(super) fn goes_on(error: &io::Error) -> bool {
    // Windows reports an ICMP "port unreachable" for an earlier send this way.
    error.kind() == io::ErrorKind::ConnectionReset || error.raw_os_error() == Some(WSAEMSGSIZE)
}
