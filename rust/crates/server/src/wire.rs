//! Turns an [`HttpReply`] into what hyper sends, with the headers that Node added by itself.
//!
//! Node wrote the handler's headers in their order, then `Date`, then `Connection: keep-alive`
//! with `Keep-Alive: timeout=15` (or `Connection: close`), then `Content-Length` when the handler
//! gave none and the body had a length. hyper adds only `Date` and lengths, so the rest is done
//! here, and hyper's own date is switched off.

use bytes::Bytes;
use farscreen_core::{Body, ByteStream, HttpReply};
use http::header::{CONNECTION, CONTENT_LENGTH, DATE, HeaderName, HeaderValue};
use http::{Extensions, HeaderMap, Method, Response, StatusCode, Version};
use http_body::{Frame, SizeHint};
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::SystemTime;

/// Seconds that Node announced in `Keep-Alive`, the same as the idle limit of hyper here.
pub const KEEP_ALIVE_SECONDS: u64 = 15;

/// What hyper sends as a body.
pub enum WireBody {
    /// Its length is known even when empty, so that hyper writes `Content-Length` where the
    /// headers have it instead of at the end.
    Full(Option<Bytes>),
    /// `length` is `None` for live answers, which end with the connection.
    Stream {
        /// The pieces.
        data: ByteStream,
        /// Sent as `Content-Length` when known.
        length: Option<u64>,
    },
}

impl WireBody {
    /// An empty body.
    pub fn empty() -> Self {
        Self::Full(Some(Bytes::new()))
    }
}

impl http_body::Body for WireBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, io::Error>>> {
        match self.get_mut() {
            Self::Full(data) => Poll::Ready(
                data.take()
                    .filter(|d| !d.is_empty())
                    .map(|d| Ok(Frame::data(d))),
            ),
            Self::Stream { data, .. } => data
                .as_mut()
                .poll_next(cx)
                .map(|item| item.map(|r| r.map(Frame::data))),
        }
    }

    fn size_hint(&self) -> SizeHint {
        match self {
            Self::Full(data) => SizeHint::with_exact(data.as_ref().map_or(0, |d| d.len() as u64)),
            Self::Stream {
                length: Some(length),
                ..
            } => SizeHint::with_exact(*length),
            Self::Stream { length: None, .. } => SizeHint::default(),
        }
    }
}

/// What the request said about the connection.
#[derive(Debug, Clone, Copy)]
pub struct Asked {
    /// HEAD: the answer gets no body.
    pub method_is_head: bool,
    /// The version of the request.
    pub version: Version,
    /// `Connection: close` in HTTP/1.1, or no `keep-alive` in HTTP/1.0.
    pub close: bool,
}

impl Asked {
    /// Reads what matters from a request.
    pub fn of(method: &Method, version: Version, headers: &HeaderMap) -> Self {
        let tokens = |token: &str| connection_has(headers, token);
        let close = if version == Version::HTTP_11 {
            tokens("close")
        } else {
            !tokens("keep-alive")
        };
        Self {
            method_is_head: method == Method::HEAD,
            version,
            close,
        }
    }
}

/// Whether the `Connection` headers name `token`, compared without case.
pub fn connection_has(headers: &HeaderMap, token: &str) -> bool {
    let values = headers.get_all(CONNECTION).iter();
    let mut words = values
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','));
    words.any(|w| w.trim().eq_ignore_ascii_case(token))
}

/// A finished response, and whether its first line must be corrected to HTTP/1.1.
pub struct Wire {
    /// What hyper sends.
    pub response: Response<WireBody>,
    /// The socket must write `HTTP/1.1` in place of hyper's `HTTP/1.0`.
    pub patch: bool,
}

/// Builds the response as Node would have sent it. `first` are headers that Node set before the
/// handler wrote its own (the CORS headers of media paths); the handler's values replace theirs in
/// place, as `writeHead` did.
pub fn finish(reply: HttpReply, asked: Asked, first: &HeaderMap, spellings: &Extensions) -> Wire {
    let HttpReply {
        status,
        headers: own,
        body,
    } = reply;
    let mut headers = first.clone();
    for name in own.keys() {
        let mut values = own.get_all(name).iter();
        if let Some(value) = values.next() {
            headers.insert(name.clone(), value.clone());
        }
        for value in values {
            headers.append(name.clone(), value.clone());
        }
    }
    let live = matches!(body, Body::Live(_));
    let (body, length) = match body {
        Body::Empty => (WireBody::empty(), None),
        Body::Full(data) => {
            let length = data.len() as u64;
            (WireBody::Full(Some(data)), Some(length))
        }
        Body::Sized { length, data } => (
            WireBody::Stream {
                data,
                length: Some(length),
            },
            Some(length),
        ),
        Body::Live(data) => (WireBody::Stream { data, length: None }, None),
    };
    let body = if asked.method_is_head {
        WireBody::empty()
    } else {
        body
    };
    // A wrong length would make hyper stop with a panic in debug builds, or cut the answer.
    if let Some(length) = length
        && headers.contains_key(CONTENT_LENGTH)
    {
        headers.insert(CONTENT_LENGTH, HeaderValue::from(length));
    }
    if !headers.contains_key(DATE) {
        headers.insert(DATE, http_date());
    }
    if !headers.contains_key(CONNECTION) {
        let keep = !asked.close && !live && (asked.version == Version::HTTP_11 || length.is_some());
        if keep {
            headers.insert(CONNECTION, HeaderValue::from_static("keep-alive"));
            let timeout = HeaderValue::from_str(&format!("timeout={KEEP_ALIVE_SECONDS}"));
            if let Ok(timeout) = timeout {
                headers.insert(HeaderName::from_static("keep-alive"), timeout);
            }
        } else {
            headers.insert(CONNECTION, HeaderValue::from_static("close"));
        }
    }
    let bodiless = status.is_informational()
        || status == StatusCode::NO_CONTENT
        || status == StatusCode::NOT_MODIFIED;
    if let Some(length) = length
        && !bodiless
        && !headers.contains_key(CONTENT_LENGTH)
    {
        headers.insert(CONTENT_LENGTH, HeaderValue::from(length));
    }
    let patch = (live && !asked.method_is_head) || asked.version == Version::HTTP_10;
    let mut response = Response::new(body);
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    *response.extensions_mut() = spellings.clone();
    if live && !asked.method_is_head {
        // hyper leaves out chunked encoding only for 1.0; the socket writes 1.1 instead.
        *response.version_mut() = Version::HTTP_10;
    }
    Wire { response, patch }
}

/// An answer that bypasses Node's additions, for refused WebSocket upgrades.
pub fn bare(status: StatusCode, headers: HeaderMap, spellings: &Extensions) -> Response<WireBody> {
    let mut response = Response::new(WireBody::empty());
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    *response.extensions_mut() = spellings.clone();
    response
}

/// The current time as `Date` wants it, like JavaScript's `toUTCString`.
pub fn http_date() -> HeaderValue {
    let text = httpdate::fmt_http_date(SystemTime::now());
    HeaderValue::from_str(&text)
        .unwrap_or(HeaderValue::from_static("Thu, 01 Jan 1970 00:00:00 GMT"))
}
