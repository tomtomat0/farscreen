//! Which addresses of this computer other devices can use to reach us, best first. Pure functions,
//! port of `rankInterfaces` and `localAddressFor` in `server/network.ts`.

use farscreen_core::LanAddress;
use std::cmp::Reverse;
use std::net::{IpAddr, Ipv4Addr};

/// What an adapter is, where the system says so.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Kind {
    /// Not known, always so on Windows: the name and the hardware address decide.
    #[default]
    Unknown,
    /// Ethernet, or a bridge or VLAN on top of it.
    Wired,
    /// Wi-Fi.
    Wireless,
    /// Made by software: containers, virtual machines, VPNs and tunnels.
    Virtual,
}

/// One IPv4 address of one adapter, as the system reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Interface {
    /// Name of the adapter as the system shows it, for example `Wi-Fi` or `wlp2s0`.
    pub name: String,
    /// The IPv4 address.
    pub address: Ipv4Addr,
    /// Length of the network prefix, 24 for 255.255.255.0.
    pub prefix: u8,
    /// Hardware address, empty when there is none.
    pub mac: Vec<u8>,
    /// The loopback adapter.
    pub internal: bool,
    /// What the adapter is.
    pub kind: Kind,
}

/// Hardware prefixes of VMware, VirtualBox, Hyper-V, Docker and Parallels.
const VIRTUAL_OUI: [&[u8]; 8] = [
    &[0x00, 0x50, 0x56],
    &[0x00, 0x0c, 0x29],
    &[0x00, 0x05, 0x69],
    &[0x08, 0x00, 0x27],
    &[0x0a, 0x00, 0x27],
    &[0x00, 0x15, 0x5d],
    &[0x02, 0x42],
    &[0x00, 0x1c, 0x42],
];

/// Parts of names of virtual machines, VPNs and tunnels, anywhere in the name.
const VIRTUAL_WORDS: [&str; 18] = [
    "vmware",
    "vmnet",
    "virtualbox",
    "vethernet",
    "hyper-v",
    "wsl",
    "docker",
    "loopback",
    "npcap",
    "bluetooth",
    "tailscale",
    "zerotier",
    "wireguard",
    "netbird",
    "vpn",
    "hamachi",
    "nordlynx",
    "proton",
];

/// The network mask of a prefix length.
pub fn mask(prefix: u8) -> u32 {
    match prefix {
        0 => 0,
        p => u32::MAX << (32 - u32::from(p.min(32))),
    }
}

/// True when both addresses are in the same network of `prefix` bits.
pub fn same_subnet(a: Ipv4Addr, b: Ipv4Addr, prefix: u8) -> bool {
    u32::from(a) & mask(prefix) == u32::from(b) & mask(prefix)
}

fn in_net(ip: Ipv4Addr, net: [u8; 4], bits: u8) -> bool {
    same_subnet(ip, Ipv4Addr::from(net), bits)
}

/// Reads an address as it comes from a socket or a header: brackets, a zone and the IPv4-mapped
/// form of IPv6 are taken off. `None` for anything that is not an IP literal.
pub fn parse_address(text: &str) -> Option<IpAddr> {
    let mut a = text.trim();
    if let Some(inner) = a.strip_prefix('[').and_then(|a| a.strip_suffix(']')) {
        a = inner;
    }
    if let Some(zone) = a.find('%') {
        a = &a[..zone];
    }
    a.parse::<IpAddr>().ok().map(canonical)
}

/// An IPv4-mapped IPv6 address as IPv4, anything else unchanged.
pub fn canonical(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        v4 => v4,
    }
}

/// `127.x.x.x`, `::1` and `localhost`.
pub fn is_loopback(text: &str) -> bool {
    text.trim().eq_ignore_ascii_case("localhost")
        || parse_address(text).is_some_and(|ip| ip.is_loopback())
}

fn is_word(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

/// `word` at the start of a word somewhere in `name` (the regex `\bword`).
fn starts_a_word(name: &str, word: &str) -> bool {
    let bytes = name.as_bytes();
    name.match_indices(word)
        .any(|(at, _)| at == 0 || !is_word(bytes[at - 1]))
}

/// `prefix` followed by a digit at the start of `name`.
fn starts_with_digit_after(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix)
        .is_some_and(|rest| rest.as_bytes().first().is_some_and(u8::is_ascii_digit))
}

/// The name of a virtual machine, VPN or tunnel adapter.
fn virtual_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    VIRTUAL_WORDS.iter().any(|w| name.contains(w))
        || starts_with_digit_after(&name, "wg")
        || starts_with_digit_after(&name, "wt")
        || ["utun", "br-", "veth", "virbr"]
            .iter()
            .any(|p| name.starts_with(p))
        || starts_a_word(&name, "tap")
        || starts_a_word(&name, "tun")
}

/// Names that Linux and its programs give to virtual adapters, besides those above. Only asked on
/// Linux and only where sysfs did not tell the kind, so nothing changes on Windows.
fn linux_virtual_name(name: &str) -> bool {
    const PREFIXES: [&str; 19] = [
        "wg", "tun", "tap", "ppp", "ipsec", "cscotun", "nordtun", "vnet", "vboxnet", "lxcbr",
        "lxdbr", "incusbr", "waydroid", "podman", "cni", "cali", "flannel", "dummy", "ifb",
    ];
    // ZeroTier: `zt` and eight characters of base32, or a number.
    let zerotier = name.strip_prefix("zt").is_some_and(|rest| {
        let base32 = |c: u8| matches!(c, b'a'..=b'z' | b'2'..=b'7');
        (rest.len() == 8 && rest.bytes().all(base32))
            || (!rest.is_empty() && rest.bytes().all(|c| c.is_ascii_digit()))
    });
    zerotier || PREFIXES.iter().any(|p| name.starts_with(p))
}

/// Names of Wi-Fi adapters on Linux, for example `wlp2s0` and `wlx00c0ca123456`; Ethernet ones
/// (`eno1`, `enp3s0`) are in [`physical_name`]. Asked like [`linux_virtual_name`].
fn linux_physical_name(name: &str) -> bool {
    name.starts_with("wl")
}

/// Whether the adapter is virtual and whether it is known to be real.
fn classify(e: &Interface) -> (bool, bool) {
    const LINUX: bool = cfg!(target_os = "linux");
    match e.kind {
        Kind::Wired | Kind::Wireless => (false, true),
        Kind::Virtual => (true, false),
        Kind::Unknown => (
            virtual_name(&e.name)
                || (LINUX && linux_virtual_name(&e.name))
                || VIRTUAL_OUI.iter().any(|p| e.mac.starts_with(p)),
            physical_name(&e.name) || (LINUX && linux_physical_name(&e.name)),
        ),
    }
}

/// Names of real Wi-Fi and Ethernet adapters (`^(wi-?fi|wlan|ethernet|en\w*\d|eth\d)`).
fn physical_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    if ["wifi", "wi-fi", "wlan", "ethernet"]
        .iter()
        .any(|p| name.starts_with(p))
    {
        return true;
    }
    if starts_with_digit_after(&name, "eth") {
        return true;
    }
    // `en\w*\d`: a digit somewhere in the run of word characters after `en`.
    name.strip_prefix("en").is_some_and(|rest| {
        rest.bytes()
            .take_while(|c| is_word(*c))
            .any(|c| c.is_ascii_digit())
    })
}

/// Usable IPv4 addresses, best first. Loopback and self-assigned addresses are left out; virtual
/// adapters come last, even when they carry the default route (a full-tunnel VPN).
pub fn rank(interfaces: &[Interface], default_route: Option<Ipv4Addr>) -> Vec<LanAddress> {
    let mut scored: Vec<(LanAddress, i32)> = Vec::new();
    for e in interfaces {
        if e.internal || e.address.is_loopback() {
            continue;
        }
        if in_net(e.address, [169, 254, 0, 0], 16) {
            continue; // self-assigned: no DHCP on that link
        }
        let overlay = in_net(e.address, [100, 64, 0, 0], 10) || e.prefix >= 32;
        let (software, physical) = classify(e);
        let is_virtual = overlay || software;
        let mut score = if is_virtual { -100 } else { 0 };
        if in_net(e.address, [10, 0, 0, 0], 8)
            || in_net(e.address, [172, 16, 0, 0], 12)
            || in_net(e.address, [192, 168, 0, 0], 16)
        {
            score += 20;
        }
        if physical {
            score += 10;
        }
        if Some(e.address) == default_route {
            score += 40;
        }
        let lan = LanAddress {
            address: e.address,
            prefix: e.prefix,
            interface: e.name.clone(),
            is_virtual,
        };
        scored.push((lan, score));
    }
    // Stable, so adapters with the same score keep the order of the system.
    scored.sort_by_key(|(_, score)| Reverse(*score));
    scored.into_iter().map(|(lan, _)| lan).collect()
}

/// The address of ours that `remote` can reach: loopback for loopback, else the address in the
/// same network (the narrowest one wins), else the address of the default route, else the best.
pub fn local_address_for(
    list: &[LanAddress],
    default_route: Option<Ipv4Addr>,
    remote: Option<IpAddr>,
) -> Ipv4Addr {
    let remote = remote.map(canonical);
    if remote.is_some_and(|r| r.is_loopback()) {
        return Ipv4Addr::LOCALHOST;
    }
    if let Some(IpAddr::V4(remote)) = remote {
        let mut near: Option<&LanAddress> = None;
        for a in list
            .iter()
            .filter(|a| same_subnet(a.address, remote, a.prefix))
        {
            if near.is_none_or(|n| a.prefix > n.prefix) {
                near = Some(a);
            }
        }
        if let Some(near) = near {
            return near.address;
        }
        if let Some(route) = default_route.filter(|r| !r.is_loopback()) {
            return route;
        }
    }
    list.first().map_or(Ipv4Addr::LOCALHOST, |a| a.address)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        for name in [
            "VMware Network Adapter VMnet1",
            "vEthernet (WSL)",
            "Tailscale",
            "wg0",
            "wt0",
            "TAP-Windows Adapter",
            "OpenVPN tun",
            "br-1234",
            "Bluetooth Network Connection",
            "ProtonVPN",
        ] {
            assert!(virtual_name(name), "{name}");
        }
        for name in [
            "Wi-Fi",
            "Ethernet 2",
            "WLAN",
            "wgx",
            "Laptop",
            "startup",
            "eth",
        ] {
            assert!(!virtual_name(name), "{name}");
        }
        for name in [
            "Wi-Fi", "WiFi 2", "wlan0", "Ethernet", "en0", "enp3s0", "eth1",
        ] {
            assert!(physical_name(name), "{name}");
        }
        for name in ["Tailscale", "eth", "enx", "en-0", "LAN-Verbindung"] {
            assert!(!physical_name(name), "{name}");
        }
    }

    #[test]
    fn linux_names() {
        let is_virtual = |n: &str| virtual_name(n) || linux_virtual_name(n);
        let is_physical = |n: &str| physical_name(n) || linux_physical_name(n);
        for name in [
            "docker0",
            "br-0a1b2c3d4e5f",
            "veth12ab34c",
            "virbr0",
            "vnet3",
            "vmnet8",
            "vboxnet0",
            "tun0",
            "tap0",
            "wg0",
            "wg-home",
            "tailscale0",
            "ztabcdef23",
            "zt0",
            "podman0",
            "lxdbr0",
            "ppp0",
            "proton0",
        ] {
            assert!(is_virtual(name) && !is_physical(name), "{name}");
        }
        for name in [
            "eno1",
            "enp3s0",
            "ens33",
            "enx00e04c680001",
            "eth0",
            "wlan0",
            "wlp2s0",
            "wlo1",
            "wlx00c0ca123456",
        ] {
            assert!(is_physical(name) && !is_virtual(name), "{name}");
        }
        for name in ["br0", "bond0", "wwan0", "zte", "zt", "usb0"] {
            assert!(!is_virtual(name) && !is_physical(name), "{name}");
        }
    }

    #[test]
    fn a_known_kind_wins_over_the_name() {
        let interface = |name: &str, address: &str, kind| Interface {
            name: name.into(),
            address: address.parse().expect("an address"),
            prefix: 24,
            mac: vec![0x00, 0x0c, 0x29, 1, 2, 3],
            internal: false,
            kind,
        };
        let list = rank(
            &[
                interface("lan-of-vms", "192.168.40.1", Kind::Virtual),
                interface("eth0", "192.168.50.1", Kind::Unknown),
                interface("br-lan", "192.168.1.5", Kind::Wired),
                interface("radio", "192.168.1.6", Kind::Wireless),
            ],
            None,
        );
        let shown: Vec<_> = list
            .iter()
            .map(|a| (a.interface.as_str(), a.is_virtual))
            .collect();
        assert_eq!(
            shown,
            [
                ("br-lan", false),
                ("radio", false),
                ("eth0", true), // the hardware address of a virtual machine
                ("lan-of-vms", true),
            ]
        );
    }

    #[test]
    fn parses_addresses() {
        let v4 = |s: &str| Some(IpAddr::V4(s.parse().expect("an address")));
        assert_eq!(parse_address("::ffff:192.168.1.5"), v4("192.168.1.5"));
        assert_eq!(parse_address("[::FFFF:10.0.0.1]"), v4("10.0.0.1"));
        assert_eq!(parse_address(" 10.0.0.1 "), v4("10.0.0.1"));
        assert_eq!(
            parse_address("fe80::1%12"),
            Some("fe80::1".parse().expect("an address"))
        );
        assert_eq!(parse_address(""), None);
        assert_eq!(parse_address("example.com"), None);
        assert!(is_loopback("127.0.0.2") && is_loopback("[::1]") && is_loopback("LocalHost"));
        assert!(!is_loopback("192.168.1.1") && !is_loopback(""));
        assert_eq!(mask(0), 0);
        assert_eq!(mask(24), 0xffff_ff00);
        assert_eq!(mask(32), u32::MAX);
    }
}
