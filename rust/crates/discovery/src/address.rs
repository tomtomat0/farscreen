//! What people type or paste as the address of a receiver.

use farscreen_core::Result;
use farscreen_model::{ErrorCode, FarscreenError};
use std::net::IpAddr;
use url::{Host, Url};

fn bad() -> FarscreenError {
    FarscreenError::new(
        ErrorCode::Invalid,
        "Enter an IP address such as 192.168.1.20 or a device name.",
    )
}

fn has_scheme(text: &str) -> bool {
    let Some((scheme, _)) = text.split_once("://") else {
        return false;
    };
    let mut chars = scheme.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
}

fn valid_name(host: &str) -> bool {
    let label_ok = |label: &str| {
        let edge = |c: char| c.is_ascii_alphanumeric() || c == '_';
        let (Some(first), Some(last)) = (label.chars().next(), label.chars().last()) else {
            return false;
        };
        edge(first) && edge(last) && label.chars().all(|c| edge(c) || c == '-')
    };
    host.len() <= 253 && host.split('.').all(label_ok)
}

/// Accepts an IP address, a host name, `host:port` or a URL, and returns the host in lower case
/// without brackets or a trailing dot.
pub fn parse_address(input: &str) -> Result<String> {
    let text = input.trim();
    if text.is_empty() || text.chars().count() > 300 {
        return Err(bad());
    }
    if let Ok(ip) = text.parse::<IpAddr>() {
        return Ok(ip.to_string());
    }
    // Any scheme is read as http, so that the host is parsed the same way.
    let rest = match text.split_once("://") {
        Some((_, rest)) if has_scheme(text) => rest,
        _ => text,
    };
    let url = Url::parse(&format!("http://{rest}")).map_err(|_| bad())?;
    match url.host() {
        Some(Host::Ipv4(a)) => Ok(a.to_string()),
        Some(Host::Ipv6(a)) => Ok(a.to_string()),
        Some(Host::Domain(name)) => {
            let name = name.strip_suffix('.').unwrap_or(name).to_lowercase();
            if valid_name(&name) {
                Ok(name)
            } else {
                Err(bad())
            }
        }
        None => Err(bad()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_are_read_as_people_type_them() {
        assert_eq!(
            parse_address("http://192.168.1.4:8008/path").unwrap(),
            "192.168.1.4"
        );
        assert_eq!(parse_address("[fe80::1]:80").unwrap(), "fe80::1");
        assert_eq!(
            parse_address("Living-Room.local.").unwrap(),
            "living-room.local"
        );
        assert_eq!(parse_address(" tv.lan:8009 ").unwrap(), "tv.lan");
        assert_eq!(parse_address("rtsp://10.0.0.2:7000").unwrap(), "10.0.0.2");
        assert_eq!(parse_address("10.0.0.9").unwrap(), "10.0.0.9");
        for bad in ["", "   ", "two words", "http://", "-x-", "a..b"] {
            let error = parse_address(bad).unwrap_err();
            assert_eq!(error.code, ErrorCode::Invalid, "{bad:?}");
        }
        assert!(parse_address(&"a".repeat(301)).is_err());
    }
}
