//! Cases of `test/discovery/discovery.test.ts`, and the sockets on loopback.

use crate::discovery::Msg;
use crate::dns::{
    DnsData, DnsMessage, DnsRecord, decode_message, encode_message, kind, split_name,
};
use crate::mdns_cache::CacheEvent;
use crate::sockets::Packet;
use crate::ssdp::{SsdpKind, SsdpMessage, usn_device};
use crate::*;
use farscreen_core::LanAddress;
use farscreen_core::testing::{Answers, FakeClock, FakeNet, FakeStore, receiver_draft, settle};
use farscreen_core::{
    AppInfo, BaseDeps, ConnectionEvent, Drivers, LiveFormat, MdnsService, MediaSupport, Opened,
    ReceiverConnection, ReceiverDraft, ReceiverDriver, ReceiverRegistry, Result, SsdpDevice, Store,
    StoredCredential, Task, Want, unsupported,
};
use farscreen_model::{
    Command, CommandOrigin, CommandResult, ErrorCode, FarscreenError, MediaItem, Receiver,
    ReceiverFamily,
};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::future::ready;
use std::net::{IpAddr, Ipv4Addr, SocketAddrV4};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;
use tokio::time::Instant;

type FromMdns = Box<dyn Fn(&MdnsService, Option<&Receiver>) -> Option<ReceiverDraft>>;
type FromSsdp = Box<dyn Fn(SsdpDevice) -> Task<Result<Option<ReceiverDraft>>>>;
type Probe = Box<dyn Fn(String) -> Task<Result<Vec<ReceiverDraft>>>>;

/// A driver that does only what a test gives it.
struct TestDriver {
    family: ReceiverFamily,
    mdns: &'static [&'static str],
    ssdp: &'static [&'static str],
    from_mdns: Option<FromMdns>,
    from_ssdp: Option<FromSsdp>,
    probe: Option<Probe>,
}

impl TestDriver {
    fn new(family: ReceiverFamily) -> Self {
        Self {
            family,
            mdns: &[],
            ssdp: &[],
            from_mdns: None,
            from_ssdp: None,
            probe: None,
        }
    }
}

impl ReceiverDriver for TestDriver {
    fn family(&self) -> ReceiverFamily {
        self.family
    }
    fn mdns_types(&self) -> &'static [&'static str] {
        self.mdns
    }
    fn draft_from_mdns(
        &self,
        s: &MdnsService,
        existing: Option<&Receiver>,
    ) -> Option<ReceiverDraft> {
        self.from_mdns.as_ref().and_then(|f| f(s, existing))
    }
    fn ssdp_targets(&self) -> &'static [&'static str] {
        self.ssdp
    }
    fn draft_from_ssdp(&self, device: SsdpDevice) -> Task<Result<Option<ReceiverDraft>>> {
        match &self.from_ssdp {
            Some(f) => f(device),
            None => Box::pin(ready(Ok(None))),
        }
    }
    fn probe(&self, host: String) -> Task<Result<Vec<ReceiverDraft>>> {
        match &self.probe {
            Some(f) => f(host),
            None => Box::pin(ready(Ok(Vec::new()))),
        }
    }
    fn live_formats(&self, _receiver: &Receiver, _want: Want) -> Vec<LiveFormat> {
        Vec::new()
    }
    fn media_support(&self, _receiver: &Receiver, _item: &MediaItem) -> MediaSupport {
        let reason = "no".to_owned();
        MediaSupport::Unsupported { reason }
    }
    fn connect(
        &self,
        _receiver: Receiver,
        _credential: Option<StoredCredential>,
    ) -> Task<Result<Opened<dyn ReceiverConnection, ConnectionEvent>>> {
        unsupported()
    }
}

fn draft(id: &str, family: ReceiverFamily) -> ReceiverDraft {
    ReceiverDraft {
        host: "10.0.0.2".into(),
        ..receiver_draft(id, family)
    }
}

struct Setup {
    discovery: Rc<Discovery>,
    registry: Rc<Registry>,
    store: Rc<FakeStore>,
    deps: BaseDeps,
}

fn quick_options() -> DiscoveryOptions {
    DiscoveryOptions {
        sweep: Duration::from_millis(10),
        probe_timeout: Duration::from_millis(40),
        sockets: SocketOptions {
            enabled: false,
            listen_any: false,
            ..SocketOptions::default()
        },
        resolve_host: Rc::new(|_| Box::pin(ready(Ok(vec![IpAddr::from([10, 0, 0, 2])])))),
        ..DiscoveryOptions::default()
    }
}

fn setup_with(
    drivers: Vec<TestDriver>,
    options: DiscoveryOptions,
    store: Option<Rc<FakeStore>>,
    net: Rc<FakeNet>,
) -> Setup {
    let store = store.unwrap_or_default();
    let clock = FakeClock::new(1_800_000_000_000);
    let app = AppInfo {
        version: "1.2.3".into(),
        data_dir: PathBuf::from("C:/farscreen-test-data"),
        dev: true,
        computer_name: "Study PC".into(),
    };
    let deps = BaseDeps::new(app, store.clone(), clock.clone());
    let registry = Registry::new(RegistryDeps {
        store: store.clone(),
        state: deps.state.clone(),
        clock,
        drop_after: Duration::from_millis(20),
        web_drop_after: WEB_DROP_AFTER,
    });
    let mut by_family: BTreeMap<ReceiverFamily, Rc<dyn ReceiverDriver>> = BTreeMap::new();
    for driver in drivers {
        by_family.insert(driver.family, Rc::new(driver));
    }
    let mut take = |family| {
        by_family
            .remove(&family)
            .unwrap_or_else(|| Rc::new(TestDriver::new(family)))
    };
    let drivers = Drivers {
        browser: take(ReceiverFamily::Browser),
        cast: take(ReceiverFamily::Cast),
        dlna: take(ReceiverFamily::Dlna),
        airplay: take(ReceiverFamily::Airplay),
    };
    let discovery = Discovery::new(
        DiscoveryDeps {
            base: deps.clone(),
            net,
            drivers,
            registry: registry.clone(),
        },
        options,
    );
    Setup {
        discovery,
        registry,
        store,
        deps,
    }
}

fn setup(drivers: Vec<TestDriver>) -> Setup {
    setup_with(drivers, quick_options(), None, FakeNet::new())
}

fn online(registry: &Registry, id: &str) -> Option<bool> {
    registry.get(id).map(|r| r.online)
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_receiver_stays_while_one_of_its_services_is_advertised_and_drivers_can_merge() {
    let mut airplay = TestDriver::new(ReceiverFamily::Airplay);
    airplay.mdns = &["_airplay._tcp.local", "_raop._tcp.local"];
    airplay.from_mdns = Some(Box::new(|s, existing| {
        let mut meta = existing.map(|r| r.meta.clone()).unwrap_or_default();
        meta.insert(s.kind.clone(), "1".into());
        Some(ReceiverDraft {
            meta,
            ..draft("airplay:1", ReceiverFamily::Airplay)
        })
    }));
    let t = setup(vec![airplay]);
    t.discovery.start();
    let service = |kind: &str| MdnsService {
        kind: kind.into(),
        name: "TV".into(),
        host: "tv.local".into(),
        addresses: vec![IpAddr::from([10, 0, 0, 2])],
        port: 7000,
        txt: BTreeMap::new(),
    };
    let up = |kind| Msg::Cache(CacheEvent::Up(service(kind)));
    let down = |kind: &str| {
        let (kind, name) = (kind.to_owned(), "TV".to_owned());
        Msg::Cache(CacheEvent::Down { kind, name })
    };
    t.discovery.inject(up("_airplay._tcp.local"));
    t.discovery.inject(up("_raop._tcp.local"));
    settle().await;
    let meta = t.registry.get("airplay:1").unwrap().meta;
    let keys: Vec<&str> = meta.keys().map(String::as_str).collect();
    assert_eq!(keys, ["_airplay._tcp.local", "_raop._tcp.local"]);
    t.discovery.inject(down("_raop._tcp.local"));
    settle().await;
    assert_eq!(online(&t.registry, "airplay:1"), Some(true));
    t.discovery.inject(down("_airplay._tcp.local"));
    settle().await;
    assert_eq!(online(&t.registry, "airplay:1"), Some(false));
    t.discovery.stop().await;
}

const RENDERER: &str = "urn:schemas-upnp-org:device:MediaRenderer:1";

fn alive(searched: bool, location: &str, usn: &str) -> Msg {
    Msg::Packet(Packet::Ssdp(SsdpMessage {
        kind: SsdpKind::Alive,
        searched,
        device: SsdpDevice {
            address: IpAddr::from([10, 0, 0, 3]),
            location: location.into(),
            target: RENDERER.into(),
            usn: usn.into(),
            server: String::new(),
            headers: BTreeMap::new(),
        },
        max_age_sec: 60,
    }))
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn ssdp_one_description_fetch_per_device_goodbye_family_switched_off() {
    let fetches = Rc::new(Cell::new(0));
    let mut dlna = TestDriver::new(ReceiverFamily::Dlna);
    dlna.ssdp = &[RENDERER];
    dlna.from_ssdp = Some(Box::new({
        let fetches = fetches.clone();
        move |device| {
            fetches.set(fetches.get() + 1);
            let host = device.address.to_string();
            let found = ReceiverDraft {
                host,
                ..draft("dlna:1", ReceiverFamily::Dlna)
            };
            Box::pin(ready(Ok(Some(found))))
        }
    }));
    let t = setup(vec![dlna]);
    t.discovery.start();
    let location = "http://10.0.0.3/d.xml";
    for _ in 0..4 {
        t.discovery.inject(alive(true, location, "uuid:1::x"));
    }
    settle().await;
    t.discovery.inject(alive(true, location, "uuid:1::x"));
    settle().await;
    assert_eq!(fetches.get(), 1);
    assert_eq!(online(&t.registry, "dlna:1"), Some(true));
    assert_eq!(t.registry.get("dlna:1").unwrap().host, "10.0.0.3");
    let mut bye = alive(false, location, "uuid:1::x");
    if let Msg::Packet(Packet::Ssdp(m)) = &mut bye {
        m.kind = SsdpKind::Byebye;
    }
    t.discovery.inject(bye);
    settle().await;
    assert_eq!(online(&t.registry, "dlna:1"), Some(false));
    t.discovery.inject(alive(true, location, "uuid:1::x"));
    settle().await;
    assert_eq!(online(&t.registry, "dlna:1"), Some(true));
    t.registry.set_in_use("dlna:1", true);
    t.store.change(|s| s.enable_dlna = false);
    settle().await;
    assert_eq!(online(&t.registry, "dlna:1"), Some(true));
    t.registry.set_in_use("dlna:1", false);
    assert_eq!(t.registry.get("dlna:1"), None);
    t.discovery.inject(alive(true, location, "uuid:1::x"));
    settle().await;
    assert_eq!(t.registry.get("dlna:1"), None);
    assert_eq!(fetches.get(), 1);
    t.discovery.stop().await;
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn connect_by_address_probes_all_drivers_pins_survives_a_restart_can_be_forgotten() {
    let probed = Rc::new(RefCell::new(Vec::new()));
    let mut cast = TestDriver::new(ReceiverFamily::Cast);
    cast.probe = Some(Box::new({
        let probed = probed.clone();
        move |host| {
            probed.borrow_mut().push(host.clone());
            let found = ReceiverDraft {
                host,
                ..draft("cast:1", ReceiverFamily::Cast)
            };
            Box::pin(ready(Ok(vec![found])))
        }
    }));
    let mut dlna = TestDriver::new(ReceiverFamily::Dlna);
    dlna.probe = Some(Box::new(|_| {
        let refused = FarscreenError::new(ErrorCode::Unreachable, "refused");
        Box::pin(ready(Err(refused)))
    }));
    let mut airplay = TestDriver::new(ReceiverFamily::Airplay);
    airplay.probe = Some(Box::new(|_| Box::pin(std::future::pending())));
    let first = setup(vec![cast, dlna, airplay]);
    let command = Command::ReceiverAddByAddress {
        address: " tv.lan:8009 ".into(),
    };
    let result = first.deps.bus.execute(command, CommandOrigin::Panel).await;
    assert_eq!(result, CommandResult::OK);
    assert_eq!(*probed.borrow(), ["10.0.0.2"]);
    assert_eq!(first.registry.get("cast:1").unwrap().pinned, Some(true));
    assert_eq!(first.store.pinned.borrow()[0].address, "tv.lan:8009");

    let reachable = Rc::new(Cell::new(false));
    let mut cast = TestDriver::new(ReceiverFamily::Cast);
    cast.probe = Some(Box::new({
        let reachable = reachable.clone();
        move |host| {
            let renamed = ReceiverDraft {
                host,
                name: "Renamed".into(),
                ..draft("cast:1", ReceiverFamily::Cast)
            };
            let found = if reachable.get() {
                vec![renamed]
            } else {
                Vec::new()
            };
            Box::pin(ready(Ok(found)))
        }
    }));
    let store = Some(first.store.clone());
    let second = setup_with(vec![cast], quick_options(), store, FakeNet::new());
    second.discovery.start();
    assert_eq!(online(&second.registry, "cast:1"), Some(false));
    assert!(second.discovery.scanning());
    second.discovery.rescan().await;
    assert!(!second.discovery.scanning());
    reachable.set(true);
    second.discovery.rescan().await;
    assert_eq!(online(&second.registry, "cast:1"), Some(true));
    assert_eq!(second.store.pinned.borrow()[0].receivers[0].name, "Renamed");
    let password = StoredCredential {
        password: Some("x".into()),
        pairing: None,
    };
    second.store.set_credential("cast:1", Some(password));
    let forget = Command::ReceiverForget {
        receiver_id: "cast:1".into(),
    };
    let result = second.deps.bus.execute(forget, CommandOrigin::Panel).await;
    assert_eq!(result, CommandResult::OK);
    assert!(second.store.pinned.borrow().is_empty());
    assert!(second.store.credentials.borrow().is_empty());
    assert_eq!(second.registry.get("cast:1"), None);
    second.discovery.stop().await;
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn connect_by_address_says_when_the_address_is_on_another_network() {
    let wifi = LanAddress {
        address: [172, 16, 30, 105].into(),
        prefix: 20,
        interface: "Wi-Fi".into(),
        is_virtual: false,
    };
    let vm = LanAddress {
        address: [192, 168, 69, 1].into(),
        prefix: 24,
        interface: "VMnet8".into(),
        is_virtual: true,
    };
    let both = [wifi.clone(), vm.clone()];
    let hint = crate::other_network_hint([192, 168, 7, 228].into(), &both).unwrap();
    assert!(
        hint.contains(
            "at 192.168.7.228. That address is not on the network this PC is connected to \
             (Wi-Fi, 172.16.16.0/20)"
        ),
        "{hint}"
    );
    // On one of our networks (virtual ones too), or no real network known: the usual message.
    assert_eq!(
        crate::other_network_hint([172, 16, 20, 9].into(), &both),
        None
    );
    assert_eq!(
        crate::other_network_hint([192, 168, 69, 7].into(), &both),
        None
    );
    assert_eq!(
        crate::other_network_hint([192, 168, 7, 228].into(), &[vm]),
        None
    );
    assert_eq!(
        crate::other_network_hint([192, 168, 7, 228].into(), &[]),
        None
    );

    let mut cast = TestDriver::new(ReceiverFamily::Cast);
    cast.probe = Some(Box::new(|_| Box::pin(ready(Ok(Vec::new())))));
    let net = FakeNet::new();
    net.set(vec![wifi]);
    let t = setup_with(vec![cast], quick_options(), None, net);
    let error = t
        .discovery
        .add_by_address("192.168.7.228".into())
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Unreachable);
    assert!(
        error.message.contains("another network"),
        "{}",
        error.message
    );
    let error = t
        .discovery
        .add_by_address("172.16.20.9".into())
        .await
        .unwrap_err();
    assert!(
        error
            .message
            .starts_with("No supported receiver answered at 172.16.20.9"),
        "{}",
        error.message
    );
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn connect_by_address_helpful_errors() {
    let mut cast = TestDriver::new(ReceiverFamily::Cast);
    cast.probe = Some(Box::new(|_| Box::pin(ready(Ok(Vec::new())))));
    let options = DiscoveryOptions {
        resolve_host: Rc::new(|_| Box::pin(ready(Ok(Vec::new())))),
        ..quick_options()
    };
    let t = setup_with(vec![cast], options, None, FakeNet::new());
    let error = t
        .discovery
        .add_by_address("10.0.0.9".into())
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Unreachable);
    let error = t
        .discovery
        .add_by_address("nobody.local".into())
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Unreachable);
    assert!(error.message.contains("nobody.local"), "{}", error.message);
    for bad in ["", "   ", "two words", "http://", "-x-", "a..b"] {
        let error = t.discovery.add_by_address(bad.into()).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::Invalid, "{bad:?}");
    }
    assert_eq!(
        parse_address("http://192.168.1.4:8008/path").unwrap(),
        "192.168.1.4"
    );
    assert_eq!(parse_address("[fe80::1]:80").unwrap(), "fe80::1");
    assert_eq!(
        parse_address("Living-Room.local.").unwrap(),
        "living-room.local"
    );
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn stop_during_a_sweep_ends_it_at_once_late_description_fetches_are_ignored() {
    let answers = Answers::default();
    let held = answers.hold();
    let mut dlna = TestDriver::new(ReceiverFamily::Dlna);
    dlna.ssdp = &[RENDERER];
    dlna.from_ssdp = Some(Box::new(move |_| {
        let answers = answers.clone();
        Box::pin(async move {
            answers.next().await?;
            Ok(Some(draft("dlna:1", ReceiverFamily::Dlna)))
        })
    }));
    let options = DiscoveryOptions {
        sweep: Duration::from_secs(10),
        ..quick_options()
    };
    let t = setup_with(vec![dlna], options, None, FakeNet::new());
    t.discovery.start();
    t.discovery
        .inject(alive(true, "http://10.0.0.3/", "uuid:1"));
    settle().await;
    assert!(t.discovery.scanning());
    let before = Instant::now();
    t.discovery.stop().await;
    t.discovery.stop().await;
    assert!(held.is_cancelled(), "the fetch was dropped");
    held.release();
    settle().await;
    assert!(before.elapsed() < Duration::from_secs(1));
    assert!(!t.discovery.scanning());
    assert!(t.registry.list().is_empty());
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_stop_that_is_not_awaited_still_ends_the_task() {
    let fetches = Rc::new(Cell::new(0));
    let mut dlna = TestDriver::new(ReceiverFamily::Dlna);
    dlna.ssdp = &[RENDERER];
    dlna.from_ssdp = Some(Box::new({
        let fetches = fetches.clone();
        move |_| {
            fetches.set(fetches.get() + 1);
            Box::pin(ready(Ok(Some(draft("dlna:1", ReceiverFamily::Dlna)))))
        }
    }));
    let t = setup(vec![dlna]);
    t.discovery.start();
    drop(t.discovery.stop());
    settle().await;
    assert!(!t.discovery.scanning());
    t.discovery.start();
    t.discovery
        .inject(alive(true, "http://10.0.0.3/", "uuid:1"));
    settle().await;
    assert_eq!(fetches.get(), 1, "one task, not two");
    t.discovery.stop().await;
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn every_change_of_scanning_reaches_the_state() {
    let options = DiscoveryOptions {
        sweep: Duration::from_secs(1),
        ..quick_options()
    };
    let t = setup_with(Vec::new(), options, None, FakeNet::new());
    let state = t.deps.state.clone();
    assert!(!state.snapshot().scanning);
    t.discovery.start();
    // `snapshot` builds again only after an invalidation, so it shows whether there was one.
    assert!(state.snapshot().scanning);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(!t.discovery.scanning());
    assert!(!state.snapshot().scanning);
    let result = t
        .deps
        .bus
        .execute(Command::DiscoveryRescan, CommandOrigin::Panel)
        .await;
    assert_eq!(result, CommandResult::OK);
    settle().await;
    assert!(state.snapshot().scanning);
    t.discovery.stop().await;
    assert!(!state.snapshot().scanning);
    // Without discovery running a rescan does nothing and ends at once.
    t.discovery.rescan().await;
    assert!(!state.snapshot().scanning);
    t.registry.upsert(
        draft("cast:1", ReceiverFamily::Cast),
        farscreen_model::DiscoverySource::Mdns,
    );
    assert_eq!(state.snapshot().receivers.len(), 1);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn switching_a_family_on_again_brings_its_pinned_receivers_back() {
    let pinned = Receiver {
        pinned: Some(true),
        ..farscreen_core::testing::receiver("cast:1", ReceiverFamily::Cast)
    };
    let store = FakeStore::new();
    let pin = farscreen_core::PinnedReceiver {
        address: "10.0.0.2".into(),
        receivers: vec![pinned],
    };
    store.set_pinned(vec![pin]);
    store.change(|s| s.enable_cast = false);
    let t = setup_with(Vec::new(), quick_options(), Some(store), FakeNet::new());
    t.discovery.start();
    settle().await;
    assert_eq!(t.registry.get("cast:1"), None);
    t.store.change(|s| s.enable_cast = true);
    settle().await;
    assert_eq!(online(&t.registry, "cast:1"), Some(false));
    t.discovery.stop().await;
}

// ---- sockets on loopback ----------------------------------------------------------------------------

const CAST: &str = "_googlecast._tcp.local";
const LOOP_MDNS: u16 = 4828;
const LOOP_SSDP: u16 = 4829;
const TARGET: &str = "urn:farscreen-test:device:Renderer:1";

/// A device on 127.0.0.1 that joins the group there and nowhere else.
fn loopback_peer(group: SocketAddrV4) -> tokio::net::UdpSocket {
    use socket2::{Domain, Protocol, SockAddr, Socket, Type};
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).unwrap();
    socket.set_reuse_address(true).unwrap();
    let at = SocketAddrV4::new(Ipv4Addr::LOCALHOST, group.port());
    socket.bind(&SockAddr::from(at)).unwrap();
    socket.set_multicast_if_v4(&Ipv4Addr::LOCALHOST).unwrap();
    socket
        .join_multicast_v4(group.ip(), &Ipv4Addr::LOCALHOST)
        .unwrap();
    socket.set_nonblocking(true).unwrap();
    tokio::net::UdpSocket::from_std(socket.into()).unwrap()
}

fn mdns_answer() -> Vec<u8> {
    let instance: Vec<String> = ["Loop TV"]
        .into_iter()
        .map(String::from)
        .chain(split_name(CAST))
        .collect();
    let record = |name: Vec<String>, data| DnsRecord {
        name,
        ttl: 120,
        flush: true,
        data,
    };
    let txt = BTreeMap::from([("id".to_owned(), "loop".to_owned())]);
    let message = DnsMessage {
        response: true,
        records: vec![
            record(split_name(CAST), DnsData::Ptr(instance.clone())),
            record(
                instance.clone(),
                DnsData::Srv {
                    port: 8009,
                    target: split_name("loop.local"),
                },
            ),
            record(instance, DnsData::Txt(txt)),
            record(
                split_name("loop.local"),
                DnsData::Address(Ipv4Addr::LOCALHOST.into()),
            ),
        ],
        ..DnsMessage::default()
    };
    encode_message(&message).unwrap()
}

/// Real sockets need real time.
#[tokio::test(flavor = "local")]
async fn finds_receivers_with_mdns_and_ssdp_on_loopback_sockets_only() {
    let mdns_group = SocketAddrV4::new(Ipv4Addr::new(224, 0, 0, 251), LOOP_MDNS);
    let ssdp_group = SocketAddrV4::new(Ipv4Addr::new(239, 255, 255, 250), LOOP_SSDP);
    let mdns_peer = Rc::new(loopback_peer(mdns_group));
    let ssdp_peer = Rc::new(loopback_peer(ssdp_group));
    let senders = Rc::new(RefCell::new(Vec::new()));

    let mdns_task = tokio::task::spawn_local({
        let (peer, senders) = (mdns_peer.clone(), senders.clone());
        async move {
            let mut buffer = vec![0; 9000];
            loop {
                let (size, from) = peer.recv_from(&mut buffer).await.unwrap();
                senders.borrow_mut().push(from.ip());
                let Ok(query) = decode_message(&buffer[..size]) else {
                    continue;
                };
                let asks = query
                    .questions
                    .iter()
                    .any(|q| q.kind == kind::PTR && q.name.join(".").eq_ignore_ascii_case(CAST));
                if !query.response && asks {
                    peer.send_to(&mdns_answer(), from).await.unwrap();
                }
            }
        }
    });
    let ssdp_task = tokio::task::spawn_local({
        let (peer, senders) = (ssdp_peer.clone(), senders.clone());
        async move {
            let mut buffer = vec![0; 9000];
            loop {
                let (size, from) = peer.recv_from(&mut buffer).await.unwrap();
                senders.borrow_mut().push(from.ip());
                let text = String::from_utf8_lossy(&buffer[..size]).into_owned();
                if !text.starts_with("M-SEARCH") || !text.contains(TARGET) {
                    continue;
                }
                let answer = format!(
                    "HTTP/1.1 200 OK\r\nCACHE-CONTROL: max-age=1800\r\nST: {TARGET}\r\n\
                     USN: uuid:searched::{TARGET}\r\nLOCATION: http://10.0.0.3:1400/d.xml\r\n\r\n"
                );
                peer.send_to(answer.as_bytes(), from).await.unwrap();
            }
        }
    });

    let mut cast = TestDriver::new(ReceiverFamily::Cast);
    cast.mdns = &[CAST];
    cast.from_mdns = Some(Box::new(|s, _| {
        let id = format!("cast:{}", s.txt.get("id")?);
        let host = s.addresses.first()?.to_string();
        Some(ReceiverDraft {
            host,
            port: s.port,
            ..draft(&id, ReceiverFamily::Cast)
        })
    }));
    let mut dlna = TestDriver::new(ReceiverFamily::Dlna);
    dlna.ssdp = &[TARGET];
    // Never fetches the description: nothing goes to another host.
    dlna.from_ssdp = Some(Box::new(|device| {
        let id = format!("dlna:{}", usn_device(&device.usn));
        Box::pin(ready(Ok(Some(draft(&id, ReceiverFamily::Dlna)))))
    }));
    let options = DiscoveryOptions {
        sweep: Duration::from_millis(200),
        sockets: SocketOptions {
            enabled: true,
            listen_any: false,
            mdns: mdns_group,
            ssdp: ssdp_group,
        },
        ..quick_options()
    };
    let t = setup_with(vec![cast, dlna], options, None, FakeNet::new());
    t.discovery.start();
    let notify = format!(
        "NOTIFY * HTTP/1.1\r\nHOST: {ssdp_group}\r\nNT: {TARGET}\r\nNTS: ssdp:alive\r\n\
         USN: uuid:announced::{TARGET}\r\nLOCATION: http://10.0.0.4/d.xml\r\n\r\n"
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    let wanted = ["cast:loop", "dlna:uuid:searched", "dlna:uuid:announced"];
    while Instant::now() < deadline {
        ssdp_peer
            .send_to(notify.as_bytes(), ssdp_group)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        if wanted
            .iter()
            .all(|id| online(&t.registry, id) == Some(true))
        {
            break;
        }
    }
    for id in wanted {
        assert_eq!(online(&t.registry, id), Some(true), "{id}");
    }
    // Every socket of discovery is bound to loopback and sends multicast there only.
    let (reply, opened) = tokio::sync::oneshot::channel();
    t.discovery.inject(Msg::Sockets(reply));
    let opened = opened.await.unwrap();
    assert_eq!(
        opened.len(),
        4,
        "shared and own mDNS port, SSDP search and announcements: {opened:?}"
    );
    for (bound, interface) in opened {
        assert_eq!(bound.ip(), IpAddr::from(Ipv4Addr::LOCALHOST));
        assert_eq!(interface, Ipv4Addr::LOCALHOST);
    }
    assert_eq!(t.registry.get("cast:loop").unwrap().host, "127.0.0.1");
    assert!(!senders.borrow().is_empty());
    let loopback = IpAddr::from(Ipv4Addr::LOCALHOST);
    assert!(
        senders.borrow().iter().all(|ip| *ip == loopback),
        "{:?}",
        senders.borrow()
    );
    t.discovery.stop().await;
    mdns_task.abort();
    ssdp_task.abort();
}
