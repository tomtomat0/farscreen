//! Local addresses from the IP helper, and sockets that report to a Windows event.

use std::io::{self, ErrorKind};
use std::net::{Ipv4Addr, UdpSocket};
use std::os::windows::io::AsRawSocket;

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

use super::{LocalAddress, SOCKET_BUFFER, is_usable};
use crate::wait::Event;

/// In any order.
pub(super) fn addresses() -> io::Result<Vec<LocalAddress>> {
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
            return Ok(unsafe { read_adapters(first) });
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
                if !is_usable(ip) {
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

/// Room in the buffers, no waiting, and `ready` is set whenever something arrives. The event must
/// outlive the socket.
pub(super) fn prepare(socket: &UdpSocket, ready: &Event) -> io::Result<()> {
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
    Ok(())
}

pub(super) fn send(socket: &UdpSocket, data: &[u8], to: std::net::SocketAddr) -> io::Result<()> {
    socket.send_to(data, to).map(drop)
}
