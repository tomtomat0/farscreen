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
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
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
        // Tests never touch the real radio.
        bluetooth: None,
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
    let hint = crate::other_network_hint([192, 168, 40, 228].into(), &both).unwrap();
    assert!(
        hint.contains(
            "at 192.168.40.228. That address is not on the network this PC is connected to \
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
        crate::other_network_hint([192, 168, 40, 228].into(), &[vm]),
        None
    );
    assert_eq!(
        crate::other_network_hint([192, 168, 40, 228].into(), &[]),
        None
    );

    let mut cast = TestDriver::new(ReceiverFamily::Cast);
    cast.probe = Some(Box::new(|_| Box::pin(ready(Ok(Vec::new())))));
    let net = FakeNet::new();
    net.set(vec![wifi]);
    let t = setup_with(vec![cast], quick_options(), None, net);
    let error = t
        .discovery
        .add_by_address("192.168.40.228".into())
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
    // Linux gives multicast only to sockets bound to the group or to every address.
    let ip = if cfg!(target_os = "linux") {
        *group.ip()
    } else {
        Ipv4Addr::LOCALHOST
    };
    let at = SocketAddrV4::new(ip, group.port());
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
    // Every socket of discovery is bound to loopback and sends multicast there only. On Linux the
    // shared ones are bound to their group, which they join on loopback only.
    let (reply, opened) = tokio::sync::oneshot::channel();
    t.discovery.inject(Msg::Sockets(reply));
    let opened = opened.await.unwrap();
    assert_eq!(
        opened.len(),
        4,
        "shared and own mDNS port, SSDP search and announcements: {opened:?}"
    );
    for (bound, interface) in opened {
        let group = [mdns_group, ssdp_group]
            .map(SocketAddr::V4)
            .contains(&bound);
        let loopback = bound.ip() == IpAddr::from(Ipv4Addr::LOCALHOST);
        assert!(loopback || (cfg!(target_os = "linux") && group), "{bound}");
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

/// A USB adapter that is plugged in again within a few seconds has its old name and address, so the
/// list of addresses never changes. The sockets know the old one, which is gone.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "local")]
async fn an_adapter_that_came_back_with_its_address_gets_new_sockets() {
    use crate::sockets::adapter_number_for_tests as number;
    let options = DiscoveryOptions {
        sockets: SocketOptions {
            enabled: true,
            listen_any: false,
            mdns: SocketAddrV4::new(Ipv4Addr::new(224, 0, 0, 251), 4888),
            ssdp: SocketAddrV4::new(Ipv4Addr::new(239, 255, 255, 250), 4889),
        },
        ..quick_options()
    };
    number(2);
    let t = setup_with(Vec::new(), options, None, FakeNet::new());
    t.discovery.start();
    // The ports of our own are new with every socket.
    let ports = async || {
        let (reply, opened) = tokio::sync::oneshot::channel();
        t.discovery.inject(Msg::Sockets(reply));
        let opened = opened.await.unwrap();
        opened.iter().map(|(at, _)| at.port()).collect::<Vec<_>>()
    };
    let first = ports().await;
    assert_eq!(first.len(), 4);
    drop(t.discovery.rescan());
    assert_eq!(ports().await, first, "nothing happened to the adapter");

    // Looking for devices again, which also happens after standby, notices at once.
    number(3);
    drop(t.discovery.rescan());
    let second = ports().await;
    assert_ne!(second, first);

    // And without anybody asking.
    number(4);
    let deadline = Instant::now() + Duration::from_secs(5);
    while ports().await == second {
        assert!(Instant::now() < deadline, "still the old sockets");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    t.discovery.stop().await;
}

// ---- Bluetooth --------------------------------------------------------------------------------------

use crate::bluetooth::fake::FakeBluetooth;
use crate::bluetooth::{BleEvent, MAX_PROBES, MAX_PROBES_PER_WINDOW, PROBE_GAP};
use crate::discovery::{BT_BACKGROUND_WINDOW, BT_SWEEP_WINDOW};
use farscreen_model::{BluetoothState, DiscoverySource};

const ATV: [u8; 4] = [192, 168, 40, 228];
const ATV_ID: &str = "airplay:192.168.40.228";
const INTERVAL: Duration = Duration::from_secs(60);

/// What the drivers were asked.
#[derive(Default)]
struct Probes {
    airplay: RefCell<Vec<String>>,
    others: Cell<usize>,
    busy: Cell<usize>,
    most: Cell<usize>,
}

/// Counts a probe while it runs, also when it is dropped.
struct Busy(Rc<Probes>);

impl Busy {
    fn new(probes: &Rc<Probes>) -> Self {
        probes.busy.set(probes.busy.get() + 1);
        probes.most.set(probes.most.get().max(probes.busy.get()));
        Self(probes.clone())
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        self.0.busy.set(self.0.busy.get() - 1);
    }
}

/// An AirPlay driver that finds a TV named after the address it is asked about, after `wait`,
/// and Cast and DLNA drivers that only count.
fn bt_drivers(wait: Duration) -> (Vec<TestDriver>, Rc<Probes>) {
    let probes = Rc::new(Probes::default());
    let mut airplay = TestDriver::new(ReceiverFamily::Airplay);
    airplay.probe = Some(Box::new({
        let probes = probes.clone();
        move |host| {
            probes.airplay.borrow_mut().push(host.clone());
            let busy = Busy::new(&probes);
            let found = ReceiverDraft {
                name: format!("ATV {host}"),
                host: host.clone(),
                ..receiver_draft(&format!("airplay:{host}"), ReceiverFamily::Airplay)
            };
            Box::pin(async move {
                tokio::time::sleep(wait).await;
                drop(busy);
                Ok(vec![found])
            })
        }
    }));
    let mut drivers = vec![airplay];
    for family in [ReceiverFamily::Cast, ReceiverFamily::Dlna] {
        let mut driver = TestDriver::new(family);
        let probes = probes.clone();
        driver.probe = Some(Box::new(move |_| {
            probes.others.set(probes.others.get() + 1);
            Box::pin(ready(Ok(Vec::new())))
        }));
        drivers.push(driver);
    }
    (drivers, probes)
}

fn bt_setup(drivers: Vec<TestDriver>, net: Rc<FakeNet>) -> (Setup, Rc<FakeBluetooth>) {
    let bluetooth = FakeBluetooth::new();
    let options = DiscoveryOptions {
        interval: INTERVAL,
        bluetooth: Some(bluetooth.clone()),
        ..quick_options()
    };
    (setup_with(drivers, options, None, net), bluetooth)
}

fn source(registry: &Registry, id: &str) -> Option<DiscoverySource> {
    registry.get(id).map(|r| r.source)
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn apple_tvs_heard_over_bluetooth_are_probed_by_airplay_listed_and_aged() {
    let (drivers, probes) = bt_drivers(Duration::ZERO);
    let (t, bt) = bt_setup(drivers, FakeNet::new());
    let state = t.deps.state.clone();
    let t0 = Instant::now();
    t.discovery.start();
    settle().await;
    assert_eq!(bt.watching.get(), 1);
    assert_eq!(bt.started(), 0, "no scan before the radio is known");
    assert_eq!(state.snapshot().bluetooth, None);
    bt.set_radio(BluetoothState::On);
    settle().await;
    assert_eq!(state.snapshot().bluetooth, Some(BluetoothState::On));
    assert_eq!(bt.active.get(), 1, "a window opens at once");
    for _ in 0..5 {
        assert!(bt.hear(ATV));
    }
    settle().await;
    let tv = t.registry.get(ATV_ID).unwrap();
    assert!(tv.online);
    assert_eq!(tv.source, DiscoverySource::Bluetooth);
    assert_eq!(*probes.airplay.borrow(), ["192.168.40.228"]);
    assert_eq!(probes.others.get(), 0, "only the AirPlay driver probes");
    assert_eq!(state.snapshot().receivers.len(), 1);
    assert_eq!(tv.pinned, None, "nothing is pinned");

    // The window ends; the background opens a short one every interval.
    tokio::time::sleep(BT_SWEEP_WINDOW).await;
    assert_eq!(bt.active.get(), 0, "the scanner is dropped between windows");
    for k in 1..=6 {
        tokio::time::sleep_until(t0 + INTERVAL * k + Duration::from_millis(5)).await;
        assert_eq!(bt.active.get(), 1, "window {k}");
        assert!(bt.hear(ATV));
        settle().await;
        tokio::time::sleep(BT_BACKGROUND_WINDOW).await;
        assert_eq!(bt.active.get(), 0);
        assert_eq!(online(&t.registry, ATV_ID), Some(true));
    }
    assert_eq!(bt.started(), 7);
    let later = t.registry.get(ATV_ID).unwrap();
    assert!(later.last_seen > tv.last_seen, "adverts keep it fresh");
    // Six minutes of adverts: probed again once the gap was over, never more often.
    assert!(PROBE_GAP < INTERVAL * 6);
    assert_eq!(probes.airplay.borrow().len(), 2);

    // Silence: offline after a few intervals, then gone like any other receiver.
    tokio::time::sleep(INTERVAL * 3).await;
    assert_eq!(
        online(&t.registry, ATV_ID),
        Some(true),
        "a few missed windows are fine"
    );
    tokio::time::sleep(INTERVAL * 2).await;
    assert_eq!(t.registry.get(ATV_ID), None);
    t.discovery.stop().await;
}

/// Hundreds of addresses, good and bad, given time to pass the queue of 64.
async fn flood(bt: &FakeBluetooth) {
    let bad = [
        [172, 16, 30, 105],
        [224, 0, 0, 251],
        [100, 64, 0, 1],
        [169, 254, 0, 9],
    ];
    for n in 0..=255u8 {
        for address in [[10, 1, n / 16, n % 16 + 1], [8, 8, 8, n], [127, 0, 0, n]] {
            assert!(bt.hear(address));
        }
        assert!(bt.hear(bad[usize::from(n % 4)]));
        if n % 8 == 0 {
            settle().await;
        }
    }
    settle().await;
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_flood_of_fake_adverts_cannot_make_farscreen_spray_requests() {
    let (drivers, probes) = bt_drivers(Duration::from_millis(20));
    let net = FakeNet::new();
    net.set(vec![farscreen_core::testing::lan_address(
        [172, 16, 30, 105],
        20,
    )]);
    let (t, bt) = bt_setup(drivers, net);
    t.discovery.start();
    settle().await;
    assert!(bt.set_radio(BluetoothState::On));
    settle().await;
    for _ in 0..2 {
        flood(&bt).await;
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    let asked = probes.airplay.borrow().clone();
    assert_eq!(asked.len(), MAX_PROBES_PER_WINDOW, "{asked:?}");
    assert!(asked.iter().all(|a| a.starts_with("10.1.")), "{asked:?}");
    assert_eq!(probes.most.get(), MAX_PROBES);
    // The next window: the same addresses are not asked again, only those still in line.
    tokio::time::sleep(INTERVAL).await;
    for _ in 0..2 {
        flood(&bt).await;
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    let asked = probes.airplay.borrow().clone();
    assert_eq!(asked.len(), 2 * MAX_PROBES_PER_WINDOW);
    let distinct: std::collections::BTreeSet<_> = asked.iter().collect();
    assert_eq!(distinct.len(), asked.len(), "each address once per gap");
    assert_eq!(probes.others.get(), 0);
    t.discovery.stop().await;
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn bluetooth_finds_what_mdns_does_not_and_never_takes_the_label_from_other_sources() {
    let (mut drivers, probes) = bt_drivers(Duration::ZERO);
    let airplay = &mut drivers[0];
    airplay.mdns = &["_airplay._tcp.local"];
    airplay.from_mdns = Some(Box::new(|s, _| {
        let host = s.addresses.first()?.to_string();
        let id = format!("airplay:{host}");
        Some(ReceiverDraft {
            host,
            ..receiver_draft(&id, ReceiverFamily::Airplay)
        })
    }));
    let (t, bt) = bt_setup(drivers, FakeNet::new());
    t.discovery.start();
    settle().await;
    assert!(bt.set_radio(BluetoothState::On));
    settle().await;
    let service = MdnsService {
        kind: "_airplay._tcp.local".into(),
        name: "Meeting room".into(),
        host: "atv.local".into(),
        addresses: vec![IpAddr::from(ATV)],
        port: 7000,
        txt: BTreeMap::new(),
    };
    t.discovery.inject(Msg::Cache(CacheEvent::Up(service)));
    settle().await;
    bt.hear(ATV);
    settle().await;
    assert!(probes.airplay.borrow().is_empty(), "mDNS lists it already");
    assert_eq!(source(&t.registry, ATV_ID), Some(DiscoverySource::Mdns));

    // mDNS loses it; Bluetooth takes over in the next window.
    let (kind, name) = ("_airplay._tcp.local".to_owned(), "Meeting room".to_owned());
    t.discovery
        .inject(Msg::Cache(CacheEvent::Down { kind, name }));
    settle().await;
    assert_eq!(online(&t.registry, ATV_ID), Some(false));
    tokio::time::sleep(INTERVAL).await;
    bt.hear(ATV);
    settle().await;
    assert_eq!(probes.airplay.borrow().len(), 1);
    assert_eq!(online(&t.registry, ATV_ID), Some(true));
    assert_eq!(
        source(&t.registry, ATV_ID),
        Some(DiscoverySource::Bluetooth)
    );

    // Another source finds it: the Bluetooth label goes and stays gone.
    let service = MdnsService {
        kind: "_airplay._tcp.local".into(),
        name: "Meeting room".into(),
        host: "atv.local".into(),
        addresses: vec![IpAddr::from(ATV)],
        port: 7000,
        txt: BTreeMap::from([("x".to_owned(), "1".to_owned())]),
    };
    t.discovery.inject(Msg::Cache(CacheEvent::Up(service)));
    settle().await;
    assert_eq!(source(&t.registry, ATV_ID), Some(DiscoverySource::Mdns));
    tokio::time::sleep(PROBE_GAP).await;
    bt.hear(ATV);
    settle().await;
    assert_eq!(source(&t.registry, ATV_ID), Some(DiscoverySource::Mdns));

    // Added by address: it is the user's now.
    tokio::time::sleep(INTERVAL).await;
    bt.hear([192, 168, 40, 229]);
    settle().await;
    let other = "airplay:192.168.40.229";
    assert_eq!(source(&t.registry, other), Some(DiscoverySource::Bluetooth));
    let added = t.discovery.add_by_address("192.168.40.229".into()).await;
    assert_eq!(added.unwrap().len(), 1);
    let pinned = t.registry.get(other).unwrap();
    assert_eq!(pinned.source, DiscoverySource::Manual);
    assert_eq!(pinned.pinned, Some(true));
    t.discovery.stop().await;
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn no_scan_without_airplay_or_with_bluetooth_off_and_unavailable_is_quiet() {
    let (drivers, _probes) = bt_drivers(Duration::ZERO);
    let (t, bt) = bt_setup(drivers, FakeNet::new());
    let state = t.deps.state.clone();
    t.store.change(|s| s.enable_airplay = false);
    t.discovery.start();
    settle().await;
    assert!(bt.set_radio(BluetoothState::On));
    settle().await;
    t.discovery.rescan().await;
    assert_eq!(bt.started(), 0, "AirPlay is off");
    t.store.change(|s| s.enable_airplay = true);
    settle().await;
    assert_eq!(bt.active.get(), 1, "switched on: a window opens");
    bt.hear(ATV);
    settle().await;
    assert_eq!(online(&t.registry, ATV_ID), Some(true));
    t.store.change(|s| s.enable_airplay = false);
    settle().await;
    assert_eq!(bt.active.get(), 0, "switched off mid-window");
    assert_eq!(t.registry.get(ATV_ID), None);
    assert!(!bt.hear(ATV), "the scan is gone");
    t.store.change(|s| s.enable_airplay = true);
    settle().await;
    assert_eq!(bt.active.get(), 1);

    // Unavailable: the window ends without a word to the user; the next one tries again.
    let started = bt.started();
    assert!(bt.send(BleEvent::Unavailable));
    settle().await;
    assert_eq!(bt.active.get(), 0);
    assert!(t.deps.notices.list().is_empty());
    tokio::time::sleep(INTERVAL).await;
    assert_eq!(bt.started(), started + 1, "tried again");
    tokio::time::sleep(BT_BACKGROUND_WINDOW).await;

    // Off: shown in the state, no scans until it is on again, and then one at once.
    bt.set_radio(BluetoothState::Off);
    settle().await;
    assert_eq!(state.snapshot().bluetooth, Some(BluetoothState::Off));
    let started = bt.started();
    t.discovery.rescan().await;
    tokio::time::sleep(INTERVAL).await;
    assert_eq!(bt.started(), started);
    bt.set_radio(BluetoothState::On);
    settle().await;
    assert_eq!(bt.active.get(), 1);
    bt.set_radio(BluetoothState::Off);
    settle().await;
    assert_eq!(bt.active.get(), 0, "turned off mid-window");
    bt.set_radio(BluetoothState::None);
    settle().await;
    assert_eq!(state.snapshot().bluetooth, Some(BluetoothState::None));
    t.discovery.rescan().await;
    assert_eq!(bt.started(), started + 1);
    assert!(t.deps.notices.list().is_empty());
    t.discovery.stop().await;
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn stop_mid_scan_drops_the_scanner_and_the_radio_and_ignores_late_adverts() {
    let answers = Answers::default();
    let held = answers.hold();
    let mut airplay = TestDriver::new(ReceiverFamily::Airplay);
    airplay.probe = Some(Box::new(move |host| {
        let answers = answers.clone();
        Box::pin(async move {
            answers.next().await?;
            let id = format!("airplay:{host}");
            Ok(vec![ReceiverDraft {
                host,
                ..receiver_draft(&id, ReceiverFamily::Airplay)
            }])
        })
    }));
    let options = DiscoveryOptions {
        probe_timeout: Duration::from_secs(30),
        ..quick_options()
    };
    let bt = FakeBluetooth::new();
    let options = DiscoveryOptions {
        bluetooth: Some(bt.clone()),
        ..options
    };
    let t = setup_with(vec![airplay], options, None, FakeNet::new());
    t.discovery.start();
    settle().await;
    assert!(bt.set_radio(BluetoothState::On));
    settle().await;
    bt.hear(ATV);
    settle().await;
    assert_eq!(bt.active.get(), 1);
    t.discovery.stop().await;
    assert_eq!(bt.active.get(), 0, "the scanner is dropped");
    assert_eq!(bt.watching.get(), 0, "the radio is let go");
    assert!(held.is_cancelled(), "the probe was dropped");
    held.release();
    assert!(!bt.hear(ATV), "late adverts reach nobody");
    settle().await;
    assert!(t.registry.list().is_empty());
    assert_eq!(t.deps.state.snapshot().bluetooth, None);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_tv_heard_but_out_of_reach_goes_offline_and_another_network_is_tried_at_once() {
    let reachable = Rc::new(Cell::new(true));
    let asked = Rc::new(Cell::new(0));
    let mut airplay = TestDriver::new(ReceiverFamily::Airplay);
    airplay.probe = Some(Box::new({
        let (reachable, asked) = (reachable.clone(), asked.clone());
        move |host| {
            asked.set(asked.get() + 1);
            let draft = ReceiverDraft {
                host: host.clone(),
                ..receiver_draft(&format!("airplay:{host}"), ReceiverFamily::Airplay)
            };
            let found = if reachable.get() {
                vec![draft]
            } else {
                Vec::new()
            };
            Box::pin(ready(Ok(found)))
        }
    }));
    let net = FakeNet::new();
    let (t, bt) = bt_setup(vec![airplay], net.clone());
    let t0 = Instant::now();
    t.discovery.start();
    settle().await;
    assert!(bt.set_radio(BluetoothState::On));
    settle().await;
    bt.hear(ATV);
    settle().await;
    assert_eq!(online(&t.registry, ATV_ID), Some(true));

    // Still heard, no longer answering: offline once the gap allows a new probe.
    reachable.set(false);
    for k in 1..=5 {
        tokio::time::sleep_until(t0 + INTERVAL * k + Duration::from_millis(5)).await;
        assert!(bt.hear(ATV));
        settle().await;
        let expected = if INTERVAL * k < PROBE_GAP {
            Some(true)
        } else {
            Some(false)
        };
        assert_eq!(online(&t.registry, ATV_ID), expected, "window {k}");
    }
    assert_eq!(asked.get(), 2);
    tokio::time::sleep(INTERVAL).await;
    bt.hear(ATV);
    settle().await;
    assert_eq!(
        t.registry.get(ATV_ID),
        None,
        "dropped like any offline receiver"
    );

    // This computer joins the network the TV is reachable from: asked again at the next advert.
    // Between windows, so that only the network change can open one.
    tokio::time::sleep(BT_BACKGROUND_WINDOW).await;
    assert_eq!(bt.active.get(), 0, "between windows");
    let started = bt.started();
    reachable.set(true);
    net.set(vec![farscreen_core::testing::lan_address(
        [172, 16, 30, 105],
        20,
    )]);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(bt.active.get(), 1, "a window opens for the new network");
    assert_eq!(bt.started(), started + 1);
    assert!(bt.hear(ATV));
    settle().await;
    assert_eq!(asked.get(), 3);
    assert_eq!(online(&t.registry, ATV_ID), Some(true));
    t.discovery.stop().await;
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn dropping_discovery_without_stop_ends_scanning_and_lets_go_of_the_radio() {
    let (drivers, probes) = bt_drivers(Duration::ZERO);
    let (t, bt) = bt_setup(drivers, FakeNet::new());
    t.discovery.start();
    settle().await;
    assert!(bt.set_radio(BluetoothState::On));
    settle().await;
    assert_eq!((bt.active.get(), bt.watching.get()), (1, 1));
    drop(t.discovery);
    settle().await;
    assert_eq!(bt.active.get(), 0, "the scanner is dropped");
    assert_eq!(bt.watching.get(), 0, "the radio is let go");
    tokio::time::sleep(INTERVAL * 2).await;
    assert_eq!(bt.started(), 1, "no more windows");
    assert!(probes.airplay.borrow().is_empty());
}

/// An AirPlay driver as in [`bt_drivers`] that also lists what mDNS announces, by address.
fn bt_drivers_with_mdns() -> (Vec<TestDriver>, Rc<Probes>) {
    let (mut drivers, probes) = bt_drivers(Duration::ZERO);
    let airplay = &mut drivers[0];
    airplay.mdns = &["_airplay._tcp.local"];
    airplay.from_mdns = Some(Box::new(|s, _| {
        let host = s.addresses.first()?.to_string();
        let id = format!("airplay:{host}");
        Some(ReceiverDraft {
            host,
            ..receiver_draft(&id, ReceiverFamily::Airplay)
        })
    }));
    (drivers, probes)
}

fn airplay_service(name: &str, address: [u8; 4]) -> MdnsService {
    MdnsService {
        kind: "_airplay._tcp.local".into(),
        name: name.into(),
        host: format!("{name}.local"),
        addresses: vec![IpAddr::from(address)],
        port: 7000,
        txt: BTreeMap::new(),
    }
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn receivers_that_mdns_lists_do_not_use_up_the_probes_of_a_window() {
    let (drivers, probes) = bt_drivers_with_mdns();
    let (t, bt) = bt_setup(drivers, FakeNet::new());
    t.discovery.start();
    settle().await;
    let busy = MAX_PROBES_PER_WINDOW as u8 + 8;
    for n in 1..=busy {
        let service = airplay_service(&format!("mac{n}"), [192, 168, 8, n]);
        t.discovery.inject(Msg::Cache(CacheEvent::Up(service)));
    }
    settle().await;
    assert!(bt.set_radio(BluetoothState::On));
    settle().await;
    // A busy network: every Mac that mDNS lists also announces itself over Bluetooth.
    for n in 1..=busy {
        assert!(bt.hear([192, 168, 8, n]));
    }
    assert!(bt.hear(ATV));
    settle().await;
    assert_eq!(*probes.airplay.borrow(), ["192.168.40.228"]);
    assert_eq!(online(&t.registry, ATV_ID), Some(true));
    t.discovery.stop().await;
}

/// An AirPlay driver where every address answers as the same Apple TV.
fn one_tv_driver() -> (TestDriver, Rc<RefCell<Vec<String>>>) {
    let asked = Rc::new(RefCell::new(Vec::new()));
    let mut airplay = TestDriver::new(ReceiverFamily::Airplay);
    airplay.probe = Some(Box::new({
        let asked = asked.clone();
        move |host| {
            asked.borrow_mut().push(host.clone());
            let draft = ReceiverDraft {
                host,
                ..receiver_draft("airplay:atv", ReceiverFamily::Airplay)
            };
            Box::pin(ready(Ok(vec![draft])))
        }
    }));
    (airplay, asked)
}

fn host(registry: &Registry, id: &str) -> Option<String> {
    registry.get(id).map(|r| r.host)
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_tv_that_moves_to_another_address_stays_online_and_follows_it() {
    let (airplay, _asked) = one_tv_driver();
    let (t, bt) = bt_setup(vec![airplay], FakeNet::new());
    let t0 = Instant::now();
    t.discovery.start();
    settle().await;
    assert!(bt.set_radio(BluetoothState::On));
    settle().await;
    assert!(bt.hear(ATV));
    settle().await;
    assert_eq!(
        host(&t.registry, "airplay:atv").as_deref(),
        Some("192.168.40.228")
    );
    // A new lease: only the new address is heard from now on.
    let mut events = t.registry.events().subscribe();
    for k in 1..=8 {
        tokio::time::sleep_until(t0 + INTERVAL * k + Duration::from_millis(5)).await;
        assert_eq!(online(&t.registry, "airplay:atv"), Some(true), "window {k}");
        assert!(bt.hear([192, 168, 40, 230]));
        settle().await;
        assert_eq!(online(&t.registry, "airplay:atv"), Some(true), "window {k}");
    }
    assert_eq!(
        host(&t.registry, "airplay:atv").as_deref(),
        Some("192.168.40.230")
    );
    let mut offline = 0;
    while let Some(event) = events.try_recv() {
        offline += usize::from(matches!(event, farscreen_core::RegistryEvent::Offline(_)));
    }
    assert_eq!(offline, 0, "no flicker");
    t.discovery.stop().await;
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn another_address_answering_as_a_tv_that_is_still_heard_does_not_take_it_over() {
    let (airplay, asked) = one_tv_driver();
    let (t, bt) = bt_setup(vec![airplay], FakeNet::new());
    let t0 = Instant::now();
    t.discovery.start();
    settle().await;
    assert!(bt.set_radio(BluetoothState::On));
    settle().await;
    assert!(bt.hear(ATV));
    settle().await;
    let laptop = [10, 20, 0, 5];
    for k in 1..=7 {
        tokio::time::sleep_until(t0 + INTERVAL * k + Duration::from_millis(5)).await;
        assert!(bt.hear(laptop));
        settle().await;
        assert!(bt.hear(ATV));
        settle().await;
        let now = host(&t.registry, "airplay:atv");
        assert_eq!(now.as_deref(), Some("192.168.40.228"), "window {k}");
    }
    assert!(
        asked.borrow().iter().any(|a| a == "10.20.0.5"),
        "it was asked"
    );
    t.discovery.stop().await;
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_radio_that_was_missing_or_unreadable_is_looked_for_again() {
    let (drivers, _probes) = bt_drivers(Duration::ZERO);
    let (t, bt) = bt_setup(drivers, FakeNet::new());
    let state = t.deps.state.clone();
    t.discovery.start();
    settle().await;
    // No radio at start: reported, and then the source lets go.
    assert!(bt.set_radio(BluetoothState::None));
    bt.release_radio();
    settle().await;
    assert_eq!(state.snapshot().bluetooth, Some(BluetoothState::None));
    assert_eq!(bt.watching.get(), 0);
    // A dongle is plugged in later: found at the next background round.
    tokio::time::sleep(INTERVAL).await;
    assert_eq!(bt.watching.get(), 1, "looked for again");
    assert_eq!(
        state.snapshot().bluetooth,
        Some(BluetoothState::None),
        "kept meanwhile"
    );
    assert!(bt.set_radio(BluetoothState::On));
    settle().await;
    assert_eq!(state.snapshot().bluetooth, Some(BluetoothState::On));
    assert_eq!(bt.active.get(), 1, "a window opens at once");
    // A radio that is watched is not looked for again.
    tokio::time::sleep(INTERVAL * 2).await;
    assert_eq!(bt.watching.get(), 1);
    t.discovery.stop().await;
}
