//! The source against a stand-in for BlueZ on a bus of its own. What the stand-in does and in
//! which order follows the source of BlueZ 5.72 (`src/adv_monitor.c`, `src/adapter.c`).

use super::*;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::watch;
use tokio::time::timeout;
use zbus::message::{Flags, Header};
use zbus::object_server::SignalEmitter;
use zbus::zvariant::Value;

/// Flags, seed, 192.168.40.228, port: what an Apple TV announces.
const TV: &[u8] = &[
    0x09, 0x08, 0x03, 0x2A, 192, 168, 40, 228, 0x1B, 0x58, 0x16, 0x08,
];
const TV_ADDRESS: Ipv4Addr = Ipv4Addr::new(192, 168, 40, 228);
/// A phone nearby.
const PHONE: &[u8] = &[0x10, 0x05, 0x01, 0x18, 0x44, 0x55, 0x66];

const HCI0: &str = "/org/bluez/hci0";
const HCI1: &str = "/org/bluez/hci1";

/// A bus daemon that ends with the test.
struct Bus {
    daemon: Child,
    address: String,
    _folder: farscreen_core::testing::TempFolder,
}

impl Bus {
    async fn start() -> Self {
        let folder = farscreen_core::testing::TempFolder::new();
        let config = folder.path().join("bus.conf");
        // No folders of services: nothing of this computer is started.
        let text = format!(
            r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <listen>unix:path={}/bus</listen>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>"#,
            folder.path().display()
        );
        std::fs::write(&config, text).unwrap();
        let mut daemon = Command::new("dbus-daemon")
            .arg("--nofork")
            .arg("--print-address")
            .arg(format!("--config-file={}", config.display()))
            .stdout(Stdio::piped())
            .spawn()
            .expect("dbus-daemon is installed (package dbus)");
        let out = tokio::process::ChildStdout::from_std(daemon.stdout.take().unwrap()).unwrap();
        let mut address = String::new();
        BufReader::new(out).read_line(&mut address).await.unwrap();
        Self {
            daemon,
            address: address.trim().to_owned(),
            _folder: folder,
        }
    }

    fn source(&self) -> BlueZ {
        BlueZ::at(&self.address)
    }
}

impl Drop for Bus {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
    }
}

/// Our side as the stand-in knows it.
#[derive(Clone, Debug)]
struct App {
    owner: String,
    monitor: OwnedObjectPath,
}

#[derive(Default)]
struct Seen {
    apps: Mutex<Vec<App>>,
    /// Active scans anybody asked for. Must stay 0.
    active_scans: AtomicUsize,
    /// `RegisterMonitor` answers with an error.
    refuse: bool,
}

struct FakeAdapter {
    powered: bool,
    seen: Arc<Seen>,
}

#[zbus::interface(name = "org.bluez.Adapter1")]
impl FakeAdapter {
    fn start_discovery(&self) {
        self.seen.active_scans.fetch_add(1, Ordering::SeqCst);
    }

    fn set_discovery_filter(&self, _filter: HashMap<String, OwnedValue>) {
        self.seen.active_scans.fetch_add(1, Ordering::SeqCst);
    }

    #[zbus(property)]
    fn powered(&self) -> bool {
        self.powered
    }
}

struct FakeManager {
    seen: Arc<Seen>,
    types: Vec<String>,
}

#[zbus::interface(name = "org.bluez.AdvertisementMonitorManager1")]
impl FakeManager {
    /// Reads the monitors below the root and answers when it has, as BlueZ does.
    async fn register_monitor(
        &self,
        application: OwnedObjectPath,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] bus: &Connection,
    ) -> zbus::fdo::Result<()> {
        if self.seen.refuse {
            return Err(zbus::fdo::Error::Failed("no more monitors".into()));
        }
        let owner = header.sender().unwrap().to_string();
        let reply = bus
            .call_method(
                Some(owner.as_str()),
                &application,
                Some(OBJECTS),
                "GetManagedObjects",
                &(),
            )
            .await?;
        let objects: ManagedObjects = reply.body().deserialize()?;
        let mut monitors = objects.into_iter().filter_map(|(path, interfaces)| {
            Some((
                path,
                interfaces.get("org.bluez.AdvertisementMonitor1")?.clone(),
            ))
        });
        let (monitor, properties) = monitors.next().expect("a monitor below the root");
        assert!(monitor.as_str().starts_with(application.as_str()));
        let kind = String::try_from(properties["Type"].clone()).unwrap();
        assert_eq!(kind, "or_patterns");
        let patterns: Vec<(u8, u8, Vec<u8>)> = properties["Patterns"].clone().try_into().unwrap();
        assert_eq!(patterns, [(0, 0xFF, vec![0x4C, 0x00])]);
        // Not set, so that every advert is reported.
        assert!(!properties.contains_key("RSSILowThreshold"));
        self.seen.apps.lock().unwrap().push(App { owner, monitor });
        Ok(())
    }

    #[zbus(property)]
    fn supported_monitor_types(&self) -> Vec<String> {
        self.types.clone()
    }
}

struct FakeDevice {
    data: HashMap<u16, Vec<u8>>,
    rssi: i16,
}

#[zbus::interface(name = "org.bluez.Device1")]
impl FakeDevice {
    #[zbus(property)]
    fn manufacturer_data(&self) -> HashMap<u16, Value<'_>> {
        let data = self.data.iter();
        data.map(|(company, data)| (*company, Value::from(data.clone())))
            .collect()
    }

    #[zbus(property, name = "RSSI")]
    fn rssi(&self) -> i16 {
        self.rssi
    }
}

/// A stand-in for bluetoothd. Dropping it is a crash.
struct FakeBlueZ {
    bus: Connection,
    seen: Arc<Seen>,
}

impl FakeBlueZ {
    async fn start(bus: &Bus) -> Self {
        Self::with(bus, Seen::default()).await
    }

    async fn with(bus: &Bus, seen: Seen) -> Self {
        let bus = Builder::address(bus.address.as_str())
            .unwrap()
            .serve_at("/", ObjectManager)
            .unwrap()
            .build()
            .await
            .unwrap();
        Self {
            bus,
            seen: Arc::new(seen),
        }
    }

    /// Takes the name, which the real one does once its adapters are there.
    async fn ready(self) -> Self {
        self.bus.request_name(BLUEZ).await.unwrap();
        self
    }

    async fn adapter(&self, path: &str, powered: bool) {
        let seen = self.seen.clone();
        let adapter = FakeAdapter { powered, seen };
        self.bus.object_server().at(path, adapter).await.unwrap();
    }

    /// Only with experimental interfaces on.
    async fn manager(&self, path: &str) {
        let manager = FakeManager {
            seen: self.seen.clone(),
            types: vec!["or_patterns".into()],
        };
        self.bus.object_server().at(path, manager).await.unwrap();
    }

    async fn unplug(&self, path: &str) {
        let server = self.bus.object_server();
        server.remove::<FakeManager, _>(path).await.unwrap();
        server.remove::<FakeAdapter, _>(path).await.unwrap();
    }

    async fn power(&self, path: &str, on: bool) {
        let server = self.bus.object_server();
        let adapter = server.interface::<_, FakeAdapter>(path).await.unwrap();
        adapter.get_mut().await.powered = on;
        let emitter: &SignalEmitter<'_> = adapter.signal_emitter();
        adapter.get().await.powered_changed(emitter).await.unwrap();
    }

    async fn device(&self, name: &str, company: u16, data: &[u8]) -> OwnedObjectPath {
        let path = OwnedObjectPath::try_from(format!("{HCI0}/{name}")).unwrap();
        let device = FakeDevice {
            data: HashMap::from([(company, data.to_vec())]),
            rssi: -60,
        };
        self.bus.object_server().at(&path, device).await.unwrap();
        path
    }

    async fn new_data(&self, path: &OwnedObjectPath, data: &[u8]) {
        let server = self.bus.object_server();
        let device = server.interface::<_, FakeDevice>(path).await.unwrap();
        device.get_mut().await.data = HashMap::from([(APPLE_COMPANY_ID, data.to_vec())]);
        let emitter = device.signal_emitter();
        let device = device.get().await;
        device.manufacturer_data_changed(emitter).await.unwrap();
    }

    /// Calls every registered monitor.
    async fn tell(&self, method: &str, device: Option<&OwnedObjectPath>) {
        let apps = self.seen.apps.lock().unwrap().clone();
        assert!(!apps.is_empty(), "somebody listens");
        for app in apps {
            let to = Some(app.owner.as_str());
            let interface = Some("org.bluez.AdvertisementMonitor1");
            let call = match device {
                Some(device) => {
                    let device = &(device);
                    self.bus
                        .call_method(to, &app.monitor, interface, method, device)
                        .await
                }
                None => {
                    self.bus
                        .call_method(to, &app.monitor, interface, method, &())
                        .await
                }
            };
            call.unwrap();
        }
    }

    /// `DeviceFound` for all of them at once. Waits for no answers, as BlueZ does not; a bus
    /// allows only 128 open ones.
    async fn tell_of_crowd(&self, devices: &[OwnedObjectPath]) {
        let apps = self.seen.apps.lock().unwrap().clone();
        assert!(!apps.is_empty(), "somebody listens");
        for app in apps {
            for device in devices {
                let call = Message::method_call(&app.monitor, "DeviceFound")
                    .and_then(|call| call.destination(app.owner.as_str()))
                    .and_then(|call| call.interface("org.bluez.AdvertisementMonitor1"))
                    .and_then(|call| call.with_flags(Flags::NoReplyExpected))
                    .and_then(|call| call.build(&(device)));
                self.bus.send(&call.unwrap()).await.unwrap();
            }
        }
    }

    async fn registered(&self, count: usize) {
        for _ in 0..500 {
            if self.seen.apps.lock().unwrap().len() == count {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("not {count} monitors: {:?}", self.seen.apps.lock().unwrap());
    }

    /// Whether the program that registered a monitor is still on the bus. BlueZ drops the
    /// monitor when it is not.
    async fn is_connected(&self, app: &App) -> bool {
        let bus = DBusProxy::new(&self.bus).await.unwrap();
        let name = BusName::try_from(app.owner.as_str()).unwrap();
        bus.name_has_owner(name).await.unwrap()
    }

    fn active_scans(&self) -> usize {
        self.seen.active_scans.load(Ordering::SeqCst)
    }
}

#[test]
fn a_strength_that_was_not_measured_does_not_count() {
    let strength = |rssi: i16| {
        let value = Value::from(rssi).try_to_owned().unwrap();
        rssi_in(&HashMap::from([("RSSI".to_owned(), value)]))
    };
    assert_eq!(strength(-60), Some(-60));
    assert_eq!(strength(127), None);
    assert_eq!(rssi_in(&HashMap::new()), None);
}

type States = watch::Receiver<Option<BluetoothState>>;

async fn becomes(states: &mut States, wanted: BluetoothState) {
    let found = states.wait_for(|state| *state == Some(wanted));
    let found = timeout(Duration::from_secs(5), found).await.map(drop);
    assert!(found.is_ok(), "not {wanted:?}: {:?}", states.borrow());
}

async fn next(events: &mut mpsc::Receiver<BleEvent>) -> Option<BleEvent> {
    let next = timeout(Duration::from_secs(5), events.recv()).await;
    next.expect("an event within five seconds")
}

fn target(address: [u8; 4], rssi: i16) -> Option<BleEvent> {
    let address = address.into();
    Some(BleEvent::Target { address, rssi })
}

#[tokio::test(flavor = "local")]
async fn the_radio_follows_power_adapters_and_restarts_of_bluez() {
    let bus = Bus::start().await;
    let (sink, mut states) = RadioSink::channel();
    let _lease = bus.source().watch_radio(sink);
    becomes(&mut states, BluetoothState::None).await;

    // BlueZ starts, with an adapter that is off.
    let bluez = FakeBlueZ::start(&bus).await;
    bluez.adapter(HCI0, false).await;
    bluez.manager(HCI0).await;
    let bluez = bluez.ready().await;
    becomes(&mut states, BluetoothState::Off).await;
    bluez.power(HCI0, true).await;
    becomes(&mut states, BluetoothState::On).await;
    bluez.power(HCI0, false).await;
    becomes(&mut states, BluetoothState::Off).await;

    // A dongle that is on comes and goes; so does the built-in one.
    bluez.adapter(HCI1, true).await;
    bluez.manager(HCI1).await;
    becomes(&mut states, BluetoothState::On).await;
    bluez.unplug(HCI1).await;
    becomes(&mut states, BluetoothState::Off).await;
    bluez.unplug(HCI0).await;
    becomes(&mut states, BluetoothState::None).await;

    // It crashes and is started again.
    bluez.adapter(HCI0, true).await;
    bluez.manager(HCI0).await;
    becomes(&mut states, BluetoothState::On).await;
    drop(bluez);
    becomes(&mut states, BluetoothState::None).await;
    let bluez = FakeBlueZ::start(&bus).await;
    bluez.adapter(HCI0, true).await;
    bluez.manager(HCI0).await;
    let _bluez = bluez.ready().await;
    becomes(&mut states, BluetoothState::On).await;
}

/// The usual system: experimental interfaces are off. Switched off or not, Bluetooth does not
/// help here, so it may not be called off.
#[tokio::test(flavor = "local")]
async fn without_the_monitor_manager_there_is_no_radio_and_no_active_scan() {
    let bus = Bus::start().await;
    let bluez = FakeBlueZ::start(&bus).await;
    bluez.adapter(HCI0, false).await;
    let bluez = bluez.ready().await;
    let (sink, mut states) = RadioSink::channel();
    let _lease = bus.source().watch_radio(sink);
    becomes(&mut states, BluetoothState::None).await;
    bluez.power(HCI0, true).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(*states.borrow(), Some(BluetoothState::None));

    let (sink, mut events) = BleSink::channel(8);
    let _scan = bus.source().scan(sink);
    assert_eq!(next(&mut events).await, Some(BleEvent::Unavailable));
    assert_eq!(next(&mut events).await, None, "the source let go");

    // A manager that knows no patterns is of no use either.
    let manager = FakeManager {
        seen: bluez.seen.clone(),
        types: Vec::new(),
    };
    let server = bluez.bus.object_server();
    server.at(HCI0, manager).await.unwrap();
    let (sink, mut events) = BleSink::channel(8);
    let _scan = bus.source().scan(sink);
    assert_eq!(next(&mut events).await, Some(BleEvent::Unavailable));
    assert_eq!(bluez.active_scans(), 0);
}

#[tokio::test(flavor = "local")]
async fn without_a_bus_nothing_is_available_and_the_source_lets_go() {
    let source = BlueZ::at("unix:path=/nonexistent/farscreen-test-bus");
    let (sink, mut states) = RadioSink::channel();
    let _radio = source.watch_radio(sink);
    becomes(&mut states, BluetoothState::None).await;
    let ended = timeout(Duration::from_secs(5), states.changed()).await;
    assert!(ended.unwrap().is_err(), "discovery asks again later");
    let (sink, mut events) = BleSink::channel(8);
    let _scan = source.scan(sink);
    assert_eq!(next(&mut events).await, Some(BleEvent::Unavailable));
}

#[tokio::test(flavor = "local")]
async fn a_scan_reports_every_advert_of_airplay_receivers_and_nothing_else() {
    let bus = Bus::start().await;
    let bluez = FakeBlueZ::start(&bus).await;
    bluez.adapter(HCI0, true).await;
    bluez.manager(HCI0).await;
    // Off: not asked to listen.
    bluez.adapter(HCI1, false).await;
    bluez.manager(HCI1).await;
    let tv = bluez.device("dev_01", APPLE_COMPANY_ID, TV).await;
    let phone = bluez.device("dev_02", APPLE_COMPANY_ID, PHONE).await;
    let other = bluez.device("dev_03", 0x0075, TV).await;
    let silent = bluez.device("dev_04", APPLE_COMPANY_ID, TV).await;
    let bluez = bluez.ready().await;
    let (sink, mut events) = BleSink::channel(64);
    let scan = bus.source().scan(sink);
    bluez.registered(1).await;
    bluez.tell("Activate", None).await;

    for device in [&phone, &other, &tv] {
        bluez.tell("DeviceFound", Some(device)).await;
    }
    assert_eq!(next(&mut events).await, target(TV_ADDRESS.octets(), -60));
    // Every further advert counts, without new data.
    bluez.tell("DeviceFound", Some(&tv)).await;
    assert_eq!(next(&mut events).await, target(TV_ADDRESS.octets(), -60));

    // The TV got another address.
    let mut moved = TV.to_vec();
    moved[7] = 229;
    bluez.new_data(&tv, &moved).await;
    assert_eq!(next(&mut events).await, target([192, 168, 40, 229], -60));
    bluez.tell("DeviceFound", Some(&tv)).await;
    assert_eq!(next(&mut events).await, target([192, 168, 40, 229], -60));

    // A device that BlueZ knows from elsewhere and did not report is not looked at.
    bluez.new_data(&silent, &moved).await;
    // One that is gone before it is read, and one that was lost and comes back.
    let gone = OwnedObjectPath::try_from(format!("{HCI0}/dev_99")).unwrap();
    bluez.tell("DeviceFound", Some(&gone)).await;
    bluez.tell("DeviceLost", Some(&tv)).await;
    bluez.tell("DeviceFound", Some(&tv)).await;
    assert_eq!(next(&mut events).await, target([192, 168, 40, 229], -60));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(events.is_empty());

    // The lease frees the scanner: the connection closes, and BlueZ drops the monitor.
    let app = bluez.seen.apps.lock().unwrap()[0].clone();
    assert!(bluez.is_connected(&app).await);
    drop(scan);
    for _ in 0..200 {
        if !bluez.is_connected(&app).await {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!bluez.is_connected(&app).await);
    assert_eq!(next(&mut events).await, None, "and says nothing more");
    assert_eq!(bluez.active_scans(), 0);
}

/// More devices than may be read at once, all at the same time.
#[tokio::test(flavor = "local")]
async fn a_crowd_of_devices_does_not_stall_a_scan() {
    let bus = Bus::start().await;
    let bluez = FakeBlueZ::start(&bus).await;
    bluez.adapter(HCI0, true).await;
    bluez.manager(HCI0).await;
    let mut crowd = Vec::new();
    for n in 0..200_u8 {
        let mut data = TV.to_vec();
        data[7] = n;
        let name = format!("dev_{n}");
        crowd.push(bluez.device(&name, APPLE_COMPANY_ID, &data).await);
    }
    let bluez = bluez.ready().await;
    let (sink, mut events) = BleSink::channel(4096);
    let _scan = bus.source().scan(sink);
    bluez.registered(1).await;
    let mut heard = std::collections::HashSet::new();
    for _ in 0..250 {
        bluez.tell_of_crowd(&crowd).await;
        while let Ok(event) = events.try_recv() {
            let BleEvent::Target { address, .. } = event else {
                panic!("the scan ended");
            };
            heard.insert(address);
        }
        if heard.len() == crowd.len() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("only {} of {}", heard.len(), crowd.len());
}

#[tokio::test(flavor = "local")]
async fn a_scan_ends_when_bluez_refuses_releases_or_goes_away() {
    let bus = Bus::start().await;
    let refusing = Seen {
        refuse: true,
        ..Seen::default()
    };
    let bluez = FakeBlueZ::with(&bus, refusing).await;
    bluez.adapter(HCI0, true).await;
    bluez.manager(HCI0).await;
    let bluez = bluez.ready().await;
    // The radio counts as on, so nobody is told that it is off.
    let (sink, mut states) = RadioSink::channel();
    let _radio = bus.source().watch_radio(sink);
    becomes(&mut states, BluetoothState::On).await;
    let (sink, mut events) = BleSink::channel(8);
    let _scan = bus.source().scan(sink);
    assert_eq!(next(&mut events).await, Some(BleEvent::Unavailable));
    assert_eq!(bluez.active_scans(), 0);
    drop(bluez);
    becomes(&mut states, BluetoothState::None).await;

    // Two adapters: the scan goes on until the second monitor is released too.
    let bluez = FakeBlueZ::start(&bus).await;
    for path in [HCI0, HCI1] {
        bluez.adapter(path, true).await;
        bluez.manager(path).await;
    }
    let tv = bluez.device("dev_01", APPLE_COMPANY_ID, TV).await;
    let bluez = bluez.ready().await;
    let (sink, mut events) = BleSink::channel(8);
    let _scan = bus.source().scan(sink);
    bluez.registered(2).await;
    let both = bluez.seen.apps.lock().unwrap().clone();
    assert_ne!(both[0].monitor, both[1].monitor);
    *bluez.seen.apps.lock().unwrap() = vec![both[0].clone()];
    bluez.tell("Release", None).await;
    *bluez.seen.apps.lock().unwrap() = vec![both[1].clone()];
    bluez.tell("DeviceFound", Some(&tv)).await;
    assert_eq!(next(&mut events).await, target(TV_ADDRESS.octets(), -60));
    bluez.tell("Release", None).await;
    assert_eq!(next(&mut events).await, Some(BleEvent::Unavailable));

    // A crash in the middle of a scan.
    bluez.seen.apps.lock().unwrap().clear();
    let (sink, mut events) = BleSink::channel(8);
    let _scan = bus.source().scan(sink);
    bluez.registered(2).await;
    drop(bluez);
    assert_eq!(next(&mut events).await, Some(BleEvent::Unavailable));
}
