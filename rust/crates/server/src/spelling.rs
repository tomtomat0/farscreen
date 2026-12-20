//! How header names are written on the wire.
//!
//! `HeaderMap` keeps names in lower case. Node wrote them as the TypeScript spelled them, and DLNA
//! TVs may compare `contentFeatures.dlna.org` and `transferMode.dlna.org` letter by letter.
//! hyper's `title_case_headers` alone would send `Etag` and `Contentfeatures.dlna.org`.
//!
//! hyper writes a response's names in the case found in its `HeaderCaseMap` extension, and in
//! title case for names missing there. That type is private to hyper, but hyper fills one for
//! every request it parses with `preserve_header_case`. So [`spellings`] hands hyper one request
//! whose names are spelled as Node sent them and keeps its extensions. Every response gets a copy.

use bytes::Bytes;
use http::Extensions;
use http_body_util::Empty;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use std::cell::RefCell;
use std::convert::Infallible;
use std::rc::Rc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Every header name that the TypeScript sent, as it spelled it. Others go out in title case.
pub const NODE_SPELLINGS: &[&str] = &[
    "Accept-Ranges",
    "Access-Control-Allow-Headers",
    "Access-Control-Allow-Methods",
    "Access-Control-Allow-Origin",
    "Access-Control-Expose-Headers",
    "Access-Control-Max-Age",
    "Allow",
    "Cache-Control",
    "Connection",
    "Content-Length",
    "Content-Range",
    "Content-Security-Policy",
    "Content-Type",
    "Date",
    "ETag",
    "Keep-Alive",
    "Last-Modified",
    "Location",
    "Referrer-Policy",
    "Retry-After",
    "Sec-WebSocket-Accept",
    "Upgrade",
    "X-Content-Type-Options",
    "X-Frame-Options",
    "contentFeatures.dlna.org",
    "transferMode.dlna.org",
];

/// Extensions with the spellings of [`NODE_SPELLINGS`], to copy into every response. Empty, which
/// means title case for all, if hyper does not take the request.
pub async fn spellings() -> Extensions {
    let mut request = String::from("GET / HTTP/1.1\r\nHost: x\r\n");
    for name in NODE_SPELLINGS {
        // Values that make hyper end the connection after one answer and read no body.
        let value = match name.to_ascii_lowercase().as_str() {
            "connection" => "close",
            "content-length" => "0",
            _ => "x",
        };
        request += &format!("{name}: {value}\r\n");
    }
    request += "\r\n";

    let found = Rc::new(RefCell::new(None));
    let (mut client, server) = tokio::io::duplex(64 * 1024);
    let service = service_fn({
        let found = found.clone();
        move |request: Request<hyper::body::Incoming>| {
            let mut extensions = request.extensions().clone();
            // Our `Upgrade` line made hyper offer an upgrade, which no response should carry.
            extensions.remove::<hyper::upgrade::OnUpgrade>();
            *found.borrow_mut() = Some(extensions);
            async { Ok::<_, Infallible>(Response::new(Empty::<Bytes>::new())) }
        }
    });
    let mut builder = http1::Builder::new();
    builder.preserve_header_case(true);
    let connection = builder.serve_connection(TokioIo::new(server), service);
    let talk = async move {
        client.write_all(request.as_bytes()).await?;
        let mut answer = Vec::new();
        client.read_to_end(&mut answer).await.map(|_| answer)
    };
    let (served, answered) = tokio::join!(connection, talk);
    let failed = served.err().map(|e| e.to_string());
    if let Some(error) = failed.or(answered.err().map(|e| e.to_string())) {
        tracing::error!("header names fall back to title case: {error}");
    }
    found.take().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "local")]
    async fn hyper_keeps_the_spellings() {
        let extensions = spellings().await;
        assert_eq!(extensions.len(), 1, "one case map");
    }
}
