//! Tests with real sockets on 127.0.0.1 and real time, ported from `test/server/{http,hub}.test.ts`
//! with the same names, plus the wire checks of ARCHITECTURE 4.2.

mod http;
mod hub;
mod wire;

use crate::{FolderAssets, HttpServer, ServerDeps, ServerOptions};
use farscreen_core::testing::{FakeNet, FakeStore, TempFolder, fake_deps};
use farscreen_core::{BaseDeps, HttpService};
use std::net::{IpAddr, Ipv4Addr};
use std::rc::Rc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

pub const LOOPBACK: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

/// A started server on 127.0.0.1 with a `dist` folder that has only `web/receiver.html`.
pub struct Rig {
    pub dir: TempFolder,
    pub base: BaseDeps,
    pub store: Rc<FakeStore>,
    pub server: Rc<HttpServer>,
}

impl Rig {
    pub async fn start(change: impl FnOnce(&mut ServerOptions)) -> Self {
        let dir = TempFolder::new();
        let web = dir.path().join("dist").join("web");
        std::fs::create_dir_all(&web).unwrap();
        std::fs::write(web.join("receiver.html"), "<!doctype html>receiver").unwrap();
        std::fs::write(dir.path().join("dist").join("secret.txt"), "secret").unwrap();
        let (base, store, _clock) = fake_deps();
        let server = server_with(&base, &dir, change);
        server.start().await.unwrap();
        Self {
            dir,
            base,
            store,
            server,
        }
    }

    pub fn port(&self) -> u16 {
        self.server.port()
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port())
    }
}

/// Another server on the same deps, not started.
pub fn server_with(
    base: &BaseDeps,
    dir: &TempFolder,
    change: impl FnOnce(&mut ServerOptions),
) -> Rc<HttpServer> {
    let mut options = ServerOptions::new(LOOPBACK, 0);
    change(&mut options);
    HttpServer::new(ServerDeps {
        base: base.clone(),
        net: FakeNet::new(),
        assets: Rc::new(FolderAssets::new(dir.path().join("dist"))),
        options,
    })
}

/// One parsed answer.
#[derive(Debug, Default)]
pub struct Answer {
    pub status: u16,
    /// Status line and header lines as sent, without the blank line.
    pub head: String,
    pub body: Vec<u8>,
}

impl Answer {
    /// The first value of a header, compared without case.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.head.lines().skip(1).find_map(|line| {
            let (n, v) = line.split_once(':')?;
            n.eq_ignore_ascii_case(name).then(|| v.trim())
        })
    }
}

/// Sends `method path` with `headers` and `Connection: close`, and reads the answer to the end.
pub async fn raw(port: u16, method: &str, path: &str, headers: &[(&str, &str)]) -> Answer {
    let mut request = format!("{method} {path} HTTP/1.1\r\n");
    if !headers.iter().any(|(n, _)| n.eq_ignore_ascii_case("host")) {
        request += &format!("Host: 127.0.0.1:{port}\r\n");
    }
    for (name, value) in headers {
        request += &format!("{name}: {value}\r\n");
    }
    request += "Connection: close\r\n\r\n";
    let bytes = exchange(port, request.as_bytes()).await;
    parse(&bytes, method == "HEAD")
}

/// Writes `request` and reads until the server closes, at most 10 s.
pub async fn exchange(port: u16, request: &[u8]) -> Vec<u8> {
    let mut stream = TcpStream::connect((LOOPBACK, port)).await.unwrap();
    stream.write_all(request).await.unwrap();
    let mut all = Vec::new();
    let read = tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut all));
    let _ = read.await.expect("the server closed in time");
    all
}

/// Splits the first answer of `bytes`.
pub fn parse(bytes: &[u8], head_only: bool) -> Answer {
    let end = find(bytes, b"\r\n\r\n").expect("a complete head");
    let head = String::from_utf8_lossy(&bytes[..end]).into_owned();
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    let rest = &bytes[end + 4..];
    let mut answer = Answer {
        status,
        head,
        body: Vec::new(),
    };
    let length = answer
        .header("content-length")
        .map(|l| l.parse::<usize>().unwrap());
    answer.body = match (head_only, length) {
        (true, _) => Vec::new(),
        (false, Some(length)) => rest[..length.min(rest.len())].to_vec(),
        (false, None) => rest.to_vec(),
    };
    answer
}

pub fn find(bytes: &[u8], what: &[u8]) -> Option<usize> {
    bytes.windows(what.len()).position(|w| w == what)
}

/// Waits until `check` holds, at most 3 s.
pub async fn until(mut check: impl FnMut() -> bool) {
    let end = tokio::time::Instant::now() + Duration::from_secs(3);
    while !check() {
        assert!(
            tokio::time::Instant::now() < end,
            "condition not reached in time"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}
