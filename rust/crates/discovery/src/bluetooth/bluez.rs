//! The Bluetooth source of Linux: BlueZ over D-Bus, as a passive advertisement monitor, and the
//! state of its adapters.
//!
//! BlueZ gets a pattern through `org.bluez.AdvertisementMonitorManager1` and then listens
//! passively. An active scan (`StartDiscovery`) is never asked for. BlueZ offers the
//! manager only while its experimental interfaces are on, which most systems leave off; an
//! adapter without it counts as no radio, so nobody is told that Bluetooth is off when switching
//! it on would not help.
//!
//! The calls run on threads of their own, so the core thread neither waits for BlueZ nor handles
//! the messages of a busy place. Each thread has its own connection. It ends with the lease, and
//! BlueZ then drops the monitor.

use super::{APPLE_COMPANY_ID, BleEvent, BleSink, BluetoothSource, RadioSink, airplay_target};
use farscreen_core::Lease;
use farscreen_model::BluetoothState;
use futures_util::future::{Fuse, FusedFuture};
use futures_util::stream::{FuturesUnordered, SelectAll, select_all};
use futures_util::{FutureExt, StreamExt};
use std::collections::HashMap;
use std::io;
use std::net::Ipv4Addr;
use std::pin::pin;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use zbus::connection::Builder;
use zbus::fdo::{DBusProxy, ManagedObjects, ObjectManager};
use zbus::message::Type;
use zbus::names::{BusName, OwnedUniqueName};
use zbus::zvariant::{OwnedObjectPath, OwnedValue};
use zbus::{Connection, MatchRule, Message, MessageStream};

#[cfg(test)]
mod tests;

const BLUEZ: &str = "org.bluez";
const ADAPTER: &str = "org.bluez.Adapter1";
const DEVICE: &str = "org.bluez.Device1";
const MANAGER: &str = "org.bluez.AdvertisementMonitorManager1";
const BUS: &str = "org.freedesktop.DBus";
const OBJECTS: &str = "org.freedesktop.DBus.ObjectManager";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";

const MANUFACTURER_DATA: &str = "ManufacturerData";
/// The type of a monitor that matches when one of its patterns does.
const OR_PATTERNS: &str = "or_patterns";
/// "Manufacturer specific data" among the parts of an advert.
const AD_MANUFACTURER: u8 = 0xFF;

/// For connecting, and for each call.
const LIMIT: Duration = Duration::from_secs(5);
/// Messages of one kind that may wait. A connection whose queue is full stops reading.
const QUEUE: usize = 256;
/// Devices looked at in one scan window. Beyond that, new ones wait for the next window.
const MAX_DEVICES: usize = 1024;
/// Devices read at once: the system bus allows 128 open calls. The next advert of a device asks
/// again.
const MAX_READS: usize = 32;
/// Sent when BlueZ does not say how strong an advert was.
const WEAKEST: i16 = -127;
/// What a controller reports when it does not know the strength. BlueZ passes it on.
const NOT_MEASURED: i16 = 127;

/// Bluetooth LE through BlueZ. Holds nothing: a connection to the bus exists only while a scan
/// runs or the radio is watched.
#[derive(Debug, Clone, Default)]
pub struct BlueZ {
    /// `None`: the system bus.
    address: Option<String>,
}

impl BlueZ {
    /// BlueZ on the system bus.
    pub fn new() -> Self {
        Self::default()
    }

    /// BlueZ on another bus, such as `unix:path=/tmp/test/bus`. For tests, which must not touch
    /// the real one.
    pub fn at(address: impl Into<String>) -> Self {
        Self {
            address: Some(address.into()),
        }
    }

    async fn connect(&self) -> zbus::Result<Connection> {
        let builder = match &self.address {
            Some(address) => Builder::address(address.as_str())?,
            None => Builder::system()?,
        };
        let connecting = builder.method_timeout(LIMIT).build();
        match tokio::time::timeout(LIMIT, connecting).await {
            Ok(connected) => connected,
            Err(_) => Err(io::Error::from(io::ErrorKind::TimedOut).into()),
        }
    }
}

impl BluetoothSource for BlueZ {
    fn watch_radio(&self, sink: RadioSink) -> Lease {
        let (source, fallback) = (self.clone(), sink.clone());
        let work = move || async move {
            let Err(error) = watch_radio(&source, &sink).await;
            tracing::debug!("bluetooth: cannot read the radio: {error}");
            // Nothing could be heard without BlueZ either.
            sink.send(BluetoothState::None);
        };
        on_thread("farscreen-radio", work).unwrap_or_else(|error| {
            tracing::debug!("bluetooth: no thread for the radio: {error}");
            fallback.send(BluetoothState::None);
            Lease::none()
        })
    }

    fn scan(&self, sink: BleSink) -> Lease {
        let (source, fallback) = (self.clone(), sink.clone());
        let work = move || async move {
            match listen(&source, &sink).await {
                Ok(why) => tracing::debug!("bluetooth: not listening: {why}"),
                Err(error) => tracing::debug!("bluetooth: not listening: {error}"),
            }
            sink.send(BleEvent::Unavailable);
        };
        on_thread("farscreen-bluetooth", work).unwrap_or_else(|error| {
            tracing::debug!("bluetooth: no thread for a scan: {error}");
            fallback.send(BleEvent::Unavailable);
            Lease::none()
        })
    }
}

/// Runs `work` on a thread of its own until it ends or the returned lease is dropped.
fn on_thread<F: Future<Output = ()>>(
    name: &str,
    work: impl FnOnce() -> F + Send + 'static,
) -> io::Result<Lease> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (stop, stopped) = oneshot::channel::<()>();
    std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(move || {
            runtime.block_on(async move {
                tokio::select! {
                    biased;
                    _ = stopped => {}
                    () = work() => {}
                }
            });
            // Ends the tasks of the connection too, which closes it.
            drop(runtime);
        })?;
    // Dropping the sender wakes the thread.
    Ok(Lease::new(move || drop(stop)))
}

// ---- adapters ------------------------------------------------------------------------------------------

/// A Bluetooth radio, as BlueZ shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Adapter {
    path: OwnedObjectPath,
    powered: bool,
    /// It can listen passively for a pattern.
    monitors: bool,
}

/// The program that is BlueZ now. Asking the bus for it does not start BlueZ, and calls to this
/// name fail when it ends instead of starting it again.
async fn owner(bus: &Connection) -> zbus::Result<Option<OwnedUniqueName>> {
    let proxy = DBusProxy::new(bus).await?;
    match proxy.get_name_owner(BusName::try_from(BLUEZ)?).await {
        Ok(owner) => Ok(Some(owner)),
        Err(zbus::fdo::Error::NameHasNoOwner(_)) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

async fn adapters(bus: &Connection, bluez: &OwnedUniqueName) -> zbus::Result<Vec<Adapter>> {
    let call = bus.call_method(Some(bluez), "/", Some(OBJECTS), "GetManagedObjects", &());
    let objects: ManagedObjects = call.await?.body().deserialize()?;
    let mut found: Vec<Adapter> = objects
        .into_iter()
        .filter_map(|(path, interfaces)| {
            let adapter = interfaces.get(ADAPTER)?;
            let types = interfaces.get(MANAGER).map(|manager| {
                let types = manager.get("SupportedMonitorTypes");
                types.and_then(|t| Vec::<String>::try_from(t.clone()).ok())
            });
            Some(Adapter {
                powered: adapter
                    .get("Powered")
                    .is_some_and(|on| bool::try_from(on) == Ok(true)),
                monitors: types
                    .is_some_and(|t| t.is_some_and(|t| t.iter().any(|t| t == OR_PATTERNS))),
                path,
            })
        })
        .collect();
    found.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(found)
}

/// Only adapters that can listen count. With several, one that is on is enough.
fn state_of(adapters: &[Adapter]) -> BluetoothState {
    let mut usable = adapters.iter().filter(|a| a.monitors).peekable();
    if usable.peek().is_none() {
        BluetoothState::None
    } else if usable.any(|a| a.powered) {
        BluetoothState::On
    } else {
        BluetoothState::Off
    }
}

async fn read_state(bus: &Connection) -> zbus::Result<BluetoothState> {
    let Some(bluez) = owner(bus).await? else {
        return Ok(BluetoothState::None);
    };
    Ok(state_of(&adapters(bus, &bluez).await?))
}

/// The signals of one name, with the first argument given.
async fn signals(
    bus: &Connection,
    sender: &str,
    interface: &str,
    member: &str,
    first: Option<&str>,
) -> zbus::Result<MessageStream> {
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .sender(sender)?
        .interface(interface)?
        .member(member)?;
    let rule = match first {
        Some(first) => rule.arg(0, first)?,
        None => rule,
    };
    MessageStream::for_match_rule(rule.build(), bus, Some(QUEUE)).await
}

/// BlueZ started or ended.
async fn owner_changes(bus: &Connection) -> zbus::Result<MessageStream> {
    signals(bus, BUS, BUS, "NameOwnerChanged", Some(BLUEZ)).await
}

type Changed = (String, HashMap<String, OwnedValue>, Vec<String>);

/// Whether a signal may have changed what [`state_of`] says. Devices come and go all the time and
/// do not count.
fn concerns_radio(message: &Message) -> bool {
    let ours = |name: &str| name == ADAPTER || name == MANAGER;
    let header = message.header();
    let body = message.body();
    match header.member().map(|m| m.as_str()) {
        Some("NameOwnerChanged") => true,
        Some("PropertiesChanged") => {
            body.deserialize::<Changed>()
                .is_ok_and(|(_, changed, gone)| {
                    changed.contains_key("Powered") || gone.iter().any(|name| name == "Powered")
                })
        }
        Some("InterfacesAdded") => body
            .deserialize::<(
                OwnedObjectPath,
                HashMap<String, HashMap<String, OwnedValue>>,
            )>()
            .is_ok_and(|(_, added)| added.keys().any(|name| ours(name))),
        Some("InterfacesRemoved") => body
            .deserialize::<(OwnedObjectPath, Vec<String>)>()
            .is_ok_and(|(_, removed)| removed.iter().any(|name| ours(name))),
        _ => false,
    }
}

fn disconnected() -> zbus::Error {
    io::Error::new(
        io::ErrorKind::ConnectionAborted,
        "the bus closed the connection",
    )
    .into()
}

/// Reports the state now and on every change. Ends only when it cannot be read.
async fn watch_radio(source: &BlueZ, sink: &RadioSink) -> zbus::Result<std::convert::Infallible> {
    let bus = source.connect().await?;
    // Before the first look, so that no change is missed.
    let mut changes: SelectAll<MessageStream> = select_all([
        owner_changes(&bus).await?,
        signals(&bus, BLUEZ, PROPERTIES, "PropertiesChanged", Some(ADAPTER)).await?,
        signals(&bus, BLUEZ, OBJECTS, "InterfacesAdded", None).await?,
        signals(&bus, BLUEZ, OBJECTS, "InterfacesRemoved", None).await?,
    ]);
    let mut reading = pin!(read_state(&bus).fuse());
    loop {
        tokio::select! {
            // Signals first: a change makes a look that is under way pointless.
            biased;
            change = changes.next() => {
                let change = change.ok_or_else(disconnected)??;
                if concerns_radio(&change) {
                    reading.set(read_state(&bus).fuse());
                }
            }
            state = &mut reading, if !Fuse::is_terminated(&reading) => sink.send(state?),
        }
    }
}

// ---- scanning ------------------------------------------------------------------------------------------

/// What BlueZ calls on our monitor.
#[derive(Debug)]
enum Told {
    /// An advert with our pattern came from this device.
    Found(OwnedObjectPath),
    Lost(OwnedObjectPath),
    /// The monitor does not run, or no longer.
    Released,
}

/// The object that BlueZ reads the pattern from and reports to. It reports every advert, because
/// no signal strengths are given. Never blocks: what does not fit is dropped, and the next advert
/// comes soon.
struct Monitor(mpsc::Sender<Told>);

#[zbus::interface(name = "org.bluez.AdvertisementMonitor1")]
impl Monitor {
    fn release(&self) {
        // May not get lost among adverts: a scan that ended would go on in silence.
        let (tell, told) = (self.0.clone(), Told::Released);
        tokio::spawn(async move { tell.send(told).await });
    }

    fn activate(&self) {}

    fn device_found(&self, device: OwnedObjectPath) {
        let _ = self.0.try_send(Told::Found(device));
    }

    fn device_lost(&self, device: OwnedObjectPath) {
        let _ = self.0.try_send(Told::Lost(device));
    }

    #[zbus(property, name = "Type")]
    fn kind(&self) -> &str {
        OR_PATTERNS
    }

    /// Start in the part, type of the part, content.
    #[zbus(property)]
    fn patterns(&self) -> Vec<(u8, u8, Vec<u8>)> {
        vec![(0, AD_MANUFACTURER, APPLE_COMPANY_ID.to_le_bytes().to_vec())]
    }
}

/// What is known about a device in this scan. The data of other devices (people's phones and
/// watches) is not kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Device {
    /// Its data is on the way.
    Asked,
    /// Announces no AirPlay target.
    Other,
    Target {
        address: Ipv4Addr,
        rssi: i16,
    },
}

/// The AirPlay target in the `ManufacturerData` of a device, a table of company and bytes.
fn target_in(properties: &HashMap<String, OwnedValue>) -> Option<Ipv4Addr> {
    let table = properties.get(MANUFACTURER_DATA)?.clone();
    let table = HashMap::<u16, OwnedValue>::try_from(table).ok()?;
    let data = Vec::<u8>::try_from(table.get(&APPLE_COMPANY_ID)?.clone()).ok()?;
    airplay_target(&data).map(|target| target.address)
}

fn rssi_in(properties: &HashMap<String, OwnedValue>) -> Option<i16> {
    let rssi = i16::try_from(properties.get("RSSI")?).ok()?;
    (rssi != NOT_MEASURED).then_some(rssi)
}

/// The devices of one scan.
struct Devices<'a> {
    known: HashMap<OwnedObjectPath, Device>,
    sink: &'a BleSink,
}

impl Devices<'_> {
    /// An advert came. True when the device has to be read first.
    fn found(&mut self, path: &OwnedObjectPath, may_read: bool) -> bool {
        match self.known.get(path) {
            Some(Device::Target { address, rssi }) => {
                let (address, rssi) = (*address, *rssi);
                self.sink.send(BleEvent::Target { address, rssi });
                false
            }
            Some(Device::Asked | Device::Other) => false,
            None if may_read && self.known.len() < MAX_DEVICES => {
                self.known.insert(path.clone(), Device::Asked);
                true
            }
            None => false,
        }
    }

    /// The answer for a device that was read. `None`: it could not be read, so the next advert
    /// asks again.
    fn read(&mut self, path: OwnedObjectPath, properties: Option<HashMap<String, OwnedValue>>) {
        // A change that came meanwhile is newer.
        if self.known.get(&path) != Some(&Device::Asked) {
            return;
        }
        match properties {
            Some(properties) => self.set(path, &properties, WEAKEST),
            None => drop(self.known.remove(&path)),
        }
    }

    /// Properties of a device changed. Devices that BlueZ did not report to us are left alone.
    fn changed(&mut self, path: OwnedObjectPath, (_, changed, gone): &Changed) {
        let Some(device) = self.known.get_mut(&path) else {
            return;
        };
        let before = match device {
            Device::Target { rssi, .. } => {
                *rssi = rssi_in(changed).unwrap_or(*rssi);
                *rssi
            }
            _ => WEAKEST,
        };
        if changed.contains_key(MANUFACTURER_DATA) {
            // A new advert, with a new address perhaps.
            self.set(path, changed, before);
        } else if gone.iter().any(|name| name == MANUFACTURER_DATA) {
            *device = Device::Other;
        }
    }

    fn set(&mut self, path: OwnedObjectPath, data: &HashMap<String, OwnedValue>, rssi: i16) {
        let rssi = rssi_in(data).unwrap_or(rssi);
        let device = match target_in(data) {
            Some(address) => {
                self.sink.send(BleEvent::Target { address, rssi });
                Device::Target { address, rssi }
            }
            None => Device::Other,
        };
        self.known.insert(path, device);
    }
}

async fn read_device(
    bus: &Connection,
    bluez: &OwnedUniqueName,
    path: OwnedObjectPath,
) -> (OwnedObjectPath, Option<HashMap<String, OwnedValue>>) {
    let call = bus.call_method(Some(bluez), &path, Some(PROPERTIES), "GetAll", &(DEVICE));
    let properties = match call.await {
        Ok(reply) => reply.body().deserialize().ok(),
        // It went away again, which devices do all the time.
        Err(_) => None,
    };
    (path, properties)
}

/// Shows BlueZ a monitor for this adapter and has it registered.
async fn register(
    bus: &Connection,
    bluez: &OwnedUniqueName,
    adapter: &Adapter,
    index: usize,
    tell: mpsc::Sender<Told>,
) -> zbus::Result<()> {
    // BlueZ looks for monitors below a root of ours, which it asks for all its objects.
    let root = OwnedObjectPath::try_from(format!("/app/farscreen/adverts{index}"))?;
    let server = bus.object_server();
    server.at(&root, ObjectManager).await?;
    let monitor = OwnedObjectPath::try_from(format!("{root}/monitor"))?;
    server.at(monitor, Monitor(tell)).await?;
    let path = &adapter.path;
    bus.call_method(Some(bluez), path, Some(MANAGER), "RegisterMonitor", &(root))
        .await?;
    Ok(())
}

/// A passive scan. Ends only when it cannot run, and says why.
async fn listen(source: &BlueZ, sink: &BleSink) -> zbus::Result<&'static str> {
    let bus = source.connect().await?;
    let mut owners = owner_changes(&bus).await?;
    let Some(bluez) = owner(&bus).await? else {
        return Ok("BlueZ does not run");
    };
    let (tell, mut told) = mpsc::channel(QUEUE);
    let mut running = 0_usize;
    let adapters = adapters(&bus, &bluez).await?;
    let usable = adapters.iter().filter(|a| a.monitors && a.powered);
    for (index, adapter) in usable.enumerate() {
        match register(&bus, &bluez, adapter, index, tell.clone()).await {
            Ok(()) => running += 1,
            Err(error) => {
                let path = &adapter.path;
                tracing::debug!("bluetooth: {path} takes no advertisement monitor: {error}");
            }
        }
    }
    if running == 0 {
        return Ok("no adapter that is on takes an advertisement monitor");
    }
    // Before the first device is read, so that no change is missed.
    let mut changes = signals(&bus, BLUEZ, PROPERTIES, "PropertiesChanged", Some(DEVICE)).await?;
    let mut devices = Devices {
        known: HashMap::new(),
        sink,
    };
    let mut reads = FuturesUnordered::new();
    loop {
        tokio::select! {
            Some(told) = told.recv() => match told {
                Told::Found(path) => {
                    if devices.found(&path, reads.len() < MAX_READS) {
                        reads.push(read_device(&bus, &bluez, path));
                    }
                }
                Told::Lost(path) => drop(devices.known.remove(&path)),
                Told::Released => {
                    running = running.saturating_sub(1);
                    if running == 0 {
                        return Ok("BlueZ ended the advertisement monitor");
                    }
                }
            },
            change = changes.next() => {
                let change = change.ok_or_else(disconnected)??;
                let path = change.header().path().map(|p| p.to_owned().into());
                if let (Some(path), Ok(changed)) = (path, change.body().deserialize()) {
                    devices.changed(path, &changed);
                }
            }
            Some((path, properties)) = reads.next(), if !reads.is_empty() => {
                devices.read(path, properties);
            }
            // Ended or started anew: either way it no longer knows our monitor.
            _ = owners.next() => return Ok("BlueZ ended"),
        }
    }
}
