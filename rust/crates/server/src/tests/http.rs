//! Ported from test/server/http.test.ts. "parseRange" and "If-Range and safe names" are in
//! `range.rs`.

use super::{LOOPBACK, Rig, exchange, raw, server_with, until};
use bytes::Bytes;
use farscreen_core::{Body, HttpHandler, HttpReply, HttpService, PublishOptions};
use farscreen_model::{ErrorCode, FarscreenError};
use http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

fn content() -> Vec<u8> {
    (0..1000).map(|i| (i % 251) as u8).collect()
}

fn options(mime: &str, name: Option<&str>) -> PublishOptions {
    PublishOptions {
        mime: mime.into(),
        name: name.map(Into::into),
        headers: HeaderMap::new(),
    }
}

fn handler(make: impl Fn() -> farscreen_core::Result<HttpReply> + 'static) -> HttpHandler {
    Rc::new(move |_request| {
        let reply = make();
        Box::pin(async move { reply })
    })
}

fn text(body: &'static str) -> HttpHandler {
    handler(move || {
        Ok(HttpReply::new(
            StatusCode::OK,
            Body::Full(Bytes::from_static(body.as_bytes())),
        ))
    })
}

#[tokio::test(flavor = "local")]
async fn published_files_full_head_range_416_validators_dispose() {
    let rig = Rig::start(|_| {}).await;
    let file = rig.dir.path().join("Héllo wörld (1).mp4");
    std::fs::write(&file, content()).unwrap();
    let mut opts = options("video/mp4", None);
    let extra = HeaderName::from_static("x-extra");
    opts.headers.insert(extra, HeaderValue::from_static("yes"));
    let published = rig.server.publish_file(&file, opts);
    let path = published.path.clone();
    let shape = path
        .strip_prefix("/media/")
        .and_then(|p| p.strip_suffix("/Hello-world-1.mp4"));
    assert_eq!(shape.map(str::len), Some(24), "{path}");
    assert!(
        rig.server
            .base_url_for(None)
            .starts_with("http://127.0.0.1:")
    );
    let port = rig.port();

    let full = raw(port, "GET", &path, &[]).await;
    assert_eq!(full.status, 200);
    assert_eq!(full.header("accept-ranges"), Some("bytes"));
    assert_eq!(full.header("access-control-allow-origin"), Some("*"));
    assert_eq!(full.header("x-extra"), Some("yes"));
    assert_eq!(full.body, content());
    let etag = full.header("etag").unwrap().to_owned();

    let head = raw(port, "HEAD", &path, &[]).await;
    assert_eq!(head.status, 200);
    assert_eq!(head.header("content-length"), Some("1000"));

    let part = raw(port, "GET", &path, &[("Range", "bytes=10-19")]).await;
    assert_eq!(part.status, 206);
    assert_eq!(part.header("content-range"), Some("bytes 10-19/1000"));
    assert_eq!(part.body, &content()[10..20]);

    let bad = raw(port, "GET", &path, &[("Range", "bytes=5000-")]).await;
    assert_eq!(bad.status, 416);
    assert_eq!(bad.header("content-range"), Some("bytes */1000"));

    let same = raw(
        port,
        "GET",
        &path,
        &[("Range", "bytes=0-1"), ("If-Range", &etag)],
    )
    .await;
    assert_eq!(same.status, 206);
    let changed = raw(
        port,
        "GET",
        &path,
        &[("Range", "bytes=0-1"), ("If-Range", "\"other\"")],
    )
    .await;
    assert_eq!(changed.status, 200);
    assert_eq!(
        raw(port, "GET", &path, &[("If-None-Match", &etag)])
            .await
            .status,
        304
    );
    assert_eq!(raw(port, "OPTIONS", &path, &[]).await.status, 204);
    assert_eq!(raw(port, "DELETE", &path, &[]).await.status, 405);

    drop(published);
    assert_eq!(raw(port, "GET", &path, &[]).await.status, 404);
}

#[tokio::test(flavor = "local")]
async fn published_buffers_subtitles_get_a_sub_url_empty_documents_work() {
    let rig = Rig::start(|_| {}).await;
    let data = Bytes::from("WEBVTT\n\nä");
    let vtt = rig
        .server
        .publish_bytes(data.clone(), options("text/vtt", Some("x.vtt")));
    let token = vtt
        .path
        .strip_prefix("/sub/")
        .and_then(|p| p.strip_suffix(".vtt"));
    assert!(token.is_some_and(|t| t.len() == 24), "{}", vtt.path);
    let answer = raw(rig.port(), "GET", &vtt.path, &[]).await;
    assert_eq!(
        answer.header("content-type"),
        Some("text/vtt; charset=utf-8")
    );
    assert_eq!(answer.body, data);
    let empty = rig
        .server
        .publish_bytes(Bytes::new(), options("text/plain", Some("e.txt")));
    let answer = raw(rig.port(), "GET", &empty.path, &[]).await;
    assert_eq!(answer.status, 200);
    assert_eq!(answer.header("content-length"), Some("0"));
    assert!(answer.body.is_empty());
    // The TypeScript refused a header with a line break; `HeaderValue` cannot hold one. A type
    // that is no header value is sent as bytes instead.
    let odd = rig
        .server
        .publish_bytes(Bytes::new(), options("text/plain\r\nB: y", Some("o")));
    let answer = raw(rig.port(), "GET", &odd.path, &[]).await;
    assert_eq!(
        answer.header("content-type"),
        Some("application/octet-stream")
    );
}

#[tokio::test(flavor = "local")]
async fn deleted_files_answer_404_a_client_that_aborts_does_not_break_the_server() {
    let rig = Rig::start(|_| {}).await;
    let gone = rig.dir.path().join("gone.bin");
    std::fs::write(&gone, "x").unwrap();
    let published = rig
        .server
        .publish_file(&gone, options("application/octet-stream", None));
    std::fs::remove_file(&gone).unwrap();
    assert_eq!(
        raw(rig.port(), "GET", &published.path, &[]).await.status,
        404
    );

    let big = rig.dir.path().join("big.bin");
    std::fs::write(&big, vec![7; 30 * 1024 * 1024]).unwrap();
    let b = rig
        .server
        .publish_file(&big, options("application/octet-stream", None));
    let mut stream = TcpStream::connect((LOOPBACK, rig.port())).await.unwrap();
    let request = format!("GET {} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n", b.path);
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut first = [0; 1024];
    assert!(stream.read(&mut first).await.unwrap() > 0);
    drop(stream);
    // Fails on Windows while a handle leaks.
    let mut removed = false;
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(20)).await;
        if std::fs::remove_file(&big).is_ok() {
            removed = true;
            break;
        }
    }
    assert!(removed, "the file is still open");
    assert_eq!(raw(rig.port(), "GET", "/api/info", &[]).await.status, 200);
}

#[tokio::test(flavor = "local")]
async fn dispose_cuts_a_transfer_that_is_still_running() {
    let rig = Rig::start(|_| {}).await;
    let big = rig.dir.path().join("big2.bin");
    let size = 30 * 1024 * 1024;
    std::fs::write(&big, vec![7; size]).unwrap();
    let b = rig
        .server
        .publish_file(&big, options("application/octet-stream", None));
    let mut stream = TcpStream::connect((LOOPBACK, rig.port())).await.unwrap();
    let request = format!("GET {} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n", b.path);
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut buffer = vec![0; 64 * 1024];
    let mut received = stream.read(&mut buffer).await.unwrap();
    drop(b);
    let read_all = async {
        loop {
            match stream.read(&mut buffer).await {
                Ok(0) | Err(_) => break,
                Ok(n) => received += n,
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(5), read_all)
        .await
        .expect("cut in time");
    assert!(received < size, "{received}");
}

#[tokio::test(flavor = "local")]
async fn static_pages_come_from_a_fixed_list_no_traversal() {
    let rig = Rig::start(|_| {}).await;
    let port = rig.port();
    let page = raw(port, "GET", "/", &[]).await;
    assert_eq!(page.status, 200);
    let policy = page.header("content-security-policy").unwrap();
    assert!(policy.contains("frame-ancestors 'none'"), "{policy}");
    assert_eq!(page.header("x-frame-options"), Some("DENY"));
    assert_eq!(page.body, b"<!doctype html>receiver");
    // Not built yet.
    assert_eq!(raw(port, "GET", "/remote", &[]).await.status, 404);
    for path in [
        "/../secret.txt",
        "/%2e%2e/secret.txt",
        "/web/..%2fsecret.txt",
        "/secret.txt",
        "/__proto__",
        "/constructor",
        "//x/secret.txt",
    ] {
        assert_eq!(raw(port, "GET", path, &[]).await.status, 404, "{path}");
    }
    let long = format!("/{}", "a".repeat(5000));
    assert_eq!(raw(port, "GET", &long, &[]).await.status, 414);
    let named = raw(port, "GET", "/", &[("Host", "studypc:4747")]).await;
    assert_eq!(named.status, 302);
    assert_eq!(named.header("location"), Some(rig.url("/").as_str()));
}

#[tokio::test(flavor = "local")]
async fn api_info_and_the_host_check_on_api() {
    let rig = Rig::start(|_| {}).await;
    let info = raw(
        rig.port(),
        "GET",
        "/api/info",
        &[("Origin", "http://evil.example")],
    )
    .await;
    let json: serde_json::Value = serde_json::from_slice(&info.body).unwrap();
    let expected =
        serde_json::json!({ "app": "Farscreen", "name": "Study PC", "version": "1.2.3" });
    assert_eq!(json, expected);
    // Other web sites cannot read the computer name.
    assert_eq!(info.header("access-control-allow-origin"), None);
    let foreign = raw(
        rig.port(),
        "GET",
        "/api/info",
        &[("Host", "evil.example:4747")],
    )
    .await;
    assert_eq!(foreign.status, 403);
}

#[tokio::test(flavor = "local")]
async fn published_files_cannot_run_scripts_in_the_origin_of_our_pages() {
    let rig = Rig::start(|_| {}).await;
    let svg = "<svg xmlns=\"http://www.w3.org/2000/svg\"><script>alert(1)</script></svg>";
    let mut opts = options("image/svg+xml", Some("x.svg"));
    let policy = HeaderName::from_static("content-security-policy");
    opts.headers
        .insert(policy, HeaderValue::from_static("script-src *"));
    let svg = rig
        .server
        .publish_bytes(Bytes::from_static(svg.as_bytes()), opts);
    let answer = raw(rig.port(), "GET", &svg.path, &[]).await;
    assert_eq!(answer.header("content-security-policy"), Some("sandbox"));
    // TVs may still fetch it.
    assert_eq!(answer.header("access-control-allow-origin"), Some("*"));
    let vtt = rig.server.publish_bytes(
        Bytes::from_static(b"WEBVTT"),
        options("text/vtt", Some("x.vtt")),
    );
    let answer = raw(rig.port(), "GET", &vtt.path, &[]).await;
    assert_eq!(answer.header("content-security-policy"), Some("sandbox"));
}

async fn closed_soon(stream: &mut TcpStream) -> bool {
    let mut probe = [0; 1];
    let read = tokio::time::timeout(Duration::from_millis(300), stream.read(&mut probe));
    matches!(read.await, Ok(Ok(0) | Err(_)))
}

#[tokio::test(flavor = "local")]
async fn one_address_cannot_take_all_connections() {
    let rig = Rig::start(|_| {}).await;
    let server = server_with(&rig.base, &rig.dir, |o| {
        o.http.max_per_address = 3;
        o.http.exempt_loopback = false;
    });
    server.start().await.unwrap();
    let port = server.port();
    let mut sockets = Vec::new();
    for _ in 0..3 {
        sockets.push(TcpStream::connect((LOOPBACK, port)).await.unwrap());
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    for socket in &mut sockets {
        assert!(!closed_soon(socket).await);
    }
    if let Ok(mut extra) = TcpStream::connect((LOOPBACK, port)).await {
        assert!(
            closed_soon(&mut extra).await,
            "the fourth connection is cut"
        );
    }
    sockets.pop();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let answer = raw(port, "GET", "/api/info", &[]).await;
    assert_eq!(answer.status, 200, "a freed slot can be used again");
    drop(sockets);
    server.stop().await;
}

#[tokio::test(flavor = "local")]
async fn routes_longest_prefix_wins_errors_become_500_dispose_removes() {
    let rig = Rig::start(|_| {}).await;
    let a = rig.server.route("/live/", text("short"));
    let b = rig.server.route("/live/abc/", text("long"));
    let c = rig.server.route(
        "/exact",
        handler(|| Err(FarscreenError::new(ErrorCode::Internal, "boom"))),
    );
    let d = rig.server.route("/broken", handler(|| panic!("boom")));
    let port = rig.port();
    assert_eq!(raw(port, "GET", "/live/abc/x", &[]).await.body, b"long");
    assert_eq!(raw(port, "GET", "/live/x", &[]).await.body, b"short");
    assert_eq!(raw(port, "GET", "/exact", &[]).await.status, 500);
    assert_eq!(raw(port, "GET", "/broken", &[]).await.status, 500);
    assert_eq!(raw(port, "GET", "/exact/more", &[]).await.status, 404);
    drop(b);
    assert_eq!(raw(port, "GET", "/live/abc/x", &[]).await.body, b"short");
    drop((a, c, d));
    assert_eq!(raw(port, "GET", "/live/x", &[]).await.status, 404);
}

#[tokio::test(flavor = "local")]
async fn a_busy_fixed_port_falls_back_with_a_notice_start_stop_and_restart_may_race() {
    let rig = Rig::start(|_| {}).await;
    // WP4's fixed port: 4810 + 3 * 4.
    let blocker = TcpListener::bind((LOOPBACK, 4822)).await.unwrap();
    let port = blocker.local_addr().unwrap().port();
    rig.store.change(|s| s.server_port = port);
    let server = server_with(&rig.base, &rig.dir, |_| {});
    let (one, two) = tokio::join!(server.start(), server.start());
    one.unwrap();
    two.unwrap();
    assert_ne!(server.port(), 0);
    assert_ne!(server.port(), port);
    let notices = rig.base.notices.list();
    assert!(
        notices.iter().any(|n| n.text.contains(&port.to_string())),
        "{notices:?}"
    );
    tokio::join!(server.stop(), server.stop());
    assert_eq!(server.port(), 0);

    let (doomed, (), again) = tokio::join!(server.start(), server.stop(), server.start());
    // The first start may finish before the stop runs, or lose the race; either way the last
    // start wins.
    if let Err(error) = doomed {
        assert_eq!(error.code, ErrorCode::Cancelled);
    }
    again.unwrap();
    assert_ne!(server.port(), 0);
    rig.store.change(|s| s.server_port = 0);
    server.stop().await;
}

#[tokio::test(flavor = "local")]
async fn stop_ends_endless_responses() {
    let rig = Rig::start(|_| {}).await;
    let endless = Rc::new(|_request| {
        let data = futures_util::stream::unfold((), |()| async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            Some((Ok(Bytes::from_static(b"x")), ()))
        });
        let reply = HttpReply::new(StatusCode::OK, Body::Live(Box::pin(data)));
        Box::pin(async move { Ok(reply) }) as farscreen_core::Task<_>
    });
    let _route = rig.server.route("/live/", endless);
    let mut stream = TcpStream::connect((LOOPBACK, rig.port())).await.unwrap();
    stream
        .write_all(b"GET /live/1 HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
        .await
        .unwrap();
    let mut first = [0; 256];
    assert!(stream.read(&mut first).await.unwrap() > 0);
    let started = tokio::time::Instant::now();
    rig.server.stop().await;
    let mut rest = Vec::new();
    let read = tokio::time::timeout(Duration::from_secs(3), stream.read_to_end(&mut rest)).await;
    assert!(read.is_ok(), "the connection was cut");
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[tokio::test(flavor = "local")]
async fn request_bodies_get_413_and_slow_heads_are_dropped() {
    let rig = Rig::start(|o| o.http.header_timeout = Duration::from_millis(300)).await;
    let posted = exchange(
        rig.port(),
        b"POST /api/info HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 5\r\n\r\nhello",
    )
    .await;
    assert!(
        posted.starts_with(b"HTTP/1.1 413 "),
        "{}",
        String::from_utf8_lossy(&posted)
    );

    // An idle connection and a head that never ends are both closed after the limit.
    for start in [&b""[..], b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n"] {
        let mut stream = TcpStream::connect((LOOPBACK, rig.port())).await.unwrap();
        stream.write_all(start).await.unwrap();
        let mut rest = Vec::new();
        let read = tokio::time::timeout(Duration::from_secs(3), stream.read_to_end(&mut rest));
        assert!(read.await.is_ok(), "closed after the header limit");
    }
    let big = "x".repeat(17 * 1024);
    let answer = raw(rig.port(), "GET", "/", &[("X-Big", &big)]).await;
    assert_eq!(answer.status, 431);
}

#[tokio::test(flavor = "local")]
async fn a_client_that_goes_away_drops_the_handler() {
    let rig = Rig::start(|_| {}).await;
    let dropped = Rc::new(Cell::new(false));
    let guard_flag = dropped.clone();
    let waiting: HttpHandler = Rc::new(move |_request| {
        let flag = guard_flag.clone();
        Box::pin(async move {
            let _guard = farscreen_core::Lease::new(move || flag.set(true));
            std::future::pending::<()>().await;
            Ok(HttpReply::new(StatusCode::OK, Body::Empty))
        })
    });
    let _route = rig.server.route("/hls/", waiting);
    let mut stream = TcpStream::connect((LOOPBACK, rig.port())).await.unwrap();
    stream
        .write_all(b"GET /hls/x/index.m3u8 HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    drop(stream);
    until(|| dropped.get()).await;
}

/// Review of wave B2: a connection that stays idle after an answer is closed like one that never
/// sent anything, so idle sockets cannot hold the connection limits.
#[tokio::test(flavor = "local")]
async fn an_idle_connection_after_an_answer_is_closed() {
    let rig = Rig::start(|o| o.http.header_timeout = Duration::from_millis(300)).await;
    let mut stream = TcpStream::connect((LOOPBACK, rig.port())).await.unwrap();
    stream
        .write_all(b"GET /api/info HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
        .await
        .unwrap();
    let mut answer = vec![0; 4096];
    let n = stream.read(&mut answer).await.unwrap();
    assert!(answer[..n].starts_with(b"HTTP/1.1 200 "));
    let started = tokio::time::Instant::now();
    let mut rest = Vec::new();
    let read = tokio::time::timeout(Duration::from_secs(3), stream.read_to_end(&mut rest));
    assert!(read.await.is_ok(), "closed after the idle limit");
    assert!(started.elapsed() < Duration::from_secs(2));
}

/// Review of wave B2: as in Node, only a request whose `Connection` asks for an upgrade goes to the
/// WebSocket endpoint; an `Upgrade` header alone is an ordinary request.
#[tokio::test(flavor = "local")]
async fn an_upgrade_header_alone_is_an_ordinary_request() {
    let rig = Rig::start(|_| {}).await;
    let answer = raw(rig.port(), "GET", "/api/info", &[("Upgrade", "h2c")]).await;
    assert_eq!(answer.status, 200, "{}", answer.head);
}
