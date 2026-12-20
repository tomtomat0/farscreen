//! Record cache and DNS-SD resolution, free of sockets and timers: feed it messages, call `tick`
//! about once a second, and it reports services that appeared, changed or vanished and what to ask
//! for next. Times are milliseconds on any clock that only goes forward.

use crate::dns::{DnsData, DnsMessage, DnsQuestion, kind, name_key, split_name};
use farscreen_core::MdnsService;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::net::IpAddr;

/// What the cache found out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CacheEvent {
    /// A service is complete, or changed.
    Up(MdnsService),
    /// A service that was reported is gone. `kind` as in [`MdnsService::kind`].
    Down { kind: String, name: String },
}

#[derive(Debug, Clone, Copy)]
struct Timed {
    expires: u64,
    received: u64,
    ttl_ms: u64,
    /// Refresh questions already sent for this record (at 80 % and 90 % of its life).
    refreshed: u8,
}

struct Srv {
    timed: Timed,
    port: u16,
    target: Vec<String>,
}

struct Txt {
    timed: Timed,
    txt: BTreeMap<String, String>,
}

struct Instance {
    timed: Timed,
    labels: Vec<String>,
    kind: String,
    srv: Option<Srv>,
    txt: Option<Txt>,
    first_seen: u64,
    /// Follow-up questions asked so far and when the next one is due.
    asked: u32,
    next_ask: u64,
    /// The service last reported, `None` while unresolved.
    reported: Option<MdnsService>,
}

const MAX_INSTANCES: usize = 1000;
const MAX_HOSTS: usize = 1000;
const MAX_ADDRESSES: usize = 16;
/// Records with the flush bit replace others only if those are older than this (RFC 6762 10.2).
const FLUSH_GRACE_MS: u64 = 1000;
/// Resolve without TXT after this long; a few devices never answer the TXT question.
const TXT_WAIT_MS: u64 = 2500;
const MAX_TTL_SEC: u32 = 4500;

fn service_type(labels: &[String]) -> String {
    labels.join(".").to_lowercase()
}

/// Link-local IPv6 is useless without its interface, and nobody listens on "any".
fn usable(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(a) => !a.is_unspecified(),
        IpAddr::V6(a) => !a.is_unspecified() && a.segments()[0] & 0xffc0 != 0xfe80,
    }
}

/// Services of the types it is told, as far as the network told it.
#[derive(Default)]
pub struct MdnsCache {
    types: BTreeSet<String>,
    instances: BTreeMap<String, Instance>,
    hosts: HashMap<String, BTreeMap<IpAddr, Timed>>,
    events: Vec<CacheEvent>,
}

impl MdnsCache {
    /// Types like `_googlecast._tcp.local`. Services of other types are dropped.
    pub fn set_types(&mut self, types: &[String]) {
        self.types = types.iter().map(|t| t.to_lowercase()).collect();
        let gone: Vec<String> = (self.instances.iter())
            .filter(|(_, inst)| !self.types.contains(&inst.kind))
            .map(|(key, _)| key.clone())
            .collect();
        for key in gone {
            self.drop_instance(&key);
        }
    }

    /// What happened since the last call.
    pub fn take_events(&mut self) -> Vec<CacheEvent> {
        std::mem::take(&mut self.events)
    }

    /// Services that are complete now.
    pub fn services(&self) -> Vec<MdnsService> {
        let all = self.instances.values();
        all.filter_map(|inst| inst.reported.clone()).collect()
    }

    /// `min_ttl_sec`: answers to our own port come from responders in "legacy unicast" mode, which
    /// cap TTLs at ten seconds; those must not make devices flicker.
    pub fn handle(&mut self, message: &DnsMessage, now: u64, min_ttl_sec: u32) {
        if !message.response {
            return;
        }
        let fresh = |ttl: u32| -> Timed {
            // TTL 0 announces departure; the record lives one more second for a quick comeback.
            if ttl == 0 {
                return Timed {
                    expires: now + 1000,
                    received: now,
                    ttl_ms: 1000,
                    refreshed: 9,
                };
            }
            let ttl_ms = u64::from(ttl.max(min_ttl_sec).min(MAX_TTL_SEC)) * 1000;
            Timed {
                expires: now + ttl_ms,
                received: now,
                ttl_ms,
                refreshed: 0,
            }
        };
        for r in &message.records {
            let DnsData::Ptr(target) = &r.data else {
                continue;
            };
            let kind = service_type(&r.name);
            if !self.types.contains(&kind) || target.len() < 2 || service_type(&target[1..]) != kind
            {
                continue;
            }
            let key = name_key(target);
            if let Some(known) = self.instances.get_mut(&key) {
                known.timed = fresh(r.ttl);
            } else if r.ttl > 0 && self.instances.len() < MAX_INSTANCES {
                let instance = Instance {
                    timed: fresh(r.ttl),
                    labels: target.clone(),
                    kind,
                    srv: None,
                    txt: None,
                    first_seen: now,
                    asked: 0,
                    next_ask: now + 300,
                    reported: None,
                };
                self.instances.insert(key, instance);
            }
        }
        for r in &message.records {
            match &r.data {
                DnsData::Srv { port, target } => {
                    let Some(inst) = self.instances.get_mut(&name_key(&r.name)) else {
                        continue;
                    };
                    if r.ttl == 0 {
                        if let Some(srv) = &mut inst.srv {
                            srv.timed = fresh(0);
                        }
                    } else if *port > 0 {
                        let (port, target) = (*port, target.clone());
                        inst.srv = Some(Srv {
                            timed: fresh(r.ttl),
                            port,
                            target,
                        });
                    }
                }
                DnsData::Txt(txt) => {
                    let Some(inst) = self.instances.get_mut(&name_key(&r.name)) else {
                        continue;
                    };
                    if r.ttl == 0 {
                        if let Some(part) = &mut inst.txt {
                            part.timed = fresh(0);
                        }
                    } else {
                        let txt = txt.clone();
                        let timed = fresh(r.ttl);
                        inst.txt = Some(Txt { timed, txt });
                    }
                }
                DnsData::Address(address) => {
                    let address = *address;
                    if !usable(address) {
                        continue;
                    }
                    let key = name_key(&r.name);
                    if !self.hosts.contains_key(&key) {
                        if r.ttl == 0 || self.hosts.len() >= MAX_HOSTS {
                            continue;
                        }
                        self.hosts.insert(key.clone(), BTreeMap::new());
                    }
                    let Some(list) = self.hosts.get_mut(&key) else {
                        continue;
                    };
                    if r.flush {
                        let v6 = address.is_ipv6();
                        list.retain(|a, t| {
                            a.is_ipv6() != v6 || now.saturating_sub(t.received) <= FLUSH_GRACE_MS
                        });
                    }
                    if r.ttl == 0 && !list.contains_key(&address) {
                        continue;
                    }
                    if list.len() < MAX_ADDRESSES || list.contains_key(&address) {
                        list.insert(address, fresh(r.ttl));
                    }
                }
                DnsData::Ptr(_) | DnsData::Other => {}
            }
        }
        self.resolve(now);
    }

    /// Expires records and returns the questions that are due.
    pub fn tick(&mut self, now: u64) -> Vec<DnsQuestion> {
        let mut questions = Vec::new();
        let ask = |questions: &mut Vec<DnsQuestion>, name: &[String], kind: u16| {
            questions.push(DnsQuestion {
                name: name.to_vec(),
                kind,
                unicast: false,
            });
        };
        let refresh =
            |questions: &mut Vec<DnsQuestion>, t: &mut Timed, name: &[String], kind: u16| {
                let age = (now - t.received.min(now)) as f64 / t.ttl_ms as f64;
                let due = if t.refreshed == 0 { 0.8 } else { 0.9 };
                if t.refreshed < 2 && age >= due {
                    t.refreshed += 1;
                    ask(questions, name, kind);
                }
            };
        for list in self.hosts.values_mut() {
            list.retain(|_, t| t.expires > now);
        }
        self.hosts.retain(|_, list| !list.is_empty());
        let keys: Vec<String> = self.instances.keys().cloned().collect();
        for key in keys {
            let Some(inst) = self.instances.get_mut(&key) else {
                continue;
            };
            let srv_gone = inst.srv.as_ref().is_some_and(|s| s.timed.expires <= now);
            if inst.timed.expires <= now || srv_gone {
                self.drop_instance(&key);
                continue;
            }
            refresh(
                &mut questions,
                &mut inst.timed,
                &split_name(&inst.kind),
                kind::PTR,
            );
            if inst.txt.as_ref().is_some_and(|t| t.timed.expires <= now) {
                inst.txt = None;
            }
            let mut addresses = match &inst.srv {
                Some(srv) => self.hosts.get_mut(&name_key(&srv.target)),
                None => None,
            };
            if let Some(srv) = &mut inst.srv {
                refresh(&mut questions, &mut srv.timed, &inst.labels, kind::SRV);
            }
            if let Some(txt) = &mut inst.txt {
                refresh(&mut questions, &mut txt.timed, &inst.labels, kind::TXT);
            }
            if let (Some(srv), Some(list)) = (&inst.srv, &mut addresses) {
                for (a, t) in list.iter_mut() {
                    let kind = if a.is_ipv6() { kind::AAAA } else { kind::A };
                    refresh(&mut questions, t, &srv.target, kind);
                }
            }
            if inst.srv.is_some() && inst.txt.is_some() && addresses.is_some() {
                inst.asked = 0;
                continue;
            }
            if now < inst.next_ask || inst.asked >= 6 {
                continue;
            }
            inst.next_ask = now + 1000 * (1 << inst.asked);
            inst.asked += 1;
            if inst.srv.is_none() {
                ask(&mut questions, &inst.labels, kind::SRV);
            }
            if inst.txt.is_none() {
                ask(&mut questions, &inst.labels, kind::TXT);
            }
            if let (Some(srv), None) = (&inst.srv, &addresses) {
                ask(&mut questions, &srv.target, kind::A);
                ask(&mut questions, &srv.target, kind::AAAA);
            }
        }
        self.resolve(now);
        // Several services of one device share a host: ask once.
        let mut seen = HashSet::new();
        questions.retain(|q| seen.insert((q.kind, name_key(&q.name))));
        questions
    }

    fn resolve(&mut self, now: u64) {
        for inst in self.instances.values_mut() {
            let raw = (inst.srv.as_ref()).and_then(|srv| self.hosts.get(&name_key(&srv.target)));
            if inst.srv.is_none() || raw.is_none_or(BTreeMap::is_empty) {
                // Addresses ran out: unreachable until they are announced again.
                if inst.srv.is_some() && raw.is_none() && inst.reported.take().is_some() {
                    self.events.push(CacheEvent::Down {
                        kind: inst.kind.clone(),
                        name: inst.labels[0].clone(),
                    });
                }
                continue;
            }
            let (Some(srv), Some(list)) = (&inst.srv, raw) else {
                continue;
            };
            if inst.txt.is_none()
                && inst.reported.is_none()
                && now.saturating_sub(inst.first_seen) < TXT_WAIT_MS
            {
                continue;
            }
            let rank = |a: &IpAddr| match a {
                IpAddr::V6(_) => 2,
                IpAddr::V4(v4) if v4.is_link_local() => 1,
                IpAddr::V4(_) => 0,
            };
            // Same order every time, or every repeated answer would look like a change.
            let mut addresses: Vec<IpAddr> = list.keys().copied().collect();
            addresses.sort_by_key(|a| (rank(a), *a));
            // A TXT record that only expired keeps its last known content.
            let txt = match (&inst.txt, &inst.reported) {
                (Some(t), _) => t.txt.clone(),
                (None, Some(old)) => old.txt.clone(),
                (None, None) => BTreeMap::new(),
            };
            let service = MdnsService {
                kind: inst.kind.clone(),
                name: inst.labels[0].clone(),
                host: srv.target.join("."),
                addresses,
                port: srv.port,
                txt,
            };
            if inst.reported.as_ref() == Some(&service) {
                continue;
            }
            inst.reported = Some(service.clone());
            self.events.push(CacheEvent::Up(service));
        }
    }

    fn drop_instance(&mut self, key: &str) {
        let Some(inst) = self.instances.remove(key) else {
            return;
        };
        if inst.reported.is_some() {
            let (kind, name) = (inst.kind, inst.labels[0].clone());
            self.events.push(CacheEvent::Down { kind, name });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dns::{DnsRecord, decode_message, encode_message};

    const CAST: &str = "_googlecast._tcp.local";

    fn instance(name: &str) -> Vec<String> {
        let mut out = vec![name.to_owned()];
        out.extend(split_name(CAST));
        out
    }
    fn ptr(name: &str, ttl: u32) -> DnsRecord {
        let data = DnsData::Ptr(instance(name));
        DnsRecord {
            name: split_name(CAST),
            ttl,
            flush: false,
            data,
        }
    }
    fn srv(name: &str, ttl: u32) -> DnsRecord {
        let data = DnsData::Srv {
            port: 8009,
            target: split_name("tv.local"),
        };
        DnsRecord {
            name: instance(name),
            ttl,
            flush: true,
            data,
        }
    }
    fn txt(name: &str, pairs: &[(&str, &str)], ttl: u32) -> DnsRecord {
        let map = pairs.iter().map(|(k, v)| ((*k).into(), (*v).into()));
        DnsRecord {
            name: instance(name),
            ttl,
            flush: true,
            data: DnsData::Txt(map.collect()),
        }
    }
    fn a(address: &str, ttl: u32) -> DnsRecord {
        DnsRecord {
            name: split_name("tv.local"),
            ttl,
            flush: true,
            data: DnsData::Address(address.parse().unwrap()),
        }
    }
    /// Through the codec, as from the network.
    fn message(records: Vec<DnsRecord>) -> DnsMessage {
        let message = DnsMessage {
            response: true,
            records,
            ..DnsMessage::default()
        };
        decode_message(&encode_message(&message).unwrap()).unwrap()
    }

    struct Seen {
        cache: MdnsCache,
        up: Vec<MdnsService>,
        down: Vec<String>,
    }

    impl Seen {
        fn new() -> Self {
            let mut cache = MdnsCache::default();
            cache.set_types(&[CAST.to_owned()]);
            Self {
                cache,
                up: Vec::new(),
                down: Vec::new(),
            }
        }
        fn collect(&mut self) {
            for event in self.cache.take_events() {
                match event {
                    CacheEvent::Up(s) => self.up.push(s),
                    CacheEvent::Down { name, .. } => self.down.push(name),
                }
            }
        }
        fn handle(&mut self, records: Vec<DnsRecord>, now: u64) {
            self.handle_legacy(records, now, 0);
        }
        fn handle_legacy(&mut self, records: Vec<DnsRecord>, now: u64, min_ttl: u32) {
            self.cache.handle(&message(records), now, min_ttl);
            self.collect();
        }
        fn tick(&mut self, now: u64) -> Vec<u16> {
            let questions = self.cache.tick(now);
            self.collect();
            questions.iter().map(|q| q.kind).collect()
        }
    }

    #[test]
    fn service_is_reported_once_complete_again_when_changed_and_gone_on_goodbye() {
        let mut s = Seen::new();
        s.handle(vec![ptr("TV", 4500)], 0);
        assert!(s.up.is_empty());
        assert_eq!(s.tick(1000), [kind::SRV, kind::TXT]);
        s.handle(vec![srv("TV", 120), txt("TV", &[("id", "1")], 4500)], 1100);
        assert_eq!(s.tick(3000), [kind::A, kind::AAAA]);
        s.handle(vec![a("192.168.1.5", 120)], 3100);
        let expected = MdnsService {
            kind: CAST.into(),
            name: "TV".into(),
            host: "tv.local".into(),
            addresses: vec!["192.168.1.5".parse().unwrap()],
            port: 8009,
            txt: [("id".to_owned(), "1".to_owned())].into(),
        };
        assert_eq!(s.up, [expected]);
        let all = vec![
            ptr("TV", 4500),
            srv("TV", 120),
            txt("TV", &[("id", "1")], 4500),
            a("192.168.1.5", 120),
        ];
        s.handle(all, 4000);
        assert_eq!(s.up.len(), 1);
        s.handle(vec![txt("TV", &[("id", "2")], 4500)], 5000);
        assert_eq!(s.up.len(), 2);
        // A new address replaces the old one because of the cache-flush bit.
        s.handle(vec![a("192.168.1.6", 120)], 7000);
        assert_eq!(
            s.up[2].addresses,
            ["192.168.1.6".parse::<IpAddr>().unwrap()]
        );
        s.handle(vec![ptr("TV", 0)], 8000);
        assert!(s.down.is_empty());
        s.tick(9100);
        assert_eq!(s.down, ["TV"]);
        assert!(s.cache.services().is_empty());
    }

    #[test]
    fn refresh_questions_before_expiry_then_the_service_is_dropped() {
        let mut s = Seen::new();
        let records = vec![
            ptr("TV", 4500),
            srv("TV", 120),
            txt("TV", &[], 4500),
            a("10.0.0.1", 120),
        ];
        s.handle(records, 0);
        assert_eq!(s.up.len(), 1);
        assert!(s.tick(50_000).is_empty());
        assert_eq!(s.tick(97_000), [kind::SRV, kind::A]);
        assert!(s.tick(98_000).is_empty());
        assert_eq!(s.tick(109_000).len(), 2);
        s.tick(121_000);
        assert_eq!(s.down, ["TV"]);
    }

    #[test]
    fn legacy_unicast_answers_with_tiny_ttls_do_not_make_devices_flicker() {
        let mut s = Seen::new();
        let records = vec![
            ptr("TV", 10),
            srv("TV", 10),
            txt("TV", &[], 10),
            a("10.0.0.1", 10),
        ];
        s.handle_legacy(records, 0, 150);
        s.tick(70_000);
        assert!(s.down.is_empty());
    }

    #[test]
    fn a_device_without_txt_record_is_reported_after_a_while_foreign_types_are_ignored() {
        let mut s = Seen::new();
        s.handle(vec![ptr("TV", 4500), srv("TV", 120), a("10.0.0.1", 120)], 0);
        let printer = DnsRecord {
            name: split_name("_ipp._tcp.local"),
            ttl: 100,
            flush: false,
            data: DnsData::Ptr(split_name("Printer._ipp._tcp.local")),
        };
        s.handle(vec![printer], 0);
        assert!(s.up.is_empty());
        s.tick(3000);
        let found: Vec<_> =
            s.up.iter()
                .map(|x| (x.name.as_str(), x.txt.len()))
                .collect();
        assert_eq!(found, [("TV", 0)]);
    }

    #[test]
    fn addresses_are_ordered_and_link_local_ipv6_is_left_out() {
        let mut s = Seen::new();
        let records = vec![
            ptr("TV", 4500),
            srv("TV", 120),
            txt("TV", &[], 4500),
            a("fe80::1", 120),
            a("2001:db8::1", 120),
            a("169.254.3.4", 120),
            a("10.0.0.9", 120),
            a("0.0.0.0", 120),
        ];
        s.handle(records, 0);
        let order: Vec<String> = s.up[0].addresses.iter().map(ToString::to_string).collect();
        assert_eq!(order, ["10.0.0.9", "169.254.3.4", "2001:db8::1"]);
    }

    #[test]
    fn types_that_are_no_longer_wanted_are_reported_gone() {
        let mut s = Seen::new();
        let records = vec![
            ptr("TV", 4500),
            srv("TV", 120),
            txt("TV", &[], 4500),
            a("10.0.0.1", 120),
        ];
        s.handle(records, 0);
        s.cache.set_types(&[]);
        s.collect();
        assert_eq!(s.down, ["TV"]);
    }
}
