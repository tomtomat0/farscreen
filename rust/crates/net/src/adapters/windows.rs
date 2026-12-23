//! The adapter list and the default route, read from Windows. Reading only: no socket is opened
//! and no packet is sent.

use crate::address::{Interface, Kind};
use std::io::{self, ErrorKind};
use std::net::Ipv4Addr;

use windows::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_NO_DATA, NO_ERROR};
use windows::Win32::NetworkManagement::IpHelper::{
    GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses,
    GetBestRoute2, IF_TYPE_SOFTWARE_LOOPBACK, IP_ADAPTER_ADDRESSES_LH, MIB_IPFORWARD_ROW2,
};
use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows::Win32::Networking::WinSock::{
    AF_INET, IN_ADDR, IN_ADDR_0, IpDadStatePreferred, SOCKADDR_IN, SOCKADDR_INET,
};

/// TEST-NET-1: any public address works, and asking for its route sends nothing.
const ROUTE_PROBE_TARGET: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);

/// IPv4 addresses of every adapter that is up, loopback included and marked `internal`.
pub fn interfaces() -> io::Result<Vec<Interface>> {
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut bytes = 16 * 1024u32;
    // Adapters can appear between two calls, so the size may have to grow more than once.
    for _ in 0..4 {
        let mut buffer = vec![0u64; bytes.div_ceil(8) as usize];
        let first = buffer.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        // SAFETY: the buffer is aligned for the struct and has at least the size passed along.
        let status =
            unsafe { GetAdaptersAddresses(AF_INET.0.into(), flags, None, Some(first), &mut bytes) };
        if status == NO_ERROR.0 {
            // SAFETY: the list was written into `buffer`, which outlives the call.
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
unsafe fn read_adapters(mut adapter: *const IP_ADAPTER_ADDRESSES_LH) -> Vec<Interface> {
    let mut found = Vec::new();
    unsafe {
        while let Some(a) = adapter.as_ref() {
            adapter = a.Next;
            if a.OperStatus != IfOperStatusUp {
                continue;
            }
            let name = a.FriendlyName.to_string().unwrap_or_default();
            let length = (a.PhysicalAddressLength as usize).min(a.PhysicalAddress.len());
            let mac = a.PhysicalAddress[..length].to_vec();
            let internal = a.IfType == IF_TYPE_SOFTWARE_LOOPBACK;
            let mut unicast = a.FirstUnicastAddress;
            while let Some(u) = unicast.as_ref() {
                unicast = u.Next;
                if u.DadState != IpDadStatePreferred {
                    continue; // duplicate or not ready yet: nobody can reach it
                }
                let Some(address) = u.Address.lpSockaddr.cast::<SOCKADDR_IN>().as_ref() else {
                    continue;
                };
                if address.sin_family != AF_INET {
                    continue;
                }
                found.push(Interface {
                    name: name.clone(),
                    address: Ipv4Addr::from(u32::from_be(address.sin_addr.S_un.S_addr)),
                    prefix: u.OnLinkPrefixLength,
                    mac: mac.clone(),
                    internal,
                    kind: Kind::Unknown,
                });
            }
        }
    }
    found
}

/// The address of ours that Windows would use to reach the internet; `None` without a route.
pub fn default_route() -> Option<Ipv4Addr> {
    let target = SOCKADDR_IN {
        sin_family: AF_INET,
        sin_port: 0,
        sin_addr: IN_ADDR {
            S_un: IN_ADDR_0 {
                S_addr: u32::from(ROUTE_PROBE_TARGET).to_be(),
            },
        },
        sin_zero: [0; 8],
    };
    let destination = SOCKADDR_INET { Ipv4: target };
    let mut route = MIB_IPFORWARD_ROW2::default();
    let mut source = SOCKADDR_INET::default();
    // SAFETY: every pointer refers to a live local of the right type.
    let status = unsafe { GetBestRoute2(None, 0, None, &destination, 0, &mut route, &mut source) };
    if status != NO_ERROR {
        return None;
    }
    // SAFETY: the family field is shared by every variant of the union.
    if unsafe { source.si_family } != AF_INET {
        return None;
    }
    // SAFETY: the family says the IPv4 variant was written.
    let ip = Ipv4Addr::from(u32::from_be(unsafe { source.Ipv4.sin_addr.S_un.S_addr }));
    (!ip.is_unspecified()).then_some(ip)
}
