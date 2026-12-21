//! The bytes on the wire: header names as Node spelled them, Node's own headers, and live answers
//! without length and without chunks (ARCHITECTURE 4.2).

use super::{LOOPBACK, Rig, exchange, find, parse};
use bytes::Bytes;
use farscreen_core::{Body, DlnaFeatures, HttpHandler, HttpReply, HttpService, PublishOptions};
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

/// Throughput of one large file over loopback. Run by hand with `--ignored --nocapture` in a
/// release build; compare with `node <scratch>/node-throughput.mjs`.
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
    for round in 0..3 {
        let request = format!(
            "GET {} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
            published.path
        );
        let mut stream = TcpStream::connect((LOOPBACK, rig.port())).await.unwrap();
        let started = std::time::Instant::now();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut piece = vec![0; 256 * 1024];
        let mut total = 0;
        loop {
            match stream.read(&mut piece).await.unwrap() {
                0 => break,
                n => total += n,
            }
        }
        let seconds = started.elapsed().as_secs_f64();
        let rate = total as f64 / seconds / 1e6;
        println!("round {round}: {total} bytes in {seconds:.2} s, {rate:.0} MB/s");
    }
}
