//! Address and header checks that keep other web sites from talking to the local server.
//!
//! A browser on this network could be lured to a page whose host name resolves to our address
//! ("DNS rebinding"). Such requests carry that name in the Host header, so control endpoints only
//! accept IP literals and localhost there, and WebSocket upgrades must come from our own pages.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// An IPv4 address that arrived as IPv6 (`::ffff:a.b.c.d`) becomes plain IPv4.
pub fn normalize_address(address: IpAddr) -> IpAddr {
    address.to_canonical()
}

/// 127.0.0.0/8 and ::1, also in their IPv4-mapped form.
pub fn is_loopback(address: IpAddr) -> bool {
    normalize_address(address).is_loopback()
}

/// Splits `host[:port]` into a lower-case host and the port, `80` when there is none. `None` when
/// the header is not a plain authority.
pub fn parse_host(header: &str) -> Option<(String, String)> {
    if header.len() > 255 {
        return None;
    }
    let text = header.trim();
    let (host, rest) = if text.starts_with('[') {
        let end = text.find(']')?;
        let inner = &text[1..end];
        let allowed = |c: char| c.is_ascii_hexdigit() || c == ':' || c == '.';
        if inner.is_empty() || !inner.chars().all(allowed) {
            return None;
        }
        (&text[..=end], &text[end + 1..])
    } else {
        let end = text.find(':').unwrap_or(text.len());
        let host = &text[..end];
        let allowed = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
        if host.is_empty() || !host.chars().all(allowed) {
            return None;
        }
        (host, &text[end..])
    };
    let port = match rest.strip_prefix(':') {
        None if rest.is_empty() => "80",
        Some(port) if (1..=5).contains(&port.len()) && port.bytes().all(|b| b.is_ascii_digit()) => {
            port
        }
        _ => return None,
    };
    Some((host.to_ascii_lowercase(), port.to_owned()))
}

/// True when the Host header names an IP literal or localhost.
pub fn is_trusted_host(header: Option<&str>) -> bool {
    let Some((host, _)) = header.and_then(parse_host) else {
        return false;
    };
    if host == "localhost" {
        return true;
    }
    match host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        Some(inner) => inner.parse::<Ipv6Addr>().is_ok(),
        // Rust refuses the forms Node's isIPv4 refuses: "1.2.3", "0x7f000001", "2130706433".
        None => host.parse::<Ipv4Addr>().is_ok(),
    }
}

/// True when a WebSocket upgrade comes from a page this server delivered: same scheme, host and
/// port as the Host header. Clients that are not browsers send no Origin and are accepted.
pub fn is_allowed_origin(origin: Option<&str>, host: Option<&str>) -> bool {
    if !is_trusted_host(host) {
        return false;
    }
    let Some(origin) = origin else {
        return true;
    };
    let origin = origin.trim();
    let Some(authority) = strip_prefix_ignore_case(origin, "http://") else {
        // 'null', https, extensions and so on.
        return false;
    };
    if authority.is_empty() || authority.contains('/') {
        return false;
    }
    match (parse_host(authority), host.and_then(parse_host)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

fn strip_prefix_ignore_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &text[prefix.len()..])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Ported from test/server/hub.test.ts, "host and origin rules".
    #[test]
    fn host_and_origin_rules() {
        for ok in [
            "192.168.1.4:4747",
            "192.168.1.4",
            "localhost:4747",
            "[::1]:4747",
            "LOCALHOST",
        ] {
            assert!(is_trusted_host(Some(ok)), "{ok}");
        }
        let bad = [
            "",
            "evil.example",
            "evil.example:4747",
            "1.2.3.4.nip.io",
            "192.168.1.4.evil.com",
            "1.2.3",
            "a@1.2.3.4",
            "0x7f000001",
            "2130706433",
        ];
        assert!(!is_trusted_host(None));
        for bad in bad {
            assert!(!is_trusted_host(Some(bad)), "{bad}");
        }
        let host = Some("192.168.1.4:4747");
        assert!(is_allowed_origin(None, host));
        assert!(is_allowed_origin(Some("http://192.168.1.4:4747"), host));
        assert!(is_allowed_origin(
            Some("http://192.168.1.4"),
            Some("192.168.1.4:80")
        ));
        for bad in [
            "null",
            "",
            "https://192.168.1.4:4747",
            "http://192.168.1.4:8080",
            "http://192.168.1.4",
            "http://evil.example",
            "http://192.168.1.4:4747/x",
            "file://",
        ] {
            assert!(!is_allowed_origin(Some(bad), host), "{bad}");
        }
        // Rebinding: origin and host agree, but on a foreign name.
        let evil = "evil.example:4747";
        assert!(!is_allowed_origin(
            Some("http://evil.example:4747"),
            Some(evil)
        ));
        let mapped: IpAddr = "::ffff:192.168.1.9".parse().unwrap();
        assert_eq!(normalize_address(mapped), IpAddr::from([192, 168, 1, 9]));
        assert!(is_loopback("::ffff:127.0.0.1".parse().unwrap()));
        assert!(!is_loopback(IpAddr::from([192, 168, 1, 9])));
    }
}
