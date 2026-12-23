//! The client against a small server on 127.0.0.1. Real sockets, so real time and short limits.

use farscreen_model::{ErrorCode, FarscreenError};
use farscreen_net::{Client, HttpError, Request, tls};
use rustls::ServerConfig;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use std::cell::{Cell, RefCell};
use std::net::{Ipv4Addr, SocketAddr};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

/// A request as the server saw it.
#[derive(Debug, Clone)]
struct Seen {
    /// The head as it came, with the case of the names.
    raw_head: String,
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Seen {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }
}

enum Reply {
    /// Bytes written as they are, then the connection closes.
    Raw(Vec<u8>),
    /// A head, then `pieces` of `piece` every `every`, while watching for the client to leave.
    Slow {
        head: String,
        piece: Vec<u8>,
        pieces: usize,
        every: Duration,
    },
    /// Reads the request and says nothing.
    Silent,
}

fn ok(body: &str) -> Reply {
    Reply::Raw(
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .into_bytes(),
    )
}

fn redirect(status: u16, location: &str) -> Reply {
    Reply::Raw(
        format!("HTTP/1.1 {status} Moved\r\nLocation: {location}\r\nContent-Length: 0\r\n\r\n")
            .into_bytes(),
    )
}

struct Server {
    address: SocketAddr,
    seen: Rc<RefCell<Vec<Seen>>>,
    /// The client closed during a slow answer.
    left: Rc<Cell<bool>>,
}

impl Server {
    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.address)
    }
    fn https(&self, path: &str) -> String {
        format!("https://{}{path}", self.address)
    }
    fn seen(&self) -> Vec<Seen> {
        self.seen.borrow().clone()
    }
}

async fn serve(tls: bool, reply: impl Fn(&Seen) -> Reply + 'static) -> Server {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("a port");
    let address = listener.local_addr().expect("the address");
    let seen = Rc::new(RefCell::new(Vec::new()));
    let left = Rc::new(Cell::new(false));
    let reply = Rc::new(reply);
    let acceptor = tls.then(|| TlsAcceptor::from(server_config()));
    let (s, l) = (seen.clone(), left.clone());
    tokio::task::spawn_local(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let (seen, left, reply, acceptor) =
                (s.clone(), l.clone(), reply.clone(), acceptor.clone());
            tokio::task::spawn_local(async move {
                match acceptor {
                    Some(acceptor) => {
                        if let Ok(stream) = acceptor.accept(socket).await {
                            answer(stream, &seen, &left, &*reply).await;
                        }
                    }
                    None => answer(socket, &seen, &left, &*reply).await,
                }
            });
        }
    });
    Server {
        address,
        seen,
        left,
    }
}

fn server_config() -> Arc<ServerConfig> {
    let cert = CertificateDer::from(include_bytes!("data/cert.der").to_vec());
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
        include_bytes!("data/key.der").to_vec(),
    ));
    let config = ServerConfig::builder_with_provider(tls::provider())
        .with_safe_default_protocol_versions()
        .expect("versions")
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .expect("the test certificate");
    Arc::new(config)
}

async fn answer<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    seen: &RefCell<Vec<Seen>>,
    left: &Cell<bool>,
    reply: &dyn Fn(&Seen) -> Reply,
) {
    let Some(request) = read_request(&mut stream).await else {
        return;
    };
    seen.borrow_mut().push(request.clone());
    match reply(&request) {
        Reply::Raw(bytes) => {
            let _ = stream.write_all(&bytes).await;
            let _ = stream.shutdown().await;
        }
        Reply::Silent => {
            let mut rest = [0u8; 64];
            let _ = stream.read(&mut rest).await;
        }
        Reply::Slow {
            head,
            piece,
            pieces,
            every,
        } => {
            if stream.write_all(head.as_bytes()).await.is_err() {
                left.set(true);
                return;
            }
            let mut rest = [0u8; 64];
            for _ in 0..pieces {
                tokio::select! {
                    n = stream.read(&mut rest) => {
                        if matches!(n, Ok(0) | Err(_)) {
                            left.set(true);
                            return;
                        }
                    }
                    () = tokio::time::sleep(every) => {
                        if stream.write_all(&piece).await.is_err() {
                            left.set(true);
                            return;
                        }
                    }
                }
            }
        }
    }
}

async fn read_request<S: AsyncRead + Unpin>(stream: &mut S) -> Option<Seen> {
    let mut data = Vec::new();
    let mut buf = [0u8; 4096];
    let end = loop {
        if let Some(at) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            break at;
        }
        let n = stream.read(&mut buf).await.ok()?;
        if n == 0 {
            return None;
        }
        data.extend_from_slice(&buf[..n]);
    };
    let head = String::from_utf8_lossy(&data[..end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let (method, target) = (first.next()?.to_string(), first.next()?.to_string());
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(n, v)| (n.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    let length: usize = headers
        .iter()
        .find(|(n, _)| n == "content-length")
        .and_then(|(_, v)| v.parse().ok())
        .unwrap_or(0);
    let mut body = data[end + 4..].to_vec();
    while body.len() < length {
        let n = stream.read(&mut buf).await.ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&buf[..n]);
    }
    Some(Seen {
        raw_head: head,
        method,
        target,
        headers,
        body,
    })
}

#[tokio::test(flavor = "local")]
async fn gets_a_body_and_reports_the_local_address() {
    let server = serve(false, |_| ok("hello")).await;
    let client = Client::new("Farscreen-test/1");
    let response = client
        .send(Request::get(server.url("/info?a=1&b=2")).header("Accept", "application/json"))
        .await
        .expect("an answer");
    assert_eq!(response.status, 200);
    assert_eq!(response.text(), "hello");
    assert_eq!(response.local_address.ip(), Ipv4Addr::LOCALHOST);
    assert_eq!(response.remote_address, server.address);
    assert_eq!(response.url.as_str(), server.url("/info?a=1&b=2"));
    let seen = &server.seen()[0];
    assert_eq!(
        (seen.method.as_str(), seen.target.as_str()),
        ("GET", "/info?a=1&b=2")
    );
    assert_eq!(
        seen.header("host"),
        Some(server.address.to_string().as_str())
    );
    assert_eq!(seen.header("user-agent"), Some("Farscreen-test/1"));
    assert_eq!(seen.header("connection"), Some("close"));
    assert_eq!(seen.header("accept"), Some("application/json"));
    for name in ["\r\nHost: ", "\r\nUser-Agent: ", "\r\nAccept: "] {
        assert!(
            seen.raw_head.contains(name),
            "{name:?} in {}",
            seen.raw_head
        );
    }
}

#[tokio::test(flavor = "local")]
async fn posts_a_body_from_a_bound_address() {
    let server = serve(false, |_| ok("done")).await;
    let request = Request::post(server.url("/soap"), "<x/>")
        .header("Content-Type", "text/xml")
        .bind(Ipv4Addr::LOCALHOST.into());
    let response = Client::default().send(request).await.expect("an answer");
    assert_eq!(response.text(), "done");
    let seen = &server.seen()[0];
    assert_eq!(seen.method, "POST");
    assert_eq!(seen.body, b"<x/>");
    assert_eq!(seen.header("content-length"), Some("4"));
    assert_eq!(seen.header("content-type"), Some("text/xml"));
    assert_eq!(seen.header("user-agent"), Some("Farscreen"));
}

#[tokio::test(flavor = "local")]
async fn refuses_a_body_over_the_limit_by_its_length() {
    let server = serve(false, |_| {
        Reply::Raw(b"HTTP/1.1 200 OK\r\nContent-Length: 2000\r\n\r\n".to_vec())
    })
    .await;
    let error = Client::default()
        .open(Request::get(server.url("/")).max_body(1000))
        .await
        .err()
        .expect("too large");
    assert!(matches!(error, HttpError::TooLarge(1000)), "{error}");
}

#[tokio::test(flavor = "local")]
async fn stops_a_streamed_body_at_the_limit() {
    let piece = "x".repeat(600);
    let chunked = format!(
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n258\r\n{piece}\r\n258\r\n{piece}\r\n258\r\n{piece}\r\n0\r\n\r\n"
    );
    let server = serve(false, move |_| Reply::Raw(chunked.clone().into_bytes())).await;
    let client = Client::default();
    let error = client
        .send(Request::get(server.url("/")).max_body(1000))
        .await
        .expect_err("too large");
    assert!(matches!(error, HttpError::TooLarge(1000)), "{error}");
    let response = client
        .send(Request::get(server.url("/")).max_body(1800))
        .await
        .expect("exactly the limit");
    assert_eq!(response.body.len(), 1800);
}

#[tokio::test(flavor = "local")]
async fn gives_up_after_the_time_limit() {
    let silent = serve(false, |_| Reply::Silent).await;
    let started = Instant::now();
    let error = Client::default()
        .send(Request::get(silent.url("/")).timeout(Duration::from_millis(300)))
        .await
        .expect_err("no answer");
    assert!(matches!(error, HttpError::Timeout(_)), "{error}");
    assert!(error.is_unreachable());
    assert!(started.elapsed() < Duration::from_secs(1));

    // The limit covers the body too.
    let slow = serve(false, |_| Reply::Slow {
        head: "HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n".into(),
        piece: b"0123456789".to_vec(),
        pieces: 10,
        every: Duration::from_millis(100),
    })
    .await;
    let started = Instant::now();
    let error = Client::default()
        .send(Request::get(slow.url("/")).timeout(Duration::from_millis(450)))
        .await
        .expect_err("too slow");
    assert!(matches!(error, HttpError::Timeout(_)), "{error}");
    assert!(started.elapsed() < Duration::from_millis(900));
}

#[tokio::test(flavor = "local")]
async fn follows_a_relative_redirect() {
    let server = serve(false, |seen| match seen.target.as_str() {
        "/old" => redirect(302, "/new?x=1"),
        _ => ok("moved here"),
    })
    .await;
    let response = Client::default()
        .send(Request::get(server.url("/old")).redirects(3))
        .await
        .expect("an answer");
    assert_eq!(response.text(), "moved here");
    assert_eq!(response.url.as_str(), server.url("/new?x=1"));
    let targets: Vec<String> = server.seen().into_iter().map(|s| s.target).collect();
    assert_eq!(targets, ["/old", "/new?x=1"]);
}

#[tokio::test(flavor = "local")]
async fn see_other_turns_a_post_into_a_get_and_307_keeps_it() {
    let server = serve(false, |seen| match seen.target.as_str() {
        "/form" => redirect(303, "/done"),
        "/again" => redirect(307, "/kept"),
        _ => ok("ok"),
    })
    .await;
    let client = Client::default();
    let post = |path: &str| {
        Request::post(server.url(path), "a=1")
            .header("Content-Type", "application/x-www-form-urlencoded")
            .redirects(1)
    };
    client.send(post("/form")).await.expect("an answer");
    client.send(post("/again")).await.expect("an answer");
    let seen = server.seen();
    let done = &seen[1];
    assert_eq!(
        (done.method.as_str(), done.target.as_str()),
        ("GET", "/done")
    );
    assert!(done.body.is_empty() && done.header("content-type").is_none());
    let kept = &seen[3];
    assert_eq!(
        (kept.method.as_str(), kept.target.as_str()),
        ("POST", "/kept")
    );
    assert_eq!(kept.body, b"a=1");
}

#[tokio::test(flavor = "local")]
async fn stops_after_too_many_redirects() {
    let server = serve(false, |_| redirect(302, "/loop")).await;
    let client = Client::default();
    let error = client
        .send(Request::get(server.url("/loop")).redirects(2))
        .await
        .expect_err("a loop");
    assert!(matches!(error, HttpError::TooManyRedirects(2)), "{error}");
    assert_eq!(server.seen().len(), 3);

    // Without redirects allowed the answer comes back as it is, for DLNA.
    let response = client
        .send(Request::get(server.url("/loop")))
        .await
        .expect("an answer");
    assert_eq!(response.status, 302);
    assert_eq!(server.seen().len(), 4);
}

#[tokio::test(flavor = "local")]
async fn accepts_a_self_signed_certificate_when_asked() {
    let server = serve(true, |_| ok("secret-free")).await;
    let response = Client::default()
        .send(Request::get(server.https("/setup/eureka_info")).any_certificate())
        .await
        .expect("an answer");
    assert_eq!(response.text(), "secret-free");
    assert_eq!(response.local_address.ip(), Ipv4Addr::LOCALHOST);
    assert_eq!(server.seen()[0].target, "/setup/eureka_info");
}

#[tokio::test(flavor = "local")]
async fn refuses_https_to_http_and_plain_http_when_https_is_required() {
    let plain = serve(false, |_| ok("plain")).await;
    let target = plain.url("/plain");
    let tls = serve(true, move |_| redirect(302, &target)).await;
    let error = Client::default()
        .send(Request::get(tls.https("/")).any_certificate().redirects(3))
        .await
        .expect_err("a downgrade");
    assert!(matches!(error, HttpError::Refused(_)), "{error}");
    assert!(plain.seen().is_empty());

    let error = Client::default()
        .send(Request::get(plain.url("/")).https_only())
        .await
        .expect_err("plain http");
    assert!(matches!(error, HttpError::Refused(_)), "{error}");
    assert!(plain.seen().is_empty(), "nothing was sent");
}

#[tokio::test(flavor = "local")]
async fn dropping_the_answer_closes_the_connection() {
    let server = serve(false, |_| Reply::Slow {
        head: "HTTP/1.1 200 OK\r\nContent-Length: 100000\r\n\r\n".into(),
        piece: vec![b'x'; 100],
        pieces: 100,
        every: Duration::from_millis(20),
    })
    .await;
    let mut answer = Client::default()
        .open(Request::get(server.url("/stream")).timeout(Duration::from_secs(5)))
        .await
        .expect("a head");
    assert_eq!(answer.content_length(), Some(100_000));
    let first = answer.chunk().await.expect("a piece").expect("not the end");
    assert!(!first.is_empty());
    drop(answer);
    let started = Instant::now();
    while !server.left.get() && started.elapsed() < Duration::from_secs(2) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(server.left.get(), "the server saw the client leave");
}

#[tokio::test(flavor = "local")]
async fn refuses_bad_input_and_reports_unreachable_peers() {
    let client = Client::default();
    let error = client
        .send(Request::get("not a url"))
        .await
        .expect_err("bad url");
    assert!(matches!(error, HttpError::InvalidUrl(_)), "{error}");
    let error = client
        .send(Request::get("ftp://127.0.0.1/"))
        .await
        .expect_err("bad scheme");
    assert!(matches!(error, HttpError::Refused(_)), "{error}");
    let request = Request::get("http://127.0.0.1/").header("Bad Name", "x");
    let error = client.send(request).await.expect_err("bad header");
    assert!(matches!(error, HttpError::InvalidHeader(_)), "{error}");

    // A port that was just free: nobody listens there.
    let free = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("a port");
    let address = free.local_addr().expect("the address");
    drop(free);
    let error = client
        .send(Request::get(format!("http://{address}/")).timeout(Duration::from_secs(3)))
        .await
        .expect_err("refused");
    assert!(error.is_unreachable(), "{error}");
    let error = FarscreenError::from(error);
    assert_eq!(error.code, ErrorCode::Unreachable);
}

#[test]
fn verified_settings_build_with_the_one_provider() {
    let config = tls::verified_config().expect("the verifier of the system");
    assert!(Arc::ptr_eq(config.crypto_provider(), &tls::provider()));
    let any = tls::any_certificate_config().expect("settings");
    assert!(Arc::ptr_eq(any.crypto_provider(), &tls::provider()));
}

/// Windows may ask Windows Update for root certificates when it meets an unknown root, which
/// would send packets to another host from the user's computer. Linux reads local files only.
#[tokio::test(flavor = "local")]
#[cfg_attr(
    windows,
    ignore = "the Windows certificate check may contact Windows Update"
)]
async fn the_verified_client_refuses_a_self_signed_certificate() {
    let server = serve(true, |_| ok("never")).await;
    let error = Client::default()
        .send(Request::get(server.https("/")))
        .await
        .expect_err("an unknown certificate");
    assert!(matches!(error, HttpError::Tls { .. }), "{error}");
    assert!(server.seen().is_empty());
}

/// `localhost` is answered by the system itself, so the lookup sends nothing.
#[tokio::test(flavor = "local")]
async fn looks_up_a_name_and_prefers_ipv4() {
    let server = serve(false, |_| ok("by name")).await;
    let url = format!("http://localhost:{}/", server.address.port());
    let response = Client::default()
        .send(Request::get(url))
        .await
        .expect("an answer");
    assert_eq!(response.text(), "by name");
    assert_eq!(response.remote_address, server.address);
    let host = format!("localhost:{}", server.address.port());
    assert_eq!(server.seen()[0].header("host"), Some(host.as_str()));
}
