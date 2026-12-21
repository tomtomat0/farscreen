//! Answers shared by the live endpoint and HLS.

use bytes::Bytes;
use farscreen_core::{Body, DlnaFeatures, HttpReply, HttpRequest};
use http::header::{self, HeaderMap, HeaderName, HeaderValue};
use http::{Method, StatusCode};
use std::net::IpAddr;

/// Who asked, with IPv4 addresses in IPv6 form shortened.
pub fn peer_address(request: &HttpRequest) -> IpAddr {
    request.remote.ip().to_canonical()
}

/// Adds a header whose value is known to be valid.
pub fn put(headers: &mut HeaderMap, name: impl header::IntoHeaderName, value: &str) {
    if let Ok(value) = HeaderValue::from_str(value) {
        headers.insert(name, value);
    }
}

/// Headers of every answer about live content.
pub fn common_headers(request: &HttpRequest) -> HeaderMap {
    let mut headers = HeaderMap::new();
    put(&mut headers, header::CACHE_CONTROL, "no-cache, no-store");
    put(&mut headers, header::ACCESS_CONTROL_ALLOW_ORIGIN, "*");
    put(
        &mut headers,
        header::ACCESS_CONTROL_EXPOSE_HEADERS,
        "Content-Length, Content-Range",
    );
    let asks = |name: &str| request.headers.contains_key(name);
    if asks("transfermode.dlna.org") || asks("getcontentfeatures.dlna.org") {
        put(
            &mut headers,
            HeaderName::from_static("transfermode.dlna.org"),
            "Streaming",
        );
        // Live: not seekable, converted content, streaming transfer, moving start.
        let features = DlnaFeatures {
            live: true,
            ..DlnaFeatures::default()
        };
        put(
            &mut headers,
            HeaderName::from_static("contentfeatures.dlna.org"),
            &features.header(),
        );
    }
    headers
}

/// Answers OPTIONS and refuses methods other than GET and HEAD. `None` for GET and HEAD.
pub fn other_method(request: &HttpRequest) -> Option<HttpReply> {
    if request.method == Method::GET || request.method == Method::HEAD {
        return None;
    }
    let mut reply = HttpReply::new(StatusCode::METHOD_NOT_ALLOWED, Body::Empty);
    if request.method == Method::OPTIONS {
        reply.status = StatusCode::NO_CONTENT;
        let headers = &mut reply.headers;
        put(headers, header::ACCESS_CONTROL_ALLOW_ORIGIN, "*");
        put(
            headers,
            header::ACCESS_CONTROL_ALLOW_METHODS,
            "GET, HEAD, OPTIONS",
        );
        put(
            headers,
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            "Content-Type, Range, Accept-Encoding",
        );
        put(headers, header::ACCESS_CONTROL_MAX_AGE, "600");
    } else {
        put(&mut reply.headers, header::ALLOW, "GET, HEAD, OPTIONS");
    }
    Some(reply)
}

/// A status with the common headers and nothing else.
pub fn status(request: &HttpRequest, status: StatusCode) -> HttpReply {
    let mut reply = HttpReply::new(status, Body::Empty);
    reply.headers = common_headers(request);
    reply
}

/// Data in memory, with single byte ranges when `ranges`.
pub fn send_buffer(request: &HttpRequest, data: Bytes, mime: &str, ranges: bool) -> HttpReply {
    let mut headers = common_headers(request);
    put(&mut headers, header::CONTENT_TYPE, mime);
    let mut body = data.clone();
    let mut code = StatusCode::OK;
    if ranges {
        put(&mut headers, header::ACCEPT_RANGES, "bytes");
        let range = request.headers.get(header::RANGE);
        if let Some((from, to)) = range.and_then(|r| r.to_str().ok()).and_then(parse_range) {
            let len = data.len() as u64;
            let start = match from {
                Some(from) => from,
                None => len.saturating_sub(to.unwrap_or(0)),
            };
            let end = match (from, to) {
                (Some(_), Some(to)) => to.min(len.saturating_sub(1)),
                _ => len.saturating_sub(1),
            };
            if len == 0 || start > end || start >= len {
                put(
                    &mut headers,
                    header::CONTENT_RANGE,
                    &format!("bytes */{len}"),
                );
                let mut reply = HttpReply::new(StatusCode::RANGE_NOT_SATISFIABLE, Body::Empty);
                reply.headers = headers;
                return reply;
            }
            code = StatusCode::PARTIAL_CONTENT;
            let range = format!("bytes {start}-{end}/{len}");
            put(&mut headers, header::CONTENT_RANGE, &range);
            body = data.slice(start as usize..=end as usize);
        }
    }
    put(
        &mut headers,
        header::CONTENT_LENGTH,
        &body.len().to_string(),
    );
    let body = if request.method == Method::HEAD {
        Body::Empty
    } else {
        Body::Full(body)
    };
    let mut reply = HttpReply::new(code, body);
    reply.headers = headers;
    reply
}

/// `bytes=a-b`, `bytes=a-`, `bytes=-n`. Both parts empty is no range.
fn parse_range(text: &str) -> Option<(Option<u64>, Option<u64>)> {
    let (from, to) = text.strip_prefix("bytes=")?.split_once('-')?;
    let number = |part: &str| -> Option<Option<u64>> {
        if part.is_empty() {
            Some(None)
        } else if part.bytes().all(|b| b.is_ascii_digit()) {
            part.parse().ok().map(Some)
        } else {
            None
        }
    };
    let (from, to) = (number(from)?, number(to)?);
    (from.is_some() || to.is_some()).then_some((from, to))
}

/// The first number of `bytes=N-`, when the request asks to resume.
pub fn resume_offset(request: &HttpRequest) -> Option<u64> {
    let range = request.headers.get(header::RANGE)?.to_str().ok()?;
    let rest = range.strip_prefix("bytes=")?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() || !rest[digits.len()..].starts_with('-') {
        return None;
    }
    digits.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::parse_range;

    #[test]
    fn ranges() {
        assert_eq!(parse_range("bytes=0-1"), Some((Some(0), Some(1))));
        assert_eq!(parse_range("bytes=5-"), Some((Some(5), None)));
        assert_eq!(parse_range("bytes=-5"), Some((None, Some(5))));
        assert_eq!(parse_range("bytes=-"), None);
        assert_eq!(parse_range("bytes=1-2,4-5"), None);
        assert_eq!(parse_range("items=1-2"), None);
    }
}
