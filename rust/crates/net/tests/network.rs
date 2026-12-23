//! Port of `test/server/network.test.ts`.

use farscreen_core::{LanAddress, NetworkInfo};
use farscreen_net::address::{parse_address, rank, same_subnet};
use farscreen_net::{Interface, Kind, LanNetwork, Probes};
use std::cell::RefCell;
use std::io;
use std::net::{IpAddr, Ipv4Addr};
use std::rc::Rc;

const MAC: [u8; 6] = [0xa4, 0, 0, 0, 0, 1];

fn ip(text: &str) -> Ipv4Addr {
    text.parse().expect("an IPv4 address")
}

fn v4(name: &str, address: &str, prefix: u8) -> Interface {
    Interface {
        name: name.into(),
        address: ip(address),
        prefix,
        mac: MAC.to_vec(),
        internal: false,
        kind: Kind::Unknown,
    }
}

/// The same adapters, in the same order, as the TypeScript test.
fn interfaces() -> Vec<Interface> {
    vec![
        Interface {
            mac: vec![0x00, 0x50, 0x56, 0xc0, 0x00, 0x01],
            ..v4("VMware Network Adapter VMnet1", "192.168.40.1", 24)
        },
        v4("Tailscale", "100.90.1.2", 32),
        Interface {
            internal: true,
            ..v4("Loopback Pseudo-Interface 1", "127.0.0.1", 8)
        },
        v4("Ethernet 2", "169.254.10.1", 16),
        v4("Wi-Fi", "192.168.1.23", 24),
        v4("Ethernet 3", "10.0.0.5", 8),
    ]
}

fn addresses(list: &[LanAddress]) -> Vec<String> {
    list.iter().map(|a| a.address.to_string()).collect()
}

#[test]
fn ranking_prefers_the_default_route_and_real_adapters() {
    let list = rank(&interfaces(), Some(ip("192.168.1.23")));
    assert_eq!(list[0].address, ip("192.168.1.23"));
    assert!(!list.iter().any(|a| {
        let o = a.address.octets();
        (o[0] == 169 && o[1] == 254) || o[0] == 127
    }));
    let mut virtual_ones: Vec<String> = list
        .iter()
        .filter(|a| a.is_virtual)
        .map(|a| a.address.to_string())
        .collect();
    virtual_ones.sort();
    assert_eq!(virtual_ones, ["100.90.1.2", "192.168.40.1"]);
    let last_two: Vec<bool> = list[list.len() - 2..]
        .iter()
        .map(|a| a.is_virtual)
        .collect();
    assert_eq!(last_two, [true, true]);
    // A full-tunnel VPN as default route still comes after real adapters.
    assert!(!rank(&interfaces(), Some(ip("100.90.1.2")))[0].is_virtual);
    assert!(same_subnet(ip("10.1.2.3"), ip("10.9.9.9"), 8));
    assert!(!same_subnet(ip("192.168.1.1"), ip("192.168.2.1"), 24));
}

struct FakeProbes {
    current: Rc<RefCell<Vec<Interface>>>,
    route: Option<Ipv4Addr>,
}

impl Probes for FakeProbes {
    fn interfaces(&self) -> io::Result<Vec<Interface>> {
        Ok(self.current.borrow().clone())
    }
    fn default_route(&self) -> Option<Ipv4Addr> {
        self.route
    }
}

fn remote(text: &str) -> Option<IpAddr> {
    parse_address(text)
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn local_address_for_and_change_events() {
    let current = Rc::new(RefCell::new(interfaces()));
    let net = LanNetwork::with_probes(FakeProbes {
        current: current.clone(),
        route: Some(ip("192.168.1.23")),
    });
    let mut changes = net.events().subscribe();
    let mut drain = move || {
        let mut seen = Vec::new();
        while let Some(list) = changes.try_recv() {
            seen.push(addresses(&list));
        }
        seen
    };
    net.refresh();
    assert_eq!(
        net.local_address_for(remote("192.168.40.77")),
        ip("192.168.40.1")
    );
    assert_eq!(net.local_address_for(remote("10.200.0.1")), ip("10.0.0.5"));
    assert_eq!(net.local_address_for(remote("8.8.8.8")), ip("192.168.1.23"));
    assert_eq!(net.local_address_for(remote("127.0.0.1")), ip("127.0.0.1"));
    assert_eq!(
        net.local_address_for(remote("::ffff:192.168.1.5")),
        ip("192.168.1.23")
    );
    assert_eq!(net.local_address_for(remote("")), ip("192.168.1.23"));
    drain();
    net.refresh();
    assert_eq!(drain(), Vec::<Vec<String>>::new());
    *current.borrow_mut() = vec![v4("Wi-Fi", "192.168.1.99", 24)];
    net.refresh();
    assert_eq!(drain(), [["192.168.1.99"]]);
    current.borrow_mut().clear();
    net.refresh();
    // The route is still known.
    assert_eq!(
        net.local_address_for(remote("192.168.1.5")),
        ip("192.168.1.23")
    );
    drop(net);

    let offline = LanNetwork::with_probes(FakeProbes {
        current: Rc::new(RefCell::new(Vec::new())),
        route: None,
    });
    assert_eq!(offline.local_address_for(None), Ipv4Addr::LOCALHOST);
}

/// Not in the TypeScript: the poll notices a change by itself, and answers come from the cache.
#[tokio::test(flavor = "local", start_paused = true)]
async fn the_poll_notices_changes() {
    let current = Rc::new(RefCell::new(interfaces()));
    let net = LanNetwork::with_probes(FakeProbes {
        current: current.clone(),
        route: Some(ip("192.168.1.23")),
    });
    let mut changes = net.events().subscribe();
    *current.borrow_mut() = vec![v4("Wi-Fi", "192.168.1.99", 24)];
    assert_eq!(
        addresses(&net.addresses())[0],
        "192.168.1.23",
        "within the cache"
    );
    tokio::time::sleep(std::time::Duration::from_millis(5100)).await;
    let list = changes.try_recv().expect("the poll saw the change");
    assert_eq!(addresses(&list), ["192.168.1.99"]);
    assert_eq!(addresses(&net.addresses()), ["192.168.1.99"]);
}

/// The TypeScript also checked that the poll does not keep the process alive; a task on the
/// runtime has no such effect here, so that half has no counterpart.
#[tokio::test(flavor = "local")]
async fn works_with_the_real_system() {
    let net = LanNetwork::new();
    net.refresh();
    for a in net.addresses() {
        assert!(
            !a.address.is_loopback() && !a.address.is_link_local(),
            "{a:?}"
        );
    }
    assert_eq!(
        net.local_address_for(remote("127.0.0.1")),
        Ipv4Addr::LOCALHOST
    );
    if let Some(route) = farscreen_net::default_route() {
        assert!(!route.is_unspecified());
    }
}
