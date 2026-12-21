//! The bytes on the wire: header names as Node spelled them, Node's own headers, and live answers
//! without length and without chunks (ARCHITECTURE 4.2).

use super::{LOOPBACK, Rig, exchange, find, parse};
use bytes::Bytes;
use farscreen_core::{Body, DlnaFeatures, HttpHandler, HttpReply, HttpService, PublishOptions};
use farscreen_model::{ErrorCode, FarscreenError};
use http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use std::rc::Rc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// `size` bytes of a pattern that shows where a piece came from.
fn pattern(size: usize, seed: u8) -> Vec<u8> {
    (0..size).map(|i| (i % 251) as u8 ^ seed).collect()
}

/// Header names in order, and the values of those whose value does not change between runs.
fn names_and_values(head: &str) -> Vec<String> {
    let changing = ["date", "etag", "last-modified"];
    head.lines()
        .skip(1)
        .map(|line| {
            let (name, value) = line.split_once(": ").unwrap();
            match changing.contains(&name.to_ascii_lowercase().as_str()) {
                true => name.to_owned(),
                false => format!("{name}: {value}"),
            }
        })
        .collect()
}

/// A live route that sends `pieces` of 64 KB with `seed`, pausing between them.
fn live(pieces: usize, seed: u8) -> HttpHandler {
    Rc::new(move |_request| {
        let data = futures_util::stream::unfold(0, move |i| async move {
            if i == pieces {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
            let piece = pattern(64 * 1024, seed.wrapping_add(i as u8));
            Some((Ok(Bytes::from(piece)), i + 1))
        });
        let mut reply = HttpReply::new(StatusCode::OK, Body::Live(Box::pin(data)));
        let headers = [
            ("connection", "close"),
            ("content-type", "video/mp2t"),
            ("cache-control", "no-cache, no-store"),
            ("transfermode.dlna.org", "Streaming"),
        ];
        for (name, value) in headers {
            reply.headers.insert(
                HeaderName::from_static(name),
                HeaderValue::from_static(value),
            );
        }
        let features = HeaderValue::from_str(
            &DlnaFeatures {
                live: true,
                ..Default::default()
            }
            .header(),
        );
        reply.headers.insert(
            HeaderName::from_static("contentfeatures.dlna.org"),
            features.unwrap(),
        );
        reply.headers.insert(
            HeaderName::from_static("accept-ranges"),
            HeaderValue::from_static("none"),
        );
        Box::pin(async move { Ok(reply) })
    })
}

fn expected_live(pieces: usize, seed: u8) -> Vec<u8> {
    (0..pieces)
        .flat_map(|i| pattern(64 * 1024, seed.wrapping_add(i as u8)))
        .collect()
}

/// Names and order compared with what `src/main/server/files.ts` sent under Node 26 for the same
/// file (captured with a script against `PublishedFiles`, values that change left out).
#[tokio::test(flavor = "local")]
async fn header_names_are_spelled_as_node_wrote_them() {
    let rig = Rig::start(|_| {}).await;
    let file = rig.dir.path().join("film.mp4");
    std::fs::write(&file, pattern(1000, 0)).unwrap();
    let mut headers = HeaderMap::new();
    let features = DlnaFeatures {
        seekable: true,
        ..Default::default()
    }
    .header();
    let features = HeaderValue::from_str(&features).unwrap();
    headers.insert(
        HeaderName::from_static("contentfeatures.dlna.org"),
        features,
    );
    let mode = HeaderValue::from_static("Streaming");
    headers.insert(HeaderName::from_static("transfermode.dlna.org"), mode);
    let options = PublishOptions {
        mime: "video/mp4".into(),
        name: None,
        headers,
    };
    let published = rig.server.publish_file(&file, options);
    let request = format!("GET {} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n", published.path);
    let mut stream = TcpStream::connect((LOOPBACK, rig.port())).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut bytes = vec![0; 4096];
    let mut length = 0;
    while find(&bytes[..length], b"\r\n\r\n").is_none_or(|end| length < end + 4 + 1000) {
        length += stream.read(&mut bytes[length..]).await.unwrap();
    }
    let answer = parse(&bytes[..length], false);
    let expected = [
        "Access-Control-Allow-Origin: *",
        "Access-Control-Allow-Methods: GET, HEAD, OPTIONS",
        "Access-Control-Allow-Headers: Range, Content-Type, If-Range, If-None-Match, Accept-Encoding",
        "Access-Control-Expose-Headers: Content-Length, Content-Range, Accept-Ranges, Content-Type, ETag",
        "Access-Control-Max-Age: 600",
        "Content-Type: video/mp4",
        "Accept-Ranges: bytes",
        "ETag",
        "Last-Modified",
        "Cache-Control: no-cache",
        "contentFeatures.dlna.org: DLNA.ORG_OP=01;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01700000000000000000000000000000",
        "transferMode.dlna.org: Streaming",
        "Content-Security-Policy: sandbox",
        "Content-Length: 1000",
        "Date",
        "Connection: keep-alive",
        "Keep-Alive: timeout=15",
    ];
    assert!(
        answer.head.starts_with("HTTP/1.1 200 OK\r\n"),
        "{}",
        answer.head
    );
    assert_eq!(names_and_values(&answer.head), expected);
    assert_eq!(answer.body, pattern(1000, 0));
}

#[tokio::test(flavor = "local")]
async fn small_answers_carry_nodes_own_headers() {
    let rig = Rig::start(|_| {}).await;
    let bytes = exchange(
        rig.port(),
        b"GET /nothing HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
    )
    .await;
    let answer = parse(&bytes, false);
    assert!(
        answer.head.starts_with("HTTP/1.1 404 Not Found\r\n"),
        "{}",
        answer.head
    );
    let expected = [
        "Content-Type: text/plain; charset=utf-8",
        "Content-Length: 10",
        "Cache-Control: no-store",
        "X-Content-Type-Options: nosniff",
        "Date",
        "Connection: close",
    ];
    assert_eq!(names_and_values(&answer.head), expected);
    assert_eq!(answer.body, b"Not found\n");
    // HTTP/1.0 clients got HTTP/1.1 from Node too.
    let bytes = exchange(
        rig.port(),
        b"GET /api/info HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n",
    )
    .await;
    assert!(
        bytes.starts_with(b"HTTP/1.1 200 OK\r\n"),
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    assert!(find(&bytes, b"\r\nConnection: close\r\n").is_some());
}

#[tokio::test(flavor = "local")]
async fn a_live_answer_has_no_length_and_no_chunks() {
    let rig = Rig::start(|_| {}).await;
    let _route = rig.server.route("/live/", live(8, 3));
    let bytes = exchange(
        rig.port(),
        b"GET /live/a HTTP/1.1\r\nHost: 127.0.0.1\r\ntransferMode.dlna.org: Streaming\r\n\r\n",
    )
    .await;
    let answer = parse(&bytes, false);
    assert!(
        answer.head.starts_with("HTTP/1.1 200 OK\r\n"),
        "{}",
        answer.head
    );
    // Node set the CORS headers of media paths first, then the live handler its own.
    let expected = [
        "Access-Control-Allow-Origin: *",
        "Access-Control-Allow-Methods: GET, HEAD, OPTIONS",
        "Access-Control-Allow-Headers: Range, Content-Type, If-Range, If-None-Match, Accept-Encoding",
        "Access-Control-Expose-Headers: Content-Length, Content-Range, Accept-Ranges, Content-Type, ETag",
        "Access-Control-Max-Age: 600",
        "Connection: close",
        "Content-Type: video/mp2t",
        "Cache-Control: no-cache, no-store",
        "transferMode.dlna.org: Streaming",
        "contentFeatures.dlna.org: DLNA.ORG_OP=00;DLNA.ORG_CI=1;DLNA.ORG_FLAGS=09500000000000000000000000000000",
        "Accept-Ranges: none",
        "Date",
    ];
    assert_eq!(names_and_values(&answer.head), expected);
    assert_eq!(answer.body, expected_live(8, 3));

    // HEAD describes it without a body.
    let bytes = exchange(
        rig.port(),
        b"HEAD /live/a HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
    )
    .await;
    let answer = parse(&bytes, true);
    assert!(
        answer.head.starts_with("HTTP/1.1 200 OK\r\n"),
        "{}",
        answer.head
    );
    assert_eq!(answer.header("content-length"), None);
    assert_eq!(answer.header("transfer-encoding"), None);
    assert_eq!(find(&bytes, b"\r\n\r\n").unwrap() + 4, bytes.len());
}

/// The case ARCHITECTURE 4.2 asks for: an earlier answer above 1 MB on the same connection, read
/// slowly, then the live one. Its head must follow the last byte of the first body exactly.
#[tokio::test(flavor = "local")]
async fn a_live_answer_after_a_pipelined_large_answer_to_a_slow_reader() {
    let rig = Rig::start(|_| {}).await;
    let _route = rig.server.route("/live/", live(64, 9));
    let first = pattern(3 * 1024 * 1024 / 2, 1);
    let file = rig.dir.path().join("large.bin");
    std::fs::write(&file, &first).unwrap();
    let options = PublishOptions {
        mime: "application/octet-stream".into(),
        ..Default::default()
    };
    let published = rig.server.publish_file(&file, options);
    let requests = format!(
        "GET {} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\nGET /live/b HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
        published.path
    );
    let mut stream = slow_reader(rig.port()).await;
    stream.write_all(requests.as_bytes()).await.unwrap();
    let mut all = Vec::new();
    let mut piece = vec![0; 32 * 1024];
    // Slow until past the end of the first body, so that the server still holds its end when the
    // second request is answered.
    while all.len() < first.len() + 64 * 1024 {
        tokio::time::sleep(Duration::from_millis(1)).await;
        let n = stream.read(&mut piece).await.unwrap();
        assert!(n > 0, "ended early");
        all.extend_from_slice(&piece[..n]);
    }
    let rest = tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut all));
    rest.await.expect("the live answer ended").unwrap();

    let one = parse(&all, false);
    assert_eq!(one.status, 200);
    assert_eq!(one.body, first);
    let second = find(&all, b"\r\n\r\n").unwrap() + 4 + first.len();
    let two = parse(&all[second..], false);
    assert!(two.head.starts_with("HTTP/1.1 200 OK\r\n"), "{}", two.head);
    assert_eq!(two.header("transfer-encoding"), None);
    assert_eq!(two.header("content-length"), None);
    assert!(
        two.body == expected_live(64, 9),
        "live body differs: {} bytes",
        two.body.len()
    );
}

/// A client with a small receive buffer, so that the server's writes wait for it.
async fn slow_reader(port: u16) -> TcpStream {
    let socket = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
    socket.set_recv_buffer_size(8 * 1024).unwrap();
    let address = std::net::SocketAddr::new(LOOPBACK, port);
    socket.connect(&address.into()).unwrap();
    socket.set_nonblocking(true).unwrap();
    TcpStream::from_std(socket.into()).unwrap()
}

/// Throughput of one large file over loopback, fetched by Windows' curl in its own process so
/// that the client does not share the server's thread. Run by hand in a release build with
/// `--ignored --nocapture`; compare with `node/node-throughput.mts`, which serves
/// the same file through the TypeScript server to the same client.
#[tokio::test(flavor = "local")]
#[ignore = "measurement, run by hand"]
async fn throughput_of_one_large_file() {
    let rig = Rig::start(|_| {}).await;
    let size = 512 * 1024 * 1024;
    let file = rig.dir.path().join("huge.bin");
    std::fs::write(&file, vec![5; size]).unwrap();
    let options = PublishOptions {
        mime: "application/octet-stream".into(),
        ..Default::default()
    };
    let published = rig.server.publish_file(&file, options);
    let url = rig.url(&published.path);
    for round in 0..3 {
        let out = tokio::process::Command::new("C:/Windows/System32/curl.exe")
            .args([
                "-s",
                "-o",
                "NUL",
                "-w",
                "%{size_download} %{time_total}",
                &url,
            ])
            .output()
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let (bytes, seconds) = text.split_once(' ').unwrap();
        let (bytes, seconds): (f64, f64) = (bytes.parse().unwrap(), seconds.parse().unwrap());
        let rate = bytes / seconds / 1e6;
        println!("round {round}: {bytes} bytes in {seconds:.2} s, {rate:.0} MB/s");
    }
}

/// Writes `request` on a new connection and returns what arrived until the server closed or was
/// quiet for 300 ms, as the capture script did.
async fn quiet_exchange(port: u16, request: &str) -> Vec<u8> {
    let mut stream = TcpStream::connect((LOOPBACK, port)).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut all = Vec::new();
    let mut piece = vec![0; 64 * 1024];
    loop {
        let read = tokio::time::timeout(Duration::from_millis(300), stream.read(&mut piece));
        match read.await {
            Ok(Ok(n)) if n > 0 => all.extend_from_slice(&piece[..n]),
            _ => return all,
        }
    }
}

/// Head and start of the body, with what changes between runs masked as the capture script did.
fn masked(answer: &[u8]) -> (String, String) {
    let text: String = answer.iter().map(|&b| b as char).collect();
    let (head, body) = match text.find("\r\n\r\n") {
        Some(end) => (&text[..end], text[end + 4..].chars().take(80).collect()),
        None => (&text[..], String::new()),
    };
    let lines = head.split("\r\n").map(|line| {
        for name in ["Date", "ETag", "Last-Modified"] {
            if line.starts_with(&format!("{name}: ")) {
                let mask = match name {
                    "Date" => "<date>",
                    "ETag" => "<etag>",
                    _ => "<time>",
                };
                return format!("{name}: {mask}");
            }
        }
        line.to_owned()
    });
    let head = lines.collect::<Vec<_>>().join("\r\n");
    (mask_urls(&head), mask_urls(&body))
}

/// `:<port>/` for ports and `/media/<token>` for tokens.
fn mask_urls(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find(':') {
        out.push_str(&rest[..at]);
        let after = &rest[at + 1..];
        let digits = after.bytes().take_while(u8::is_ascii_digit).count();
        if (4..=5).contains(&digits) && after[digits..].starts_with('/') {
            out.push_str(":<port>");
            rest = &after[digits..];
        } else {
            out.push(':');
            rest = after;
        }
    }
    out.push_str(rest);
    let mut text = out;
    if let Some(at) = text.find("/media/") {
        let start = at + "/media/".len();
        let token = text[start..]
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
            .count();
        if (20..=40).contains(&token) {
            text.replace_range(start..start + token, "<token>");
        }
    }
    text
}

/// A live answer as `streams/live-http.ts` wrote it, with four bytes and an end after 50 ms.
fn node_like_live() -> HttpHandler {
    Rc::new(|_request| {
        let data = futures_util::stream::unfold(0, |i| async move {
            match i {
                0 => Some((Ok(Bytes::from_static(b"live")), 1)),
                _ => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    None
                }
            }
        });
        let mut reply = HttpReply::new(StatusCode::OK, Body::Live(Box::pin(data)));
        for (name, value) in [
            ("connection", "close"),
            ("content-type", "video/mp2t"),
            ("cache-control", "no-cache, no-store"),
            ("access-control-allow-origin", "*"),
            (
                "access-control-expose-headers",
                "Content-Length, Content-Range",
            ),
            ("accept-ranges", "none"),
        ] {
            reply.headers.insert(
                HeaderName::from_static(name),
                HeaderValue::from_static(value),
            );
        }
        Box::pin(async move { Ok(reply) })
    })
}

/// Every head compared byte for byte with what the TypeScript server sent under Node 26 for the
/// same requests (`node/heads.jsonl`, captured with `node/node-wire.mts` against `createRig`).
/// Only the date, the validators and the port and token in URLs are masked. Page ETags differ on
/// purpose: they come from SHA-256 now (ARCHITECTURE 4.1).
#[tokio::test(flavor = "local")]
async fn every_head_matches_node() {
    let rig = Rig::start(|_| {}).await;
    let port = rig.port();
    let file = rig.dir.path().join("clip.mp4");
    std::fs::write(&file, vec![7; 1000]).unwrap();
    let mut headers = HeaderMap::new();
    headers.insert(
        HeaderName::from_static("contentfeatures.dlna.org"),
        HeaderValue::from_static("DLNA.ORG_OP=01;DLNA.ORG_FLAGS=01700000000000000000000000000000"),
    );
    headers.insert(
        HeaderName::from_static("transfermode.dlna.org"),
        HeaderValue::from_static("Streaming"),
    );
    let media = rig.server.publish_file(
        &file,
        PublishOptions {
            mime: "video/mp4".into(),
            name: None,
            headers,
        },
    );
    let sub = rig.server.publish_bytes(
        Bytes::from_static(b"WEBVTT\n"),
        PublishOptions {
            mime: "text/vtt".into(),
            name: Some("s.vtt".into()),
            headers: HeaderMap::new(),
        },
    );
    let _live = rig.server.route("/live/", node_like_live());
    let _boom = rig.server.route(
        "/boom",
        Rc::new(|_| Box::pin(async { Err(FarscreenError::new(ErrorCode::Internal, "boom")) })),
    );

    let host = format!("Host: 127.0.0.1:{port}\r\n");
    let get = |path: &str, extra: &str, method: &str, version: &str| {
        format!("{method} {path} HTTP/{version}\r\n{host}{extra}\r\n")
    };
    let page = quiet_exchange(port, &get("/", "", "GET", "1.1")).await;
    let page = parse(&page, false);
    let etag = page.header("etag").unwrap().to_owned();
    let key = "dGhlIHNhbXBsZSBub25jZQ==";
    let upgrade = |origin: &str| {
        format!(
            "GET /ws HTTP/1.1\r\n{host}Upgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\nOrigin: {origin}\r\n\r\n"
        )
    };
    let long = format!("/{}", "a".repeat(5000));
    let cases = [
        ("page", get("/", "", "GET", "1.1")),
        ("page head", get("/", "", "HEAD", "1.1")),
        (
            "page 304",
            get("/", &format!("If-None-Match: {etag}\r\n"), "GET", "1.1"),
        ),
        (
            "page by name",
            format!("GET /remote HTTP/1.1\r\nHost: study-pc:{port}\r\n\r\n"),
        ),
        ("media", get(&media.path, "", "GET", "1.1")),
        ("media head", get(&media.path, "", "HEAD", "1.1")),
        (
            "media range",
            get(&media.path, "Range: bytes=10-19\r\n", "GET", "1.1"),
        ),
        (
            "media 416",
            get(&media.path, "Range: bytes=5000-\r\n", "GET", "1.1"),
        ),
        ("media options", get(&media.path, "", "OPTIONS", "1.1")),
        ("media post", get(&media.path, "", "POST", "1.1")),
        (
            "media gone",
            get("/media/abcdefghijklmnopqrstuvwx/x.mp4", "", "GET", "1.1"),
        ),
        ("sub", get(&sub.path, "", "GET", "1.1")),
        ("info", get("/api/info", "", "GET", "1.1")),
        (
            "info foreign",
            format!("GET /api/info HTTP/1.1\r\nHost: evil.example:{port}\r\n\r\n"),
        ),
        (
            "info close",
            get("/api/info", "Connection: close\r\n", "GET", "1.1"),
        ),
        ("info 1.0", get("/api/info", "", "GET", "1.0")),
        (
            "info 1.0 keep",
            get("/api/info", "Connection: keep-alive\r\n", "GET", "1.0"),
        ),
        ("not found", get("/nope", "", "GET", "1.1")),
        ("too long", get(&long, "", "GET", "1.1")),
        ("route throws", get("/boom", "", "GET", "1.1")),
        ("live", get("/live/x", "", "GET", "1.1")),
        ("live head", get("/live/x", "", "HEAD", "1.1")),
        ("ws foreign", upgrade("http://evil.example")),
        ("ws ok", upgrade(&format!("http://127.0.0.1:{port}"))),
        (
            "post body",
            format!("POST /api/info HTTP/1.1\r\n{host}Content-Length: 5\r\n\r\nhello"),
        ),
        (
            "huge head",
            get(
                "/",
                &format!("X-Big: {}\r\n", "x".repeat(17 * 1024)),
                "GET",
                "1.1",
            ),
        ),
        ("garbage", "NOT HTTP AT ALL\r\n\r\n".to_owned()),
    ];
    let golden: Vec<serde_json::Value> = include_str!("node/heads.jsonl")
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(golden.len(), cases.len());
    // Answers that differ on purpose. A request body gets 413 by the contract (Node ignored the
    // body and answered the method). hyper writes its own answer to a head it cannot parse, before
    // any of our code runs; Node's `clientError` handler sent 400 for both. No receiver sends such
    // requests.
    let known = [
        (
            "post body",
            "HTTP/1.1 413 Payload Too Large\r\nContent-Type: text/plain; charset=utf-8\r\n\
             Content-Length: 32\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n\
             Date: <date>\r\nConnection: close",
            "Request bodies are not accepted\n",
        ),
        (
            "huge head",
            "HTTP/1.1 431 Request Header Fields Too Large\r\nConnection: close\r\nContent-Length: 0",
            "",
        ),
        (
            "garbage",
            "HTTP/1.1 400 Bad Request\r\nConnection: close\r\nContent-Length: 0",
            "",
        ),
    ];
    let mut differences = Vec::new();
    for ((name, request), node) in cases.iter().zip(&golden) {
        assert_eq!(node["name"], *name);
        let (head, body) = masked(&quiet_exchange(port, request).await);
        let (node_head, node_body) = match known.iter().find(|k| k.0 == *name) {
            Some((_, head, body)) => ((*head).to_owned(), (*body).to_owned()),
            None => (
                node["head"].as_str().unwrap().to_owned(),
                mask_urls(node["body"].as_str().unwrap()),
            ),
        };
        if head != node_head || body != node_body {
            differences.push(format!(
                "## {name}\nNode:\n{node_head}\n{node_body:?}\nRust:\n{head}\n{body:?}"
            ));
        }
    }
    assert!(differences.is_empty(), "{}", differences.join("\n"));
}

/// An endless live route that has data whenever the server asks.
fn endless() -> HttpHandler {
    Rc::new(|_request| {
        let piece = Bytes::from(pattern(64 * 1024, 3));
        let data = futures_util::stream::repeat_with(move || Ok(piece.clone()));
        let reply = HttpReply::new(StatusCode::OK, Body::Live(Box::pin(data)));
        Box::pin(async move { Ok(reply) })
    })
}

/// Review of wave B2 (ARCHITECTURE 4.2, open in WP4): a live answer whose reader stopped reading
/// is cut after the limit, as the TypeScript destroyed it; one that reads slowly but steadily is
/// not.
#[tokio::test(flavor = "local")]
async fn a_live_reader_that_stops_reading_is_cut() {
    // Well above Windows' delayed acknowledgements, which can hold a window update for 200 ms.
    let rig = Rig::start(|o| o.http.live_stall = Duration::from_secs(1)).await;
    let _route = rig.server.route("/live/", endless());
    let request = b"GET /live/a HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n";

    let mut steady = slow_reader(rig.port()).await;
    steady.write_all(request).await.unwrap();
    let mut piece = vec![0; 8 * 1024];
    let started = tokio::time::Instant::now();
    while started.elapsed() < Duration::from_millis(1500) {
        tokio::time::sleep(Duration::from_millis(20)).await;
        let n = steady.read(&mut piece).await.unwrap();
        assert!(n > 0, "a steady reader was cut");
    }

    let mut stalled = slow_reader(rig.port()).await;
    stalled.write_all(request).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let mut rest = Vec::new();
    let ended = tokio::time::timeout(Duration::from_secs(3), stalled.read_to_end(&mut rest));
    assert!(
        ended.await.is_ok(),
        "a reader that stopped keeps its connection"
    );
    drop(steady);
}

/// Review of wave B2: the stall limit is for live answers only. A TV pauses a file by not
/// reading it, and Node never cut that.
#[tokio::test(flavor = "local")]
async fn a_file_reader_that_pauses_is_not_cut() {
    let rig = Rig::start(|o| o.http.live_stall = Duration::from_millis(300)).await;
    let content = pattern(4 * 1024 * 1024, 5);
    let file = rig.dir.path().join("paused.bin");
    std::fs::write(&file, &content).unwrap();
    let options = PublishOptions {
        mime: "application/octet-stream".into(),
        ..Default::default()
    };
    let published = rig.server.publish_file(&file, options);
    let mut stream = slow_reader(rig.port()).await;
    let request = format!(
        "GET {} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
        published.path
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let mut all = Vec::new();
    let read = tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut all));
    read.await.expect("the answer ended").unwrap();
    let answer = parse(&all, false);
    assert_eq!(answer.status, 200);
    assert!(
        answer.body == content,
        "{} bytes arrived",
        answer.body.len()
    );
}
