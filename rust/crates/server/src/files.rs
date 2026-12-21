//! Serves one byte source (file or bytes) with conditional requests, ranges and HEAD, and keeps
//! the table of published resources behind unguessable tokens.

use crate::range::{Wanted, if_range_matches, none_match_hits, parse_range, safe_url_name};
use bytes::Bytes;
use farscreen_core::{
    Body, ByteStream, HttpReply, HttpRequest, Lease, PublishOptions, Published, ids,
};
use http::header::{self, HeaderName, HeaderValue};
use http::{HeaderMap, Method, StatusCode};
use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// Files are read in pieces of this size, with one piece read ahead.
const PIECE: usize = 256 * 1024;

/// Headers that Node set on every answer of `/media`, `/sub`, `/live` and `/hls` before the
/// handler wrote its own.
pub fn cors_headers() -> HeaderMap {
    headers(&[
        ("access-control-allow-origin", "*"),
        ("access-control-allow-methods", "GET, HEAD, OPTIONS"),
        (
            "access-control-allow-headers",
            "Range, Content-Type, If-Range, If-None-Match, Accept-Encoding",
        ),
        (
            "access-control-expose-headers",
            "Content-Length, Content-Range, Accept-Ranges, Content-Type, ETag",
        ),
        ("access-control-max-age", "600"),
    ])
}

/// Published files share the origin of our pages (and the phone's stored key). A file that a
/// browser renders as a document, such as an SVG opened in its own tab, must not run scripts
/// there. Only `sandbox`: stricter fetch rules would stop some browsers from showing such a file.
const SANDBOX: (&str, &str) = ("content-security-policy", "sandbox");

/// A header map from fixed names and values.
pub fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in pairs {
        map.append(
            HeaderName::from_static(name),
            HeaderValue::from_static(value),
        );
    }
    map
}

/// A short text answer, as `sendText` made it. `extra` comes last and replaces earlier values.
pub fn text_reply(status: StatusCode, text: &str, extra: HeaderMap) -> HttpReply {
    let data = Bytes::from(format!("{text}\n"));
    let mut map = headers(&[
        ("content-type", "text/plain; charset=utf-8"),
        ("content-length", "0"),
        ("cache-control", "no-store"),
        ("x-content-type-options", "nosniff"),
    ]);
    map.insert(header::CONTENT_LENGTH, HeaderValue::from(data.len()));
    merge(&mut map, extra);
    let mut reply = HttpReply::new(status, Body::Full(data));
    reply.headers = map;
    reply
}

/// The answer to OPTIONS on a resource.
pub fn options_reply() -> HttpReply {
    let mut reply = HttpReply::new(StatusCode::NO_CONTENT, Body::Empty);
    reply.headers = headers(&[("allow", "GET, HEAD, OPTIONS")]);
    reply
}

/// 405 with the methods that work.
pub fn method_not_allowed() -> HttpReply {
    let allow = headers(&[("allow", "GET, HEAD, OPTIONS")]);
    text_reply(StatusCode::METHOD_NOT_ALLOWED, "Method not allowed", allow)
}

/// Puts `extra` into `map`: a name already there keeps its place and takes the new value.
pub fn merge(map: &mut HeaderMap, extra: HeaderMap) {
    let mut last = None;
    for (name, value) in extra {
        match name {
            Some(name) => {
                map.insert(name.clone(), value);
                last = Some(name);
            }
            None => {
                if let Some(name) = &last {
                    map.append(name.clone(), value);
                }
            }
        }
    }
}

/// One thing that can be served.
pub struct Source {
    pub size: u64,
    pub modified_ms: u64,
    pub mime: HeaderValue,
    pub etag: String,
    pub content: Content,
}

/// Where the bytes of a [`Source`] are.
pub enum Content {
    Bytes(Bytes),
    File(PathBuf),
}

impl Source {
    fn open(&self, start: u64, length: u64, cut: CancellationToken) -> ByteStream {
        match &self.content {
            Content::Bytes(data) => {
                let (start, end) = (start as usize, (start + length) as usize);
                let part = data.slice(start..end.min(data.len()));
                Box::pin(futures_util::stream::iter([Ok(part)]))
            }
            Content::File(path) => file_stream(path.clone(), start, length, cut),
        }
    }
}

/// Answers GET and HEAD (with Range) and refuses other methods, as `serveBody` did. `extra` comes
/// after the validators.
pub fn serve(
    request: &HttpRequest,
    source: &Source,
    extra: HeaderMap,
    cut: CancellationToken,
) -> HttpReply {
    let get = request.method == Method::GET;
    if !get && request.method != Method::HEAD {
        return method_not_allowed();
    }
    let header = |name| {
        request
            .headers
            .get(name)
            .and_then(|v: &HeaderValue| v.to_str().ok())
    };
    let modified = UNIX_EPOCH + Duration::from_millis(source.modified_ms);
    let mut base = HeaderMap::new();
    base.insert(header::CONTENT_TYPE, source.mime.clone());
    base.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    insert_text(&mut base, header::ETAG, &source.etag);
    insert_text(
        &mut base,
        header::LAST_MODIFIED,
        &httpdate::fmt_http_date(modified),
    );
    base.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    merge(&mut base, extra.clone());
    if none_match_hits(header(header::IF_NONE_MATCH), &source.etag) {
        // Not `remove`: it moves the last header into the gap, and Node kept the order.
        let mut rest = HeaderMap::new();
        for (name, value) in base.iter().filter(|(n, _)| *n != header::CONTENT_TYPE) {
            rest.append(name.clone(), value.clone());
        }
        let mut reply = HttpReply::new(StatusCode::NOT_MODIFIED, Body::Empty);
        reply.headers = rest;
        return reply;
    }
    // Ranges are defined for GET only; HEAD always describes the whole file.
    let ranged =
        get && if_range_matches(header(header::IF_RANGE), &source.etag, source.modified_ms);
    let wanted = match ranged {
        true => parse_range(header(header::RANGE), source.size),
        false => Wanted::Whole,
    };
    let (start, end) = match wanted {
        Wanted::Unsatisfiable => {
            let mut more = extra;
            more.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
            insert_text(
                &mut more,
                header::CONTENT_RANGE,
                &format!("bytes */{}", source.size),
            );
            return text_reply(
                StatusCode::RANGE_NOT_SATISFIABLE,
                "Range not satisfiable",
                more,
            );
        }
        Wanted::Part { start, end } => (start, end),
        Wanted::Whole => (0, source.size.saturating_sub(1)),
    };
    let length = if source.size == 0 { 0 } else { end - start + 1 };
    base.insert(header::CONTENT_LENGTH, HeaderValue::from(length));
    let status = match wanted {
        Wanted::Part { .. } => {
            let range = format!("bytes {start}-{end}/{}", source.size);
            insert_text(&mut base, header::CONTENT_RANGE, &range);
            StatusCode::PARTIAL_CONTENT
        }
        _ => StatusCode::OK,
    };
    let body = if !get || length == 0 {
        Body::Empty
    } else {
        Body::Sized {
            length,
            data: source.open(start, length, cut),
        }
    };
    let mut reply = HttpReply::new(status, body);
    reply.headers = base;
    reply
}

fn insert_text(map: &mut HeaderMap, name: HeaderName, value: &str) {
    if let Ok(value) = HeaderValue::from_str(value) {
        map.insert(name, value);
    }
}

/// Reads `length` bytes from `start` on the blocking pool, one piece ahead of the reader. Ends with
/// an error when `cut` fires, so that hyper cuts the connection.
fn file_stream(path: PathBuf, start: u64, length: u64, cut: CancellationToken) -> ByteStream {
    struct Reader {
        next: Option<JoinHandle<io::Result<(File, Bytes)>>>,
        left: u64,
        cut: CancellationToken,
    }
    fn read_piece(
        file: Option<File>,
        path: PathBuf,
        start: u64,
        wanted: u64,
    ) -> JoinHandle<io::Result<(File, Bytes)>> {
        tokio::task::spawn_blocking(move || {
            let mut file = match file {
                Some(file) => file,
                None => {
                    let mut file = File::open(&path)?;
                    file.seek(SeekFrom::Start(start))?;
                    file
                }
            };
            let mut piece = vec![0; wanted.min(PIECE as u64) as usize];
            let mut filled = 0;
            while filled < piece.len() {
                match file.read(&mut piece[filled..])? {
                    0 => break,
                    n => filled += n,
                }
            }
            if filled == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the file got shorter",
                ));
            }
            piece.truncate(filled);
            Ok((file, Bytes::from(piece)))
        })
    }
    let first = Reader {
        next: Some(read_piece(None, path.clone(), start, length)),
        left: length,
        cut,
    };
    Box::pin(futures_util::stream::unfold(first, move |mut reader| {
        let path = path.clone();
        async move {
            let next = reader.next.take()?;
            let done = tokio::select! {
                _ = reader.cut.cancelled() => Err(io::Error::other("the file was withdrawn")),
                done = next => done.unwrap_or_else(|e| Err(io::Error::other(e))),
            };
            match done {
                Ok((file, piece)) => {
                    reader.left = reader.left.saturating_sub(piece.len() as u64);
                    if reader.left > 0 {
                        reader.next = Some(read_piece(Some(file), path, 0, reader.left));
                    }
                    Some((Ok(piece), reader))
                }
                Err(error) => Some((Err(error), reader)),
            }
        }
    }))
}

/// Reads size and time of a file; `None` when it is gone or not a file.
fn file_source(path: &Path, mime: HeaderValue) -> Option<Source> {
    let info = std::fs::metadata(path).ok().filter(|m| m.is_file())?;
    let modified = info.modified().unwrap_or(UNIX_EPOCH);
    let modified_ms = modified
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    let etag = format!("\"{}-{}\"", base36(info.len()), base36(modified_ms));
    Some(Source {
        size: info.len(),
        modified_ms,
        mime,
        etag,
        content: Content::File(path.to_owned()),
    })
}

fn base36(mut n: u64) -> String {
    let digits = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut out = Vec::new();
    loop {
        out.push(digits[(n % 36) as usize]);
        n /= 36;
        if n == 0 {
            break;
        }
    }
    out.reverse();
    String::from_utf8(out).unwrap_or_default()
}

enum Item {
    File(PathBuf),
    Bytes(Rc<Source>),
}

struct Entry {
    item: Item,
    mime: HeaderValue,
    headers: HeaderMap,
    cut: CancellationToken,
}

/// Published files and documents, looked up by the token in the URL only.
#[derive(Default)]
pub struct PublishedFiles {
    items: RefCell<HashMap<String, Entry>>,
}

impl PublishedFiles {
    /// Publishes a file under the name of `options`, or its own.
    pub fn add_file(self: &Rc<Self>, path: &Path, options: PublishOptions) -> Published {
        let own = path.file_name().map(|n| n.to_string_lossy().into_owned());
        let name = safe_url_name(
            options.name.as_deref().or(own.as_deref()).unwrap_or(""),
            "file",
        );
        let mime = mime_value(&options.mime);
        self.add(name, Item::File(path.to_owned()), mime, options)
    }

    /// Publishes bytes; text gets `charset=utf-8` unless it names a charset.
    pub fn add_bytes(self: &Rc<Self>, data: Bytes, options: PublishOptions) -> Published {
        let mut mime = options.mime.clone();
        if mime.starts_with("text/") && !mime.to_ascii_lowercase().contains("charset=") {
            mime += "; charset=utf-8";
        }
        let mime = mime_value(&mime);
        let source = Source {
            size: data.len() as u64,
            modified_ms: now_ms(),
            mime: mime.clone(),
            etag: format!("\"{}\"", ids::random_id(9)),
            content: Content::Bytes(data),
        };
        let name = safe_url_name(options.name.as_deref().unwrap_or(""), "file");
        self.add(name, Item::Bytes(Rc::new(source)), mime, options)
    }

    fn add(
        self: &Rc<Self>,
        name: String,
        item: Item,
        mime: HeaderValue,
        options: PublishOptions,
    ) -> Published {
        let token = ids::random_id(18);
        let vtt = options.mime.starts_with("text/vtt");
        let path = match vtt {
            true => format!("/sub/{token}.vtt"),
            false => format!("/media/{token}/{name}"),
        };
        let entry = Entry {
            item,
            mime,
            headers: options.headers,
            cut: CancellationToken::new(),
        };
        self.items.borrow_mut().insert(token.clone(), entry);
        let files = Rc::downgrade(self);
        let lease = Lease::new(move || {
            let Some(files) = files.upgrade() else { return };
            let entry = files.items.borrow_mut().remove(&token);
            if let Some(entry) = entry {
                entry.cut.cancel();
            }
        });
        Published { path, lease }
    }

    /// Answers a request for `/media/...` or `/sub/...`.
    pub async fn handle(&self, request: &HttpRequest, path: &str) -> HttpReply {
        let found = token_of(path).and_then(|token| {
            let items = self.items.borrow();
            let entry = items.get(token)?;
            let item = match &entry.item {
                Item::File(path) => Item::File(path.clone()),
                Item::Bytes(source) => Item::Bytes(source.clone()),
            };
            Some((
                item,
                entry.mime.clone(),
                entry.headers.clone(),
                entry.cut.clone(),
            ))
        });
        let Some((item, mime, mut extra, cut)) = found else {
            return text_reply(StatusCode::NOT_FOUND, "Not found", HeaderMap::new());
        };
        if request.method == Method::OPTIONS {
            return options_reply();
        }
        let source = match item {
            Item::Bytes(source) => Some(source),
            Item::File(path) => {
                let read = farscreen_core::blocking(move || Ok(file_source(&path, mime))).await;
                read.ok().flatten().map(Rc::new)
            }
        };
        if cut.is_cancelled() {
            return text_reply(StatusCode::NOT_FOUND, "Not found", HeaderMap::new());
        }
        let Some(source) = source else {
            let text = "The file is no longer available";
            return text_reply(StatusCode::NOT_FOUND, text, HeaderMap::new());
        };
        extra.insert(
            HeaderName::from_static(SANDBOX.0),
            HeaderValue::from_static(SANDBOX.1),
        );
        serve(request, &source, extra, cut)
    }
}

/// The token of `/media/<token>[/<name>]` or `/sub/<token>.vtt`. The name after the token is
/// decoration: some players re-encode it.
fn token_of(path: &str) -> Option<&str> {
    let is_token = |t: &str| {
        (20..=40).contains(&t.len())
            && t.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    };
    if let Some(rest) = path.strip_prefix("/media/") {
        let (token, name) = rest.split_once('/').unwrap_or((rest, ""));
        return (is_token(token) && !name.contains('/')).then_some(token);
    }
    let token = path.strip_prefix("/sub/")?.strip_suffix(".vtt")?;
    is_token(token).then_some(token)
}

fn mime_value(mime: &str) -> HeaderValue {
    HeaderValue::from_str(mime).unwrap_or_else(|_| {
        tracing::error!("a published file has an unusable type; it is sent as bytes");
        HeaderValue::from_static("application/octet-stream")
    })
}

fn now_ms() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |d| d.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_found_in_both_forms() {
        let token = "abcdefghijklmnopqrstuvwx";
        assert_eq!(token_of(&format!("/media/{token}/x.mp4")), Some(token));
        assert_eq!(token_of(&format!("/media/{token}")), Some(token));
        assert_eq!(token_of(&format!("/sub/{token}.vtt")), Some(token));
        assert_eq!(token_of(&format!("/media/{token}/a/b")), None);
        assert_eq!(token_of("/media/short/x"), None);
        assert_eq!(base36(0), "0");
        assert_eq!(base36(1000), "rs");
    }
}
