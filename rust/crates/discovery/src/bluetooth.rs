//! Listen-only Bluetooth LE: AirPlay receivers announce their IPv4 address there, also on routed
//! networks where mDNS does not reach.
//!
//! Every Apple TV and Mac that receives AirPlay sends Apple manufacturer data (company 0x004C),
//! a run of type, length and body. Type 0x09 is "AirPlay target": flags, a configuration seed and
//! the address. Anyone nearby can announce any address, so what is heard is only a hint: it is
//! checked with the AirPlay driver's read-only probe, and only private addresses qualify.

use farscreen_core::{LanAddress, Lease, ReceiverDraft};
use farscreen_model::{BluetoothState, ReceiverFamily};
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

#[cfg(target_os = "linux")]
mod bluez;
#[cfg(test)]
pub(crate) mod fake;
#[cfg(windows)]
mod winrt;
#[cfg(target_os = "linux")]
pub use bluez::BlueZ;
#[cfg(windows)]
pub use winrt::WindowsBluetooth;

/// Apple's company id in Bluetooth manufacturer data.
pub const APPLE_COMPANY_ID: u16 = 0x004C;
/// The type of an "AirPlay target" announcement in Apple's manufacturer data.
const AIRPLAY_TARGET: u8 = 0x09;

/// What an AirPlay receiver announces about itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AirplayTarget {
    /// Where its AirPlay service listens.
    pub address: Ipv4Addr,
    /// Observed: 0x03 for Apple TVs, 0x13 for Macs.
    pub flags: u8,
}

/// Finds the AirPlay target in Apple's manufacturer data (the bytes after the company id).
/// `None` for every other announcement and for truncated or malformed data.
pub fn airplay_target(data: &[u8]) -> Option<AirplayTarget> {
    let mut rest = data;
    while let [kind, length, tail @ ..] = rest {
        // A length beyond the end means the data is cut off or garbage: trust none of it.
        let body = tail.get(..usize::from(*length))?;
        if *kind == AIRPLAY_TARGET {
            let [flags, _seed, a, b, c, d, ..] = *body else {
                return None;
            };
            let address = Ipv4Addr::new(a, b, c, d);
            return Some(AirplayTarget { address, flags });
        }
        rest = &tail[body.len()..];
    }
    None
}

/// Whether an address heard over Bluetooth may be probed. Only private unicast addresses of other
/// machines (10/8, 172.16/12, 192.168/16): never loopback, link-local, multicast, broadcast,
/// unspecified, shared (CGNAT) or public addresses, never this computer's own addresses, and
/// never the network or broadcast address of one of its networks. On other networks the prefix
/// is unknown, so addresses ending in .0 or .255 are refused there: in the usual /24 they are
/// not hosts.
pub fn may_probe(address: Ipv4Addr, own: &[LanAddress]) -> bool {
    if !address.is_private() {
        return false;
    }
    let theirs = u32::from(address);
    let mut on_own_network = false;
    for lan in own {
        let mask = u32::MAX
            .checked_shl(32 - u32::from(lan.prefix.min(32)))
            .unwrap_or(0);
        if lan.address == address {
            return false;
        }
        if mask == 0 || u32::from(lan.address) & mask != theirs & mask {
            continue;
        }
        // A /31 or /32 has no network or broadcast address.
        let edge = mask < u32::MAX - 1 && (theirs & !mask == 0 || theirs | mask == u32::MAX);
        if edge {
            return false;
        }
        on_own_network = true;
    }
    let last = address.octets()[3];
    on_own_network || (last != 0 && last != 255)
}

/// What a scan reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BleEvent {
    /// An AirPlay receiver announced its address. `rssi`: signal strength in dBm.
    Target { address: Ipv4Addr, rssi: i16 },
    /// The scan cannot run: Bluetooth is off, missing or busy. It has ended.
    Unavailable,
}

/// Where a scan reports. Works from any thread and never blocks: what does not fit is dropped.
#[derive(Debug, Clone)]
pub struct BleSink(mpsc::Sender<BleEvent>);

impl BleSink {
    /// A sink and its receiving end, holding at most `capacity` events.
    pub fn channel(capacity: usize) -> (Self, mpsc::Receiver<BleEvent>) {
        let (sender, receiver) = mpsc::channel(capacity.max(1));
        (Self(sender), receiver)
    }

    /// False when the event was dropped: the queue is full or nobody listens any more.
    pub fn send(&self, event: BleEvent) -> bool {
        self.0.try_send(event).is_ok()
    }

    /// Passes on an AirPlay target found in one piece of manufacturer data, and nothing else:
    /// other announcements belong to people's phones and watches and are not kept.
    pub fn manufacturer_data(&self, company: u16, data: &[u8], rssi: i16) -> bool {
        if company != APPLE_COMPANY_ID {
            return false;
        }
        match airplay_target(data) {
            Some(target) => self.send(BleEvent::Target {
                address: target.address,
                rssi,
            }),
            None => false,
        }
    }

    /// Whether the receiving end is gone.
    pub fn is_closed(&self) -> bool {
        self.0.is_closed()
    }
}

/// Where the radio's state goes. Works from any thread and never blocks; keeps the newest only.
#[derive(Debug, Clone)]
pub struct RadioSink(Arc<watch::Sender<Option<BluetoothState>>>);

impl RadioSink {
    /// A sink and its receiving end, which starts without a state.
    pub fn channel() -> (Self, watch::Receiver<Option<BluetoothState>>) {
        let (sender, receiver) = watch::channel(None);
        (Self(Arc::new(sender)), receiver)
    }

    /// Reports the state; a repeat of the last one wakes nobody.
    pub fn send(&self, state: BluetoothState) {
        self.0.send_if_modified(|last| {
            let changed = *last != Some(state);
            *last = Some(state);
            changed
        });
    }

    /// Reports the state read when watching began, unless a change was reported meanwhile:
    /// that one is newer.
    pub fn send_initial(&self, state: BluetoothState) {
        self.0.send_if_modified(|last| {
            let first = last.is_none();
            if first {
                *last = Some(state);
            }
            first
        });
    }
}

/// Bluetooth LE as discovery uses it. Implementations only listen: they never send anything over
/// the air (no active scanning, no connections) and never change the radio.
pub trait BluetoothSource {
    /// Reports the radio's state now and on every change, until the lease is dropped. A radio
    /// whose state cannot be read is reported as on, so that scanning finds out. Without a
    /// radio, or when it cannot be read, the source reports that and lets go of the sink;
    /// discovery asks again every background interval.
    fn watch_radio(&self, sink: RadioSink) -> Lease;
    /// Listens for AirPlay targets until the lease is dropped, which also frees the scanner.
    /// When the scan cannot run it reports [`BleEvent::Unavailable`] and ends.
    fn scan(&self, sink: BleSink) -> Lease;
}

/// The Bluetooth source of the release profile: that of the system. Making it touches nothing.
pub fn default_source() -> Option<std::rc::Rc<dyn BluetoothSource>> {
    #[cfg(windows)]
    return Some(std::rc::Rc::new(WindowsBluetooth));
    #[cfg(target_os = "linux")]
    return Some(std::rc::Rc::new(BlueZ::new()));
}

// ---- what was heard, and the limits on probing ---------------------------------------------------------

/// Each address is probed at most this often, whether it answered or not.
pub(crate) const PROBE_GAP: Duration = Duration::from_secs(300);
/// Probes at once, so a flood of fake adverts cannot make Farscreen spray requests.
pub(crate) const MAX_PROBES: usize = 4;
/// Probes per scan window. Measured: 20 Apple TVs along one corridor.
pub(crate) const MAX_PROBES_PER_WINDOW: usize = 32;
/// Addresses kept at all. When the list is full, a new address takes the place of one where
/// nothing ever answered and that may be probed again anyway; without such a place it is ignored.
pub(crate) const MAX_ADDRESSES: usize = 128;
/// An address that stays silent this long is forgotten.
pub(crate) const FORGET_AFTER: Duration = Duration::from_secs(900);
/// A receiver announces itself about every 1.5 s; the registry needs to hear of it far less often.
pub(crate) const SEEN_EVERY: Duration = Duration::from_secs(5);
/// An address that another source already lists is looked at again this soon, so that Bluetooth
/// takes over within a window or two when mDNS loses the receiver.
pub(crate) const RECHECK_KNOWN: Duration = Duration::from_secs(60);

struct Heard {
    /// The last advert.
    at: Instant,
    /// Last time the owner was told it was seen.
    seen_at: Option<Instant>,
    /// Not probed again before then.
    probe_after: Instant,
    busy: bool,
    /// The window whose budget the last probe used.
    window: u64,
    /// The receiver at this address, from the last probe that answered.
    id: Option<String>,
    /// That probe's answer; `None` after a probe that found nothing.
    draft: Option<ReceiverDraft>,
}

/// What to do about an advert.
#[derive(Debug, PartialEq)]
pub(crate) enum Next {
    /// Probe the address.
    Probe,
    /// The receiver from the last probe is still there.
    Seen(ReceiverDraft),
    Nothing,
}

/// The addresses heard over Bluetooth, with the limits on probing them. Pure bookkeeping: the
/// owner task probes and changes the registry.
#[derive(Default)]
pub(crate) struct Targets {
    heard: HashMap<Ipv4Addr, Heard>,
    window_probes: usize,
    /// Counts windows, so that a skipped probe gives back only its own window's budget.
    window: u64,
}

impl Targets {
    /// A new scan window: its probes are counted afresh.
    pub(crate) fn new_window(&mut self) {
        self.window_probes = 0;
        self.window += 1;
    }

    /// An advert for an address that may be probed.
    pub(crate) fn heard(&mut self, address: Ipv4Addr, now: Instant) -> Next {
        let full = self.heard.len() >= MAX_ADDRESSES
            && !self.heard.contains_key(&address)
            && !self.make_room(now);
        let entry = match self.heard.entry(address) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(_) if full => return Next::Nothing,
            Entry::Vacant(entry) => entry.insert(Heard {
                at: now,
                seen_at: None,
                probe_after: now,
                busy: false,
                window: 0,
                id: None,
                draft: None,
            }),
        };
        entry.at = now;
        let due = !entry.busy && now >= entry.probe_after;
        if due && self.window_probes < MAX_PROBES_PER_WINDOW {
            self.window_probes += 1;
            entry.busy = true;
            entry.window = self.window;
            entry.probe_after = now + PROBE_GAP;
            return Next::Probe;
        }
        let recent = (entry.seen_at).is_some_and(|at| now.duration_since(at) < SEEN_EVERY);
        match &entry.draft {
            Some(draft) if !recent => {
                entry.seen_at = Some(now);
                Next::Seen(draft.clone())
            }
            _ => Next::Nothing,
        }
    }

    /// Forgets the longest silent address that never answered and is due for a probe anyway, so
    /// that nobody can fill the list for good and the gap of each address still holds. False
    /// when there is none: every address answered, is being probed or waits out its gap.
    fn make_room(&mut self, now: Instant) -> bool {
        let victim = (self.heard.iter())
            .filter(|(_, h)| !h.busy && h.id.is_none() && now >= h.probe_after)
            .min_by_key(|(_, h)| h.at)
            .map(|(address, _)| *address);
        victim.is_some_and(|address| self.heard.remove(&address).is_some())
    }

    /// A probe ended. Returns the AirPlay receiver it found, if any, and the id of the one that
    /// answered there before but no longer does: it is out of reach now, though still heard. Not
    /// when another address heard within `quiet` still answers for it.
    pub(crate) fn probed(
        &mut self,
        address: Ipv4Addr,
        drafts: Vec<ReceiverDraft>,
        now: Instant,
        quiet: Duration,
    ) -> (Option<ReceiverDraft>, Option<String>) {
        let Some(entry) = self.heard.get_mut(&address) else {
            return (None, None);
        };
        entry.busy = false;
        let found = (drafts.into_iter()).find(|d| d.family == ReceiverFamily::Airplay);
        let before = entry.draft.take().map(|d| d.id);
        if let Some(draft) = &found {
            entry.id = Some(draft.id.clone());
            entry.seen_at = Some(now);
        }
        entry.draft = found.clone();
        let lost = before.filter(|id| {
            found.as_ref().is_none_or(|d| d.id != *id) && !self.answers_elsewhere(id, now, quiet)
        });
        (found, lost)
    }

    /// Whether the last probe of `address` found the receiver `id`, and the address was heard
    /// within `quiet`.
    pub(crate) fn holds(&self, address: Ipv4Addr, id: &str, now: Instant, quiet: Duration) -> bool {
        self.heard
            .get(&address)
            .is_some_and(|h| Self::answers(h, id, now, quiet))
    }

    /// Whether any address heard within `quiet` answered as the receiver `id` at its last probe.
    fn answers_elsewhere(&self, id: &str, now: Instant, quiet: Duration) -> bool {
        (self.heard.values()).any(|h| Self::answers(h, id, now, quiet))
    }

    fn answers(heard: &Heard, id: &str, now: Instant, quiet: Duration) -> bool {
        let fresh = now.duration_since(heard.at) < quiet;
        fresh && heard.draft.as_ref().is_some_and(|d| d.id == id)
    }

    /// This computer joined other networks: what answered or not before says nothing now, so
    /// every address may be probed again at its next advert. Only a local change leads here, so
    /// adverts cannot trigger it; the cap of a window still holds.
    pub(crate) fn network_changed(&mut self, now: Instant) {
        for entry in self.heard.values_mut().filter(|h| !h.busy) {
            entry.probe_after = now;
        }
        self.new_window();
    }

    /// The probe was not needed: another source lists the receiver. Does not wait the whole gap,
    /// and gives the probe back to the window, so that a busy network cannot use it up.
    pub(crate) fn skipped(&mut self, address: Ipv4Addr, now: Instant) {
        if let Some(entry) = self.heard.get_mut(&address) {
            if entry.busy && entry.window == self.window {
                self.window_probes = self.window_probes.saturating_sub(1);
            }
            entry.busy = false;
            entry.probe_after = now + RECHECK_KNOWN;
            entry.draft = None;
        }
    }

    /// Ages the list. `stale` gets each receiver not heard for `quiet` and says whether to keep
    /// its address anyway (a session uses it); addresses silent for [`FORGET_AFTER`] go. A
    /// receiver that another address still answers for is not stale: it moved.
    pub(crate) fn age(
        &mut self,
        now: Instant,
        quiet: Duration,
        mut stale: impl FnMut(&str) -> bool,
    ) {
        let alive: HashSet<String> = (self.heard.values())
            .filter(|h| now.duration_since(h.at) < quiet)
            .filter_map(|h| h.draft.as_ref().map(|d| d.id.clone()))
            .collect();
        self.heard.retain(|_, h| {
            let silent = now.duration_since(h.at);
            if h.busy || silent < quiet {
                return true;
            }
            let id = h.id.as_deref().filter(|id| !alive.contains(*id));
            let keep = id.is_some_and(&mut stale);
            keep || silent < FORGET_AFTER
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use farscreen_core::testing::{lan_address, receiver_draft};

    /// How long a receiver may stay silent before it counts as gone: 3.5 intervals of 60 s.
    const QUIET: Duration = Duration::from_secs(210);

    #[test]
    fn airplay_targets_are_read_from_the_observed_layout_and_nothing_else() {
        // An Apple TV: flags 0x03, seed, 192.168.40.228.
        let apple_tv = [0x09, 0x06, 0x03, 0x1c, 192, 168, 40, 228];
        let target = airplay_target(&apple_tv).unwrap();
        assert_eq!(target.address, Ipv4Addr::new(192, 168, 40, 228));
        assert_eq!(target.flags, 0x03);
        // A Mac: another announcement first, then the target with flags 0x13 and a longer body.
        let mac = [
            0x10, 0x05, 0x01, 0x18, 0x44, 0x22, 0x11, //
            0x09, 0x08, 0x13, 0x02, 172, 16, 9, 30, 0xaa, 0xbb,
        ];
        let target = airplay_target(&mac).unwrap();
        assert_eq!(target.address, Ipv4Addr::new(172, 16, 9, 30));
        assert_eq!(target.flags, 0x13);
        // Empty runs before it are skipped.
        let padded = [0x00, 0x00, 0x01, 0x00, 0x09, 0x06, 0x03, 0x00, 10, 0, 0, 7];
        let address = airplay_target(&padded).map(|t| t.address);
        assert_eq!(address, Some(Ipv4Addr::new(10, 0, 0, 7)));
        let none: [&[u8]; 9] = [
            &[],
            &[0x09],
            // Cut off within the address.
            &[0x09, 0x06, 0x03, 0x1c, 192, 168],
            // Too short a body for an address.
            &[0x09, 0x05, 0x03, 0x1c, 192, 168, 40],
            // A length beyond the end hides the target behind it.
            &[0x10, 0xff, 0x01, 0x09, 0x06, 0x03, 0x1c, 192, 168, 40, 228],
            // Phones, watches, AirPods: nearby info, handoff, proximity pairing.
            &[0x10, 0x05, 0x01, 0x18, 0x44, 0x22, 0x11],
            &[
                0x0c, 0x0e, 0x00, 0xa7, 0x9e, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99,
                0x10, 0x11,
            ],
            &[0x07, 0x19, 0x01, 0x0e, 0x20],
            &[0xff; 40],
        ];
        for data in none {
            assert_eq!(airplay_target(data), None, "{data:?}");
        }
    }

    #[test]
    fn only_private_unicast_addresses_of_other_machines_may_be_probed() {
        let wifi = lan_address([172, 16, 30, 105], 20);
        let own = [wifi, lan_address([192, 168, 56, 1], 24)];
        for ok in [
            [192, 168, 40, 228],
            [10, 1, 2, 3],
            [172, 16, 0, 5],
            [172, 31, 255, 254],
            [172, 16, 20, 9],
        ] {
            assert!(may_probe(ok.into(), &own), "{ok:?}");
        }
        for bad in [
            [172, 32, 0, 1],
            [8, 8, 8, 8],
            [127, 0, 0, 1],
            [169, 254, 1, 1],
            [224, 0, 0, 251],
            [239, 255, 255, 250],
            [255, 255, 255, 255],
            [0, 0, 0, 0],
            [100, 64, 0, 1],
            [192, 168, 40, 0],
            [192, 168, 40, 255],
            // This computer, and the network and broadcast address of its /20.
            [172, 16, 30, 105],
            [192, 168, 56, 1],
            [172, 16, 16, 0],
            [172, 16, 31, 255],
        ] {
            assert!(!may_probe(bad.into(), &own), "{bad:?}");
        }
    }

    #[test]
    fn on_a_network_of_this_computer_its_prefix_says_which_addresses_are_hosts() {
        // A Wi-Fi with more than one /24: 172.16.8.0/21.
        let own = [lan_address([172, 16, 12, 40], 21)];
        for ok in [[172, 16, 9, 255], [172, 16, 10, 0], [172, 16, 8, 1]] {
            assert!(may_probe(ok.into(), &own), "{ok:?}");
        }
        // Its network and broadcast address; elsewhere the prefix is unknown, so /24 is assumed.
        for bad in [
            [172, 16, 8, 0],
            [172, 16, 15, 255],
            [192, 168, 40, 255],
            [10, 0, 1, 0],
        ] {
            assert!(!may_probe(bad.into(), &own), "{bad:?}");
        }
    }

    #[test]
    fn a_change_reported_while_watching_began_is_not_overwritten_by_the_first_read() {
        let (sink, states) = RadioSink::channel();
        sink.send_initial(BluetoothState::Off);
        assert_eq!(*states.borrow(), Some(BluetoothState::Off));
        // Read off, then switched on and reported before the first read was sent.
        let (sink, states) = RadioSink::channel();
        sink.send(BluetoothState::On);
        sink.send_initial(BluetoothState::Off);
        assert_eq!(*states.borrow(), Some(BluetoothState::On));
    }

    #[test]
    fn only_airplay_targets_leave_the_sink_and_it_never_blocks() {
        let (sink, mut events) = BleSink::channel(2);
        let target = [0x09, 0x06, 0x03, 0x1c, 192, 168, 40, 228];
        assert!(!sink.manufacturer_data(0x0006, &target, -60), "not Apple");
        assert!(!sink.manufacturer_data(APPLE_COMPANY_ID, &[0x10, 0x02, 1, 2], -60));
        assert!(sink.manufacturer_data(APPLE_COMPANY_ID, &target, -61));
        assert!(sink.manufacturer_data(APPLE_COMPANY_ID, &target, -62));
        assert!(
            !sink.manufacturer_data(APPLE_COMPANY_ID, &target, -63),
            "full"
        );
        let first = events.try_recv().unwrap();
        let address = Ipv4Addr::new(192, 168, 40, 228);
        assert_eq!(first, BleEvent::Target { address, rssi: -61 });
        drop(events);
        assert!(sink.is_closed());
        assert!(!sink.send(BleEvent::Unavailable));
    }

    #[test]
    fn each_address_is_probed_once_per_gap_and_a_window_has_a_cap() {
        let start = Instant::now();
        let mut targets = Targets::default();
        let address = Ipv4Addr::new(192, 168, 40, 228);
        assert_eq!(targets.heard(address, start), Next::Probe);
        assert_eq!(targets.heard(address, start), Next::Nothing, "busy");
        let draft = receiver_draft("airplay:atv", ReceiverFamily::Airplay);
        let (found, lost) = targets.probed(address, vec![draft.clone()], start, QUIET);
        assert_eq!(found.as_ref(), Some(&draft));
        assert_eq!(lost, None);
        assert_eq!(targets.heard(address, start), Next::Nothing, "just seen");
        let later = start + SEEN_EVERY;
        assert_eq!(targets.heard(address, later), Next::Seen(draft.clone()));
        assert_eq!(targets.heard(address, later), Next::Nothing);
        assert_eq!(targets.heard(address, start + PROBE_GAP), Next::Probe);
        let (found, lost) = targets.probed(address, Vec::new(), start + PROBE_GAP, QUIET);
        assert_eq!(
            (found, lost.as_deref()),
            (None, Some("airplay:atv")),
            "out of reach now"
        );
        let late = start + PROBE_GAP + SEEN_EVERY;
        assert_eq!(
            targets.heard(address, late),
            Next::Nothing,
            "no stale draft"
        );
        targets.network_changed(late);
        assert_eq!(
            targets.heard(address, late),
            Next::Probe,
            "another network: ask again"
        );
        // A probe that finds nothing waits just as long.
        let other = Ipv4Addr::new(192, 168, 40, 229);
        assert_eq!(targets.heard(other, start), Next::Probe);
        assert_eq!(
            targets.probed(other, Vec::new(), start, QUIET),
            (None, None)
        );
        assert_eq!(targets.heard(other, start + PROBE_GAP / 2), Next::Nothing);
        // A flood: a window allows a few dozen probes, and the list a hundred-odd addresses.
        let flood = |targets: &mut Targets, net: u8| {
            (1..=250u8)
                .map(|n| targets.heard(Ipv4Addr::new(10, net, 0, n), start))
                .filter(|next| *next == Next::Probe)
                .count()
        };
        targets.new_window();
        assert_eq!(flood(&mut targets, 9), MAX_PROBES_PER_WINDOW);
        assert_eq!(targets.heard.len(), MAX_ADDRESSES);
        targets.new_window();
        assert_eq!(
            flood(&mut targets, 8),
            MAX_PROBES_PER_WINDOW,
            "addresses never probed make room"
        );
        assert_eq!(targets.heard.len(), MAX_ADDRESSES);

        // Silent addresses are forgotten, unless a session uses their receiver.
        let mut targets = Targets::default();
        for (n, id) in [(1, "airplay:a"), (2, "airplay:b")] {
            let address = Ipv4Addr::new(10, 0, 0, n);
            targets.heard(address, start);
            let draft = receiver_draft(id, ReceiverFamily::Airplay);
            targets.probed(address, vec![draft], start, QUIET);
        }
        let quiet = Duration::from_secs(210);
        let mut stale = Vec::new();
        targets.age(start + quiet, quiet, |id| {
            stale.push(id.to_owned());
            id == "airplay:a"
        });
        stale.sort();
        assert_eq!(stale, ["airplay:a", "airplay:b"]);
        assert_eq!(targets.heard.len(), 2, "not forgotten yet");
        targets.age(start + FORGET_AFTER, quiet, |id| id == "airplay:a");
        let left: Vec<_> = targets.heard.keys().copied().collect();
        assert_eq!(left, [Ipv4Addr::new(10, 0, 0, 1)]);
    }

    #[test]
    fn a_full_list_makes_room_but_keeps_receivers_and_the_gap_of_each_address() {
        let start = Instant::now();
        let mut targets = Targets::default();
        let tv = Ipv4Addr::new(192, 168, 40, 228);
        targets.heard(tv, start);
        let draft = receiver_draft("airplay:atv", ReceiverFamily::Airplay);
        targets.probed(tv, vec![draft], start, QUIET);
        // Someone announces addresses where nothing answers, until the list is full.
        let fake = |n: u32| Ipv4Addr::from(u32::from(Ipv4Addr::new(10, 9, 0, 0)) + n);
        for n in 1..MAX_ADDRESSES as u32 {
            targets.new_window();
            assert_eq!(targets.heard(fake(n), start), Next::Probe);
            targets.probed(fake(n), Vec::new(), start, QUIET);
        }
        assert_eq!(targets.heard.len(), MAX_ADDRESSES);
        let newcomer = Ipv4Addr::new(192, 168, 40, 230);
        let half = start + PROBE_GAP / 2;
        targets.new_window();
        assert_eq!(
            targets.heard(newcomer, half),
            Next::Nothing,
            "each still within its gap"
        );
        assert_eq!(
            targets.heard(fake(1), half),
            Next::Nothing,
            "kept: no new probe"
        );
        // Once the gap is over, the longest silent of them gives way; a receiver never does.
        let later = start + PROBE_GAP;
        assert_eq!(targets.heard(newcomer, later), Next::Probe);
        assert_eq!(targets.heard.len(), MAX_ADDRESSES);
        assert!(targets.heard.contains_key(&tv), "it answered");
        assert!(targets.heard.contains_key(&fake(1)), "heard more recently");
        let fakes = (2..MAX_ADDRESSES as u32).filter(|n| targets.heard.contains_key(&fake(*n)));
        assert_eq!(
            fakes.count(),
            MAX_ADDRESSES - 3,
            "one of the silent ones went"
        );
    }

    #[test]
    fn a_skipped_probe_gives_its_own_window_the_probe_back() {
        let start = Instant::now();
        let mut targets = Targets::default();
        let address = |n: u8| Ipv4Addr::new(10, 0, 0, n);
        for n in 1..=MAX_PROBES_PER_WINDOW as u8 {
            assert_eq!(targets.heard(address(n), start), Next::Probe);
        }
        assert_eq!(targets.heard(address(100), start), Next::Nothing, "spent");
        targets.skipped(address(1), start);
        assert_eq!(
            targets.heard(address(100), start),
            Next::Probe,
            "given back"
        );
        // A probe of an earlier window gives nothing to this one.
        targets.new_window();
        for n in 101..=100 + MAX_PROBES_PER_WINDOW as u8 {
            assert_eq!(targets.heard(address(n), start), Next::Probe);
        }
        targets.skipped(address(2), start);
        assert_eq!(targets.heard(address(200), start), Next::Nothing);
    }

    #[test]
    fn a_receiver_heard_at_two_addresses_is_lost_or_stale_only_when_both_are() {
        let start = Instant::now();
        let mut targets = Targets::default();
        let (old, new) = (
            Ipv4Addr::new(192, 168, 40, 228),
            Ipv4Addr::new(192, 168, 40, 230),
        );
        let draft = receiver_draft("airplay:atv", ReceiverFamily::Airplay);
        for address in [old, new] {
            targets.heard(address, start);
            targets.probed(address, vec![draft.clone()], start, QUIET);
        }
        assert!(targets.holds(old, "airplay:atv", start, QUIET));
        assert!(!targets.holds(old, "airplay:other", start, QUIET));
        assert!(
            !targets.holds(old, "airplay:atv", start + QUIET, QUIET),
            "silent"
        );
        // The old address stops answering, the new one still does.
        let later = start + PROBE_GAP;
        targets.new_window();
        assert_eq!(targets.heard(old, later), Next::Probe);
        assert_eq!(targets.heard(new, later), Next::Probe);
        assert_eq!(targets.probed(old, Vec::new(), later, QUIET), (None, None));
        let (_, lost) = targets.probed(new, Vec::new(), later, QUIET);
        assert_eq!(lost.as_deref(), Some("airplay:atv"), "now neither answers");
        // Only the new address is heard: the old one goes quiet, but the receiver is not stale.
        let mut targets = Targets::default();
        for address in [old, new] {
            targets.heard(address, start);
            targets.probed(address, vec![draft.clone()], start, QUIET);
        }
        targets.heard(new, start + QUIET);
        let mut stale = Vec::new();
        targets.age(start + QUIET, QUIET, |id| {
            stale.push(id.to_owned());
            false
        });
        assert!(stale.is_empty(), "{stale:?}");
        targets.age(start + QUIET * 2, QUIET, |id| {
            stale.push(id.to_owned());
            false
        });
        stale.dedup();
        assert_eq!(stale, ["airplay:atv"], "both silent now");
    }
}
