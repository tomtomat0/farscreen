//! Addresses from `getifaddrs`, the kind of an adapter from sysfs, and the default route from the
//! kernel's routing decision over netlink.

use crate::address::{Interface, Kind};
use std::collections::HashMap;
use std::ffi::{CStr, OsStr};
use std::fs;
use std::io;
use std::net::Ipv4Addr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::ptr;

const SYS_CLASS_NET: &str = "/sys/class/net";

/// TEST-NET-1: any public address works, and asking for its route sends nothing.
const ROUTE_PROBE_TARGET: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);

/// A bridge on a VLAN on a bond is three levels; more is not a setup worth following.
const MAX_LEVELS: u32 = 4;

/// IPv4 addresses of every adapter that is up and has a link, loopback included and marked
/// `internal`.
pub fn interfaces() -> io::Result<Vec<Interface>> {
    let mut first: *mut libc::ifaddrs = ptr::null_mut();
    // SAFETY: `first` is a live local; the list is freed below and not used afterwards.
    if unsafe { libc::getifaddrs(&mut first) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call succeeded, so `first` is null or the start of its list.
    let found = unsafe { read_addresses(first) };
    // SAFETY: the list came from `getifaddrs`, and nothing borrows from it.
    unsafe { libc::freeifaddrs(first) };
    Ok(found)
}

/// # Safety
/// `first` must be null or the start of a list written by `getifaddrs`.
unsafe fn read_addresses(first: *const libc::ifaddrs) -> Vec<Interface> {
    let mut found = Vec::new();
    let mut macs: HashMap<&OsStr, Vec<u8>> = HashMap::new();
    let mut next = first;
    unsafe {
        while let Some(entry) = next.as_ref() {
            next = entry.ifa_next;
            let Some(address) = entry.ifa_addr.as_ref() else {
                continue; // an adapter without an address, for example a tunnel
            };
            // An address with a label is listed as `eth0:1`; the adapter is `eth0`.
            let name = CStr::from_ptr(entry.ifa_name).to_bytes();
            let name = OsStr::from_bytes(name.split(|c| *c == b':').next().unwrap_or(name));
            if i32::from(address.sa_family) == libc::AF_PACKET {
                let link = &*entry.ifa_addr.cast::<libc::sockaddr_ll>();
                macs.insert(name, hardware_address(link));
                continue;
            }
            let running = (libc::IFF_UP | libc::IFF_RUNNING) as u32;
            if i32::from(address.sa_family) != libc::AF_INET || entry.ifa_flags & running != running
            {
                continue;
            }
            let read = |a: *const libc::sockaddr| {
                a.cast::<libc::sockaddr_in>()
                    .as_ref()
                    .map(|a| u32::from_be(a.sin_addr.s_addr))
            };
            let Some(ip) = read(entry.ifa_addr) else {
                continue;
            };
            let internal = entry.ifa_flags & libc::IFF_LOOPBACK as u32 != 0;
            let interface = Interface {
                name: name.to_string_lossy().into_owned(),
                address: Ipv4Addr::from(ip),
                prefix: read(entry.ifa_netmask).map_or(32, |m| m.leading_ones() as u8),
                mac: Vec::new(),
                internal,
                kind: if internal {
                    Kind::Unknown
                } else {
                    kind(Path::new(SYS_CLASS_NET), name, MAX_LEVELS)
                },
            };
            found.push((name, interface));
        }
    }
    let with_mac = |(name, interface)| Interface {
        mac: macs.get(name).cloned().unwrap_or_default(),
        ..interface
    };
    found.into_iter().map(with_mac).collect()
}

/// The Ethernet or Wi-Fi address. Tunnels put an IP address into the same field, and loopback
/// zeros, which are left out.
fn hardware_address(link: &libc::sockaddr_ll) -> Vec<u8> {
    let mac = &link.sll_addr[..6];
    if link.sll_halen == 6 && mac.iter().any(|b| *b != 0) {
        mac.to_vec()
    } else {
        Vec::new()
    }
}

/// What sysfs says about the adapter `name`. Hardware has a `device`; what software made has
/// none. A bridge, bond or VLAN on top of hardware counts as that hardware, because the address
/// of a computer with virtual machines often sits on such a bridge.
fn kind(class_net: &Path, name: &OsStr, levels: u32) -> Kind {
    let path = class_net.join(name);
    if !path.exists() {
        return Kind::Unknown; // no sysfs here, or the adapter has just gone
    }
    let uevent = fs::read_to_string(path.join("uevent")).unwrap_or_default();
    match uevent.lines().find_map(|l| l.strip_prefix("DEVTYPE=")) {
        // Overlays and tunnels name the hardware they run over, but reach another network.
        Some("vxlan" | "geneve" | "wireguard" | "bluetooth") => return Kind::Virtual,
        // Mobile broadband is hardware, but no network that others share with us.
        Some("wwan") => return Kind::Unknown,
        _ => {}
    }
    if path.join("device").exists() {
        let wireless = path.join("wireless").exists() || path.join("phy80211").exists();
        return if wireless {
            Kind::Wireless
        } else {
            Kind::Wired
        };
    }
    if levels == 0 {
        return Kind::Virtual;
    }
    let Ok(entries) = fs::read_dir(&path) else {
        return Kind::Virtual;
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let link = entry.file_name();
            let lower = link.as_bytes().strip_prefix(b"lower_")?;
            Some(kind(class_net, OsStr::from_bytes(lower), levels - 1))
        })
        .find(|k| matches!(k, Kind::Wired | Kind::Wireless))
        .unwrap_or(Kind::Virtual)
}

/// Lengths of `nlmsghdr` and `rtmsg`.
const NLMSG_HEADER: usize = 16;
const RTMSG: usize = 12;

/// The address of ours that Linux would use to reach the internet; `None` without a route. The
/// kernel is asked for its decision, because `/proc/net/route` has only the main table and VPNs
/// often use another one.
pub fn default_route() -> Option<Ipv4Addr> {
    match ask_route(ROUTE_PROBE_TARGET) {
        Ok(source) => source,
        Err(error) => {
            tracing::debug!("could not read the default route: {error}");
            None
        }
    }
}

fn ask_route(target: Ipv4Addr) -> io::Result<Option<Ipv4Addr>> {
    // SAFETY: a plain call; the result is checked before it is used.
    let socket = unsafe {
        libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_RAW | libc::SOCK_CLOEXEC,
            libc::NETLINK_ROUTE,
        )
    };
    if socket < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a fresh descriptor that nobody else owns.
    let socket = unsafe { OwnedFd::from_raw_fd(socket) };
    let request = route_request(target);
    // SAFETY: the buffer is live and its length is passed along. An unconnected netlink socket
    // sends to the kernel.
    let sent = unsafe {
        libc::send(
            socket.as_raw_fd(),
            request.as_ptr().cast(),
            request.len(),
            0,
        )
    };
    if sent < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut reply = [0u8; 4096];
    // The kernel answers within `send`, so there is nothing to wait for.
    // SAFETY: the buffer is live and its length is passed along.
    let received = unsafe {
        libc::recv(
            socket.as_raw_fd(),
            reply.as_mut_ptr().cast(),
            reply.len(),
            libc::MSG_DONTWAIT,
        )
    };
    let Ok(received) = usize::try_from(received) else {
        return Err(io::Error::last_os_error());
    };
    Ok(route_source(&reply[..received]))
}

/// `RTM_GETROUTE` for one address.
fn route_request(target: Ipv4Addr) -> [u8; NLMSG_HEADER + RTMSG + 8] {
    let mut m = [0u8; NLMSG_HEADER + RTMSG + 8];
    let length = m.len() as u32;
    m[0..4].copy_from_slice(&length.to_ne_bytes());
    m[4..6].copy_from_slice(&libc::RTM_GETROUTE.to_ne_bytes());
    m[6..8].copy_from_slice(&(libc::NLM_F_REQUEST as u16).to_ne_bytes());
    // Sequence number and port id stay 0. Then `rtmsg`: family and prefix length of the target.
    m[16] = libc::AF_INET as u8;
    m[17] = 32;
    m[28..30].copy_from_slice(&8u16.to_ne_bytes());
    m[30..32].copy_from_slice(&libc::RTA_DST.to_ne_bytes());
    m[32..36].copy_from_slice(&target.octets());
    m
}

/// The source address in the answer to [`route_request`]. An error message, which is how "no
/// route" comes, has none.
fn route_source(reply: &[u8]) -> Option<Ipv4Addr> {
    let u16_at = |at: usize| Some(u16::from_ne_bytes(*reply.get(at..)?.first_chunk()?));
    let length = u32::from_ne_bytes(*reply.first_chunk()?) as usize;
    if u16_at(4)? != libc::RTM_NEWROUTE {
        return None;
    }
    let end = length.min(reply.len());
    let mut at = NLMSG_HEADER + RTMSG;
    while at + 4 <= end {
        let size = usize::from(u16_at(at)?);
        if size < 4 || at + size > end {
            return None;
        }
        if u16_at(at + 2)? == libc::RTA_PREFSRC {
            let ip = Ipv4Addr::from(*reply[at + 4..at + size].first_chunk::<4>()?);
            return (!ip.is_unspecified() && !ip.is_loopback()).then_some(ip);
        }
        at += size.next_multiple_of(4);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// A made-up `/sys/class/net`, removed at the end.
    struct Sys(PathBuf);

    impl Sys {
        fn new(name: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("farscreen-net-{name}-{}", std::process::id()));
            fs::create_dir_all(&path).expect("a directory");
            Self(path)
        }

        fn add(&self, name: &str, devtype: &str, entries: &[&str]) {
            let path = self.0.join(name);
            fs::create_dir_all(&path).expect("a directory");
            fs::write(
                path.join("uevent"),
                format!("{devtype}\nINTERFACE={name}\n"),
            )
            .expect("a file");
            for entry in entries {
                fs::create_dir_all(path.join(entry)).expect("a directory");
            }
        }

        fn kind(&self, name: &str) -> Kind {
            kind(&self.0, OsStr::new(name), MAX_LEVELS)
        }
    }

    impl Drop for Sys {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn kinds_from_sysfs() {
        let sys = Sys::new("kinds");
        sys.add("enp3s0", "", &["device"]);
        sys.add(
            "wlp2s0",
            "DEVTYPE=wlan",
            &["device", "wireless", "phy80211"],
        );
        sys.add("wwan0", "DEVTYPE=wwan", &["device"]);
        sys.add("bnep0", "DEVTYPE=bluetooth", &["device"]);
        sys.add("vnet0", "", &[]);
        sys.add("virbr0", "DEVTYPE=bridge", &["lower_vnet0"]);
        sys.add("docker0", "DEVTYPE=bridge", &[]);
        sys.add("br0", "DEVTYPE=bridge", &["lower_vnet0", "lower_bond0.5"]);
        sys.add("bond0.5", "DEVTYPE=vlan", &["lower_bond0"]);
        sys.add("bond0", "DEVTYPE=bond", &["lower_enp3s0"]);
        sys.add("flannel.1", "DEVTYPE=vxlan", &["lower_enp3s0"]);
        sys.add("loop", "", &["lower_loop"]);
        for (name, expected) in [
            ("enp3s0", Kind::Wired),
            ("wlp2s0", Kind::Wireless),
            ("wwan0", Kind::Unknown),
            ("bnep0", Kind::Virtual),
            ("virbr0", Kind::Virtual),
            ("docker0", Kind::Virtual),
            ("br0", Kind::Wired),
            ("flannel.1", Kind::Virtual),
            ("loop", Kind::Virtual),
            ("gone", Kind::Unknown),
        ] {
            assert_eq!(sys.kind(name), expected, "{name}");
        }
    }

    /// An `RTM_NEWROUTE` with these attributes.
    fn answer(attributes: &[(u16, &[u8])]) -> Vec<u8> {
        let mut m = vec![0u8; NLMSG_HEADER + RTMSG];
        for (kind, value) in attributes {
            m.extend_from_slice(&(4 + value.len() as u16).to_ne_bytes());
            m.extend_from_slice(&kind.to_ne_bytes());
            m.extend_from_slice(value);
            m.resize(m.len().next_multiple_of(4), 0);
        }
        let length = m.len() as u32;
        m[0..4].copy_from_slice(&length.to_ne_bytes());
        m[4..6].copy_from_slice(&libc::RTM_NEWROUTE.to_ne_bytes());
        m
    }

    #[test]
    fn reads_the_source_of_a_route() {
        let good = answer(&[
            (libc::RTA_DST, &[192, 0, 2, 1]),
            (libc::RTA_TABLE, &[7]),
            (libc::RTA_PREFSRC, &[10, 1, 2, 3]),
        ]);
        assert_eq!(route_source(&good), Some(Ipv4Addr::new(10, 1, 2, 3)));
        for cut in 0..good.len() {
            assert_eq!(route_source(&good[..cut]), None, "cut at {cut}");
        }
        assert_eq!(route_source(&answer(&[])), None);
        assert_eq!(
            route_source(&answer(&[(libc::RTA_PREFSRC, &[0, 0, 0, 0])])),
            None
        );
        let mut endless = answer(&[(libc::RTA_DST, &[1, 2, 3, 4])]);
        endless[NLMSG_HEADER + RTMSG] = 0;
        endless[NLMSG_HEADER + RTMSG + 1] = 0;
        assert_eq!(route_source(&endless), None);
        let mut error = good;
        error[4..6].copy_from_slice(&(libc::NLMSG_ERROR as u16).to_ne_bytes());
        assert_eq!(route_source(&error), None);
    }

    #[test]
    fn reads_this_computer() {
        let found = interfaces().expect("the adapters");
        for i in &found {
            assert_eq!(i.internal, i.address.is_loopback(), "{i:?}");
            assert!(i.prefix <= 32 && matches!(i.mac.len(), 0 | 6), "{i:?}");
            assert!(!i.name.is_empty() && !i.name.contains(':'), "{i:?}");
            let state = fs::read_to_string(format!("{SYS_CLASS_NET}/{}/operstate", i.name));
            if let Ok(state) = state {
                assert_ne!(state.trim(), "down", "{i:?}");
            }
        }
        // The route starts at an address of ours.
        if let Some(route) = default_route() {
            assert!(found.iter().any(|i| i.address == route), "{route}");
        }
        assert_eq!(
            ask_route(Ipv4Addr::LOCALHOST).expect("an answer"),
            None,
            "loopback is no way out"
        );
    }
}
