//! SSDP messages: answers to M-SEARCH and NOTIFY announcements. Sockets are in `sockets`.

use farscreen_core::SsdpDevice;
use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddrV4};
use url::{Host, Url};

const MAX_HEADERS: usize = 64;

/// Alive or gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SsdpKind {
    Alive,
    Byebye,
}

/// A datagram that a device sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SsdpMessage {
    pub kind: SsdpKind,
    /// An answer to our search, not an announcement.
    pub searched: bool,
    pub device: SsdpDevice,
    /// `CACHE-CONTROL: max-age`, from 60 s to a day.
    pub max_age_sec: u64,
}

fn starts_with_ignore_case(text: &str, prefix: &str) -> bool {
    text.get(..prefix.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
}

/// `HTTP/1.x 200` followed by a non-word character or nothing.
fn is_answer(first: &str) -> bool {
    let ok = starts_with_ignore_case(first, "HTTP/1.0 200")
        || starts_with_ignore_case(first, "HTTP/1.1 200");
    let after = first.get(12..).and_then(|rest| rest.chars().next());
    ok && !after.is_some_and(|c| c.is_alphanumeric() || c == '_')
}

fn is_notify(first: &str) -> bool {
    first.eq_ignore_ascii_case("NOTIFY * HTTP/1.0")
        || first.eq_ignore_ascii_case("NOTIFY * HTTP/1.1")
}

/// The number after `max-age`, `max-age = 900` and `max-age="900"` alike.
fn max_age(cache_control: &str) -> Option<u64> {
    let lower = cache_control.to_ascii_lowercase();
    lower.match_indices("max-age").find_map(|(at, word)| {
        let rest = lower[at + word.len()..].trim_start();
        let rest = rest.strip_prefix('=')?.trim_start();
        let rest = rest.strip_prefix('"').unwrap_or(rest);
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        // A number too large for u64 is far above the cap anyway.
        (!digits.is_empty()).then(|| digits.parse().unwrap_or(u64::MAX))
    })
}

/// Reads a search answer or NOTIFY; `None` for anything else (requests, junk).
pub fn parse_ssdp(data: &[u8], address: IpAddr) -> Option<SsdpMessage> {
    let text = String::from_utf8_lossy(data);
    let mut lines = text.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l));
    let first = lines.next()?.trim();
    let answer = is_answer(first);
    if !answer && !is_notify(first) {
        return None;
    }
    let mut headers = BTreeMap::new();
    for line in lines.take(MAX_HEADERS) {
        if line.is_empty() {
            break;
        }
        let Some(colon) = line.find(':').filter(|&c| c > 0) else {
            continue;
        };
        let key = line[..colon].trim().to_lowercase();
        let value = line[colon + 1..].trim().to_owned();
        headers.entry(key).or_insert(value);
    }
    let header = |name: &str| headers.get(name).cloned().unwrap_or_default();
    let usn = header("usn");
    let target = header(if answer { "st" } else { "nt" });
    let nts = header("nts").to_lowercase();
    if usn.is_empty() || target.is_empty() {
        return None;
    }
    let byebye = !answer && nts == "ssdp:byebye";
    if !answer && !byebye && nts != "ssdp:alive" {
        return None;
    }
    let location = header("location");
    if !byebye && !valid_location(&location) {
        return None;
    }
    let age = max_age(&header("cache-control")).unwrap_or(1800);
    Some(SsdpMessage {
        kind: if byebye {
            SsdpKind::Byebye
        } else {
            SsdpKind::Alive
        },
        searched: answer,
        device: SsdpDevice {
            address,
            location,
            target,
            usn,
            server: header("server"),
            headers,
        },
        max_age_sec: age.clamp(60, 86_400),
    })
}

/// Only literal, non-loopback http addresses: an announcement must not make us call anything else.
fn valid_location(location: &str) -> bool {
    let Ok(url) = Url::parse(location) else {
        return false;
    };
    if url.scheme() != "http" {
        return false;
    }
    match url.host() {
        Some(Host::Ipv4(a)) => !a.is_loopback() && !a.is_unspecified(),
        Some(Host::Ipv6(a)) => !a.is_loopback() && !a.is_unspecified(),
        _ => false,
    }
}

/// The part of the USN that names the device (`uuid:...`), in lower case.
pub fn usn_device(usn: &str) -> String {
    usn.split("::").next().unwrap_or_default().to_lowercase()
}

/// The system as UPnP wants it named, with some version.
#[cfg(windows)]
const SYSTEM: &str = "Windows/10";
#[cfg(target_os = "linux")]
const SYSTEM: &str = "Linux/6";

/// An M-SEARCH for one target.
pub fn search_request(group: SocketAddrV4, target: &str) -> String {
    format!(
        "M-SEARCH * HTTP/1.1\r\nHOST: {group}\r\nMAN: \"ssdp:discover\"\r\nMX: 2\r\nST: {target}\r\n\
         USER-AGENT: {SYSTEM} UPnP/1.1 Farscreen/1\r\n\r\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const FROM: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 1, 9));

    #[test]
    fn ssdp_answers_announcements_goodbyes_and_junk() {
        let answer = [
            "HTTP/1.1 200 OK",
            "CACHE-CONTROL: max-age = 900",
            "ST: urn:schemas-upnp-org:device:MediaRenderer:1",
            "USN: uuid:AB-1::urn:schemas-upnp-org:device:MediaRenderer:1",
            "Location: http://192.168.1.9:1400/desc.xml",
            "SERVER: x",
            "",
            "",
        ]
        .join("\r\n");
        let m = parse_ssdp(answer.as_bytes(), FROM).unwrap();
        assert_eq!(m.kind, SsdpKind::Alive);
        assert!(m.searched);
        assert_eq!(m.max_age_sec, 900);
        assert_eq!(usn_device(&m.device.usn), "uuid:ab-1");
        assert_eq!(
            m.device.headers["location"],
            "http://192.168.1.9:1400/desc.xml"
        );
        let bye = "NOTIFY * HTTP/1.1\r\nNT: upnp:rootdevice\r\nNTS: ssdp:byebye\r\nUSN: uuid:AB-1\r\n\r\n";
        assert_eq!(
            parse_ssdp(bye.as_bytes(), FROM).unwrap().kind,
            SsdpKind::Byebye
        );
        let bad = [
            String::new(),
            "M-SEARCH * HTTP/1.1\r\n\r\n".into(),
            answer.replace("http://192.168.1.9:1400", "file://"),
            answer.replace("192.168.1.9:1400", "127.0.0.1:80"),
            answer.replace("USN", "X"),
        ];
        for bad in bad {
            assert_eq!(parse_ssdp(bad.as_bytes(), FROM), None, "{bad}");
        }
    }

    #[test]
    fn max_age_is_read_in_every_form_and_kept_within_limits() {
        let with = |cache: &str| {
            let text = format!(
                "NOTIFY * HTTP/1.1\r\nNT: x\r\nNTS: ssdp:alive\r\nUSN: uuid:1\r\n\
                 LOCATION: http://10.0.0.3/\r\nCACHE-CONTROL: {cache}\r\n\r\n"
            );
            parse_ssdp(text.as_bytes(), FROM).unwrap().max_age_sec
        };
        assert_eq!(with("max-age=\"120\""), 120);
        assert_eq!(with("no-cache, MAX-AGE = 5"), 60);
        assert_eq!(with("max-age=99999999999999999999999"), 86_400);
        assert_eq!(with("public"), 1800);
    }

    #[test]
    fn loopback_and_names_are_no_location() {
        for location in [
            "http://[::1]/",
            "http://0.0.0.0/",
            "http://2130706433/",
            "http://tv.local/",
            "https://10.0.0.3/",
        ] {
            assert!(!valid_location(location), "{location}");
        }
        assert!(valid_location("http://[2001:db8::1]:80/d.xml"));
    }

    #[test]
    fn searches_name_their_target() {
        let group = "239.255.255.250:1900".parse().unwrap();
        let request = search_request(group, "urn:x");
        assert!(request.starts_with("M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\n"));
        assert!(request.contains("\r\nST: urn:x\r\n") && request.ends_with("\r\n\r\n"));
    }
}
