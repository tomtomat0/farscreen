//! DNS message codec for mDNS (RFC 1035 wire format, RFC 6762 meaning). Packets come from anyone
//! on the network: every read is checked against the length, and bad input is an error.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// Record types we read or ask for.
pub mod kind {
    /// IPv4 address.
    pub const A: u16 = 1;
    /// Pointer from a service type to an instance.
    pub const PTR: u16 = 12;
    /// Key and value pairs of an instance.
    pub const TXT: u16 = 16;
    /// IPv6 address.
    pub const AAAA: u16 = 28;
    /// Host and port of an instance.
    pub const SRV: u16 = 33;
}

/// A question; `name` is a list of labels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DnsQuestion {
    pub name: Vec<String>,
    pub kind: u16,
    /// Asks for a unicast answer.
    pub unicast: bool,
}

/// What a record says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DnsData {
    Address(IpAddr),
    Ptr(Vec<String>),
    Srv { port: u16, target: Vec<String> },
    Txt(BTreeMap<String, String>),
    Other,
}

/// One record of any section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DnsRecord {
    pub name: Vec<String>,
    pub ttl: u32,
    /// The cache-flush bit: this record replaces older ones of the same name and type.
    pub flush: bool,
    pub data: DnsData,
}

/// A whole message.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DnsMessage {
    pub id: u16,
    pub response: bool,
    pub questions: Vec<DnsQuestion>,
    /// Answer, authority and additional sections together.
    pub records: Vec<DnsRecord>,
}

/// A packet that cannot be read, or a name that cannot be written.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct DnsError(&'static str);

const MAX_NAME: usize = 255;
const MAX_JUMPS: u32 = 32;
const MAX_RECORDS: usize = 1000;

/// Map key for a name, without regard to case. Labels may contain dots, hence the separator.
pub fn name_key(labels: &[String]) -> String {
    let lower: Vec<String> = labels.iter().map(|l| l.to_lowercase()).collect();
    lower.join("\u{0}")
}

/// `_googlecast._tcp.local` to its labels.
pub fn split_name(dotted: &str) -> Vec<String> {
    dotted
        .split('.')
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect()
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn u8(&self, at: usize) -> Result<u8, DnsError> {
        self.0.get(at).copied().ok_or(DnsError("packet too short"))
    }

    fn u16(&self, at: usize) -> Result<u16, DnsError> {
        Ok(u16::from(self.u8(at)?) << 8 | u16::from(self.u8(at + 1)?))
    }

    fn u32(&self, at: usize) -> Result<u32, DnsError> {
        Ok(u32::from(self.u16(at)?) << 16 | u32::from(self.u16(at + 2)?))
    }

    /// The labels at `start` and where the data after the name begins.
    fn name(&self, start: usize) -> Result<(Vec<String>, usize), DnsError> {
        let buf = self.0;
        let mut labels = Vec::new();
        let (mut pos, mut next, mut total, mut jumps) = (start, None, 0, 0);
        // Pointers must go strictly backwards, which rules out loops.
        let mut limit = start;
        loop {
            let Some(&len) = buf.get(pos) else {
                return Err(DnsError("name runs past the packet"));
            };
            if len == 0 {
                return Ok((labels, next.unwrap_or(pos + 1)));
            }
            if len & 0xc0 == 0xc0 {
                let Some(&low) = buf.get(pos + 1) else {
                    return Err(DnsError("truncated pointer"));
                };
                let target = usize::from(len & 0x3f) << 8 | usize::from(low);
                next.get_or_insert(pos + 2);
                jumps += 1;
                if target >= limit || jumps > MAX_JUMPS {
                    return Err(DnsError("invalid compression pointer"));
                }
                (limit, pos) = (target, target);
                continue;
            }
            if len & 0xc0 != 0 {
                return Err(DnsError("unknown label type"));
            }
            let len = usize::from(len);
            let Some(bytes) = buf.get(pos + 1..pos + 1 + len) else {
                return Err(DnsError("label runs past the packet"));
            };
            total += len + 1;
            if total > MAX_NAME {
                return Err(DnsError("name too long"));
            }
            labels.push(String::from_utf8_lossy(bytes).into_owned());
            pos += 1 + len;
        }
    }
}

fn parse_txt(data: &[u8]) -> BTreeMap<String, String> {
    let mut txt = BTreeMap::new();
    let mut pos = 0;
    while pos < data.len() {
        let len = usize::from(data[pos]);
        pos += 1;
        let end = (pos + len).min(data.len());
        let entry = &data[pos..end];
        let (key, value) = match entry.iter().position(|&b| b == b'=') {
            Some(eq) => (&entry[..eq], Some(&entry[eq + 1..])),
            None => (entry, None),
        };
        let key = String::from_utf8_lossy(key).to_lowercase();
        // The first occurrence of a key counts (RFC 6763 section 6.4).
        if !key.is_empty() && !txt.contains_key(&key) {
            let value = value.map_or_else(String::new, |v| String::from_utf8_lossy(v).into_owned());
            txt.insert(key, value);
        }
        pos = end;
    }
    txt
}

/// Reads a packet. Never panics, whatever it gets.
pub fn decode_message(buf: &[u8]) -> Result<DnsMessage, DnsError> {
    let r = Reader(buf);
    if buf.len() < 12 {
        return Err(DnsError("packet too short"));
    }
    let questions = usize::from(r.u16(4)?);
    let records = usize::from(r.u16(6)?) + usize::from(r.u16(8)?) + usize::from(r.u16(10)?);
    if questions + records > MAX_RECORDS {
        return Err(DnsError("too many records"));
    }
    let mut message = DnsMessage {
        id: r.u16(0)?,
        response: r.u8(2)? & 0x80 != 0,
        questions: Vec::with_capacity(questions),
        records: Vec::with_capacity(records),
    };
    let mut pos = 12;
    for _ in 0..questions {
        let (name, next) = r.name(pos)?;
        if next + 4 > buf.len() {
            return Err(DnsError("truncated question"));
        }
        message.questions.push(DnsQuestion {
            name,
            kind: r.u16(next)?,
            unicast: r.u8(next + 2)? & 0x80 != 0,
        });
        pos = next + 4;
    }
    for _ in 0..records {
        let (name, next) = r.name(pos)?;
        if next + 10 > buf.len() {
            return Err(DnsError("truncated record"));
        }
        let kind = r.u16(next)?;
        let flush = r.u8(next + 2)? & 0x80 != 0;
        let ttl = r.u32(next + 4)?;
        let from = next + 10;
        let to = from + usize::from(r.u16(next + 8)?);
        let Some(body) = buf.get(from..to) else {
            return Err(DnsError("record runs past the packet"));
        };
        let data = match kind {
            kind::A => {
                let octets: [u8; 4] = body.try_into().map_err(|_| DnsError("bad A record"))?;
                DnsData::Address(Ipv4Addr::from(octets).into())
            }
            kind::AAAA => {
                let octets: [u8; 16] = body.try_into().map_err(|_| DnsError("bad AAAA record"))?;
                DnsData::Address(Ipv6Addr::from(octets).into())
            }
            kind::PTR => DnsData::Ptr(r.name(from)?.0),
            kind::SRV => {
                if body.len() < 7 {
                    return Err(DnsError("bad SRV record"));
                }
                DnsData::Srv {
                    port: r.u16(from + 4)?,
                    target: r.name(from + 6)?.0,
                }
            }
            kind::TXT => DnsData::Txt(parse_txt(body)),
            _ => DnsData::Other,
        };
        message.records.push(DnsRecord {
            name,
            ttl,
            flush,
            data,
        });
        pos = to;
    }
    Ok(message)
}

// ---- encoding -----------------------------------------------------------------------------------

fn encode_name(out: &mut Vec<u8>, labels: &[String]) -> Result<(), DnsError> {
    let start = out.len();
    for label in labels {
        let bytes = label.as_bytes();
        if bytes.is_empty() || bytes.len() > 63 {
            return Err(DnsError("invalid label"));
        }
        out.push(bytes.len() as u8);
        out.extend_from_slice(bytes);
    }
    out.push(0);
    if out.len() - start > MAX_NAME {
        return Err(DnsError("name too long"));
    }
    Ok(())
}

fn encode_data(out: &mut Vec<u8>, data: &DnsData) -> Result<u16, DnsError> {
    Ok(match data {
        DnsData::Address(IpAddr::V4(a)) => {
            out.extend_from_slice(&a.octets());
            kind::A
        }
        DnsData::Address(IpAddr::V6(a)) => {
            out.extend_from_slice(&a.octets());
            kind::AAAA
        }
        DnsData::Ptr(target) => {
            encode_name(out, target)?;
            kind::PTR
        }
        DnsData::Srv { port, target } => {
            out.extend_from_slice(&[0, 0, 0, 0]);
            out.extend_from_slice(&port.to_be_bytes());
            encode_name(out, target)?;
            kind::SRV
        }
        DnsData::Txt(txt) => {
            if txt.is_empty() {
                out.push(0);
            }
            for (k, v) in txt {
                let entry = if v.is_empty() {
                    k.clone()
                } else {
                    format!("{k}={v}")
                };
                let bytes = &entry.as_bytes()[..entry.len().min(255)];
                out.push(bytes.len() as u8);
                out.extend_from_slice(bytes);
            }
            kind::TXT
        }
        DnsData::Other => return Err(DnsError("cannot encode this record")),
    })
}

/// Writes a query, or (for tests) a response. No name compression.
pub fn encode_message(message: &DnsMessage) -> Result<Vec<u8>, DnsError> {
    let count = |n: usize| u16::try_from(n).map_err(|_| DnsError("too many records"));
    let mut out = Vec::with_capacity(512);
    out.extend_from_slice(&message.id.to_be_bytes());
    let flags: u16 = if message.response { 0x8400 } else { 0 };
    out.extend_from_slice(&flags.to_be_bytes());
    out.extend_from_slice(&count(message.questions.len())?.to_be_bytes());
    out.extend_from_slice(&count(message.records.len())?.to_be_bytes());
    out.extend_from_slice(&[0, 0, 0, 0]);
    for q in &message.questions {
        encode_name(&mut out, &q.name)?;
        out.extend_from_slice(&q.kind.to_be_bytes());
        let class: u16 = if q.unicast { 0x8001 } else { 1 };
        out.extend_from_slice(&class.to_be_bytes());
    }
    for r in &message.records {
        encode_name(&mut out, &r.name)?;
        let head = out.len();
        out.extend_from_slice(&[0; 10]);
        let kind = encode_data(&mut out, &r.data)?;
        let length =
            u16::try_from(out.len() - head - 10).map_err(|_| DnsError("record too long"))?;
        let class: u16 = if r.flush { 0x8001 } else { 1 };
        out[head..head + 2].copy_from_slice(&kind.to_be_bytes());
        out[head + 2..head + 4].copy_from_slice(&class.to_be_bytes());
        out[head + 4..head + 8].copy_from_slice(&r.ttl.to_be_bytes());
        out[head + 8..head + 10].copy_from_slice(&length.to_be_bytes());
    }
    Ok(out)
}

/// Queries of these questions, each packet at most `max` bytes. Questions that cannot be written
/// are left out: names come from other devices, and one bad name must not spoil the rest.
pub fn query_packets(questions: &[DnsQuestion], unicast: bool, max: usize) -> Vec<Vec<u8>> {
    let mut packets = Vec::new();
    let mut batch: Vec<DnsQuestion> = Vec::new();
    let mut size = 12;
    let flush = |batch: &mut Vec<DnsQuestion>, packets: &mut Vec<Vec<u8>>| {
        if batch.is_empty() {
            return;
        }
        let message = DnsMessage {
            questions: std::mem::take(batch),
            ..DnsMessage::default()
        };
        if let Ok(packet) = encode_message(&message) {
            packets.push(packet);
        }
    };
    for q in questions {
        let mut probe = Vec::new();
        if encode_name(&mut probe, &q.name).is_err() {
            continue;
        }
        let bytes = probe.len() + 4;
        if size + bytes > max {
            flush(&mut batch, &mut packets);
            size = 12;
        }
        batch.push(DnsQuestion {
            unicast,
            ..q.clone()
        });
        size += bytes;
    }
    flush(&mut batch, &mut packets);
    packets
}

#[cfg(test)]
mod tests {
    use super::*;

    const CAST: &str = "_googlecast._tcp.local";

    pub(crate) fn labels(name: &str, dotted: &str) -> Vec<String> {
        let mut out = vec![name.to_owned()];
        out.extend(split_name(dotted));
        out
    }

    fn txt(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    fn response(records: Vec<DnsRecord>) -> Vec<u8> {
        let message = DnsMessage {
            response: true,
            records,
            ..DnsMessage::default()
        };
        encode_message(&message).unwrap()
    }

    fn record(name: Vec<String>, ttl: u32, flush: bool, data: DnsData) -> DnsRecord {
        DnsRecord {
            name,
            ttl,
            flush,
            data,
        }
    }

    #[test]
    fn messages_survive_encoding_and_decoding_instance_names_may_contain_dots() {
        let name = "Dr. Who\u{2019}s TV";
        let packet = response(vec![
            record(
                split_name(CAST),
                4500,
                false,
                DnsData::Ptr(labels(name, CAST)),
            ),
            record(
                labels(name, CAST),
                120,
                true,
                DnsData::Srv {
                    port: 8009,
                    target: split_name("tv.local"),
                },
            ),
            record(
                labels(name, CAST),
                4500,
                true,
                DnsData::Txt(txt(&[("id", "abc"), ("fn", "a=b"), ("flag", "")])),
            ),
            record(
                split_name("tv.local"),
                120,
                true,
                DnsData::Address("10.0.0.7".parse().unwrap()),
            ),
        ]);
        let m = decode_message(&packet).unwrap();
        assert!(m.response);
        let target = ["Dr. Who\u{2019}s TV", "_googlecast", "_tcp", "local"].map(String::from);
        assert_eq!(m.records[0].data, DnsData::Ptr(target.to_vec()));
        assert_eq!(
            m.records[2].data,
            DnsData::Txt(txt(&[("id", "abc"), ("fn", "a=b"), ("flag", "")]))
        );
        let question = DnsQuestion {
            name: split_name(CAST),
            kind: kind::PTR,
            unicast: true,
        };
        let query = DnsMessage {
            questions: vec![question.clone()],
            ..DnsMessage::default()
        };
        let q = decode_message(&encode_message(&query).unwrap()).unwrap();
        assert_eq!(q.questions, [question]);
    }

    #[test]
    fn compressed_names_are_followed_loops_and_forward_pointers_are_refused() {
        let header = [0, 0, 0x84, 0, 0, 0, 0, 1, 0, 0, 0, 0];
        let name: Vec<u8> = [&[2][..], b"tv", &[5], b"local", &[0]].concat();
        let record = |rdata: &[u8]| -> Vec<u8> {
            let mut out = header.to_vec();
            out.extend_from_slice(&name);
            out.extend_from_slice(&[0, 12, 0, 1, 0, 0, 0, 120, 0, rdata.len() as u8]);
            out.extend_from_slice(rdata);
            out
        };
        // "my" and a pointer to "local" at 12 + 3.
        let ok = decode_message(&record(&[2, b'm', b'y', 0xc0, 15])).unwrap();
        assert_eq!(ok.records[0].data, DnsData::Ptr(split_name("my.local")));
        let at = 12 + name.len() + 10;
        for pointer in [at, at + 2, 0xfff] {
            let packet = record(&[0xc0 | (pointer >> 8) as u8, (pointer & 255) as u8]);
            assert!(decode_message(&packet).is_err(), "pointer {pointer}");
        }
    }

    #[test]
    fn random_and_truncated_packets_never_crash_the_decoder() {
        let good = response(vec![
            record(
                split_name(CAST),
                4500,
                false,
                DnsData::Ptr(labels("TV", CAST)),
            ),
            record(
                labels("TV", CAST),
                120,
                true,
                DnsData::Srv {
                    port: 8009,
                    target: split_name("tv.local"),
                },
            ),
            record(
                labels("TV", CAST),
                4500,
                true,
                DnsData::Txt(txt(&[("a", "b")])),
            ),
            record(
                split_name("tv.local"),
                120,
                true,
                DnsData::Address("10.0.0.7".parse().unwrap()),
            ),
        ]);
        let mut seed: u32 = 1;
        let mut random = || {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345) & 0x7fff_ffff;
            seed as usize
        };
        let mut cache = crate::mdns_cache::MdnsCache::default();
        cache.set_types(&[CAST.to_owned()]);
        for i in 0..5000 {
            let len = if i % 3 == 0 {
                random() % good.len()
            } else {
                good.len()
            };
            let mut bad = good[..len].to_vec();
            for _ in 0..4 {
                if bad.is_empty() {
                    break;
                }
                let at = random() % bad.len();
                bad[at] = (random() & 255) as u8;
            }
            if let Ok(message) = decode_message(&bad) {
                cache.handle(&message, 0, 0);
            }
        }
    }

    #[test]
    fn long_question_lists_are_split_and_bad_names_left_out() {
        let mut questions: Vec<DnsQuestion> = (0..100)
            .map(|i| DnsQuestion {
                name: labels(&format!("instance number {i}"), CAST),
                kind: kind::SRV,
                unicast: false,
            })
            .collect();
        questions.push(DnsQuestion {
            name: vec!["x".repeat(64)],
            kind: kind::A,
            unicast: false,
        });
        let packets = query_packets(&questions, true, 1400);
        assert!(packets.len() > 1);
        let mut count = 0;
        for packet in &packets {
            assert!(packet.len() <= 1400);
            let m = decode_message(packet).unwrap();
            assert!(m.questions.iter().all(|q| q.unicast && q.kind == kind::SRV));
            count += m.questions.len();
        }
        assert_eq!(count, 100);
    }
}
