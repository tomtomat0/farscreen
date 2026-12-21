//! A release server on 127.0.0.1 that plays GitHub: the feed, `latest.yml` and installers, with
//! redirects like GitHub's downloads. Routes can be added after it started, because the feed
//! must name the server's own port.

#![allow(dead_code, reason = "each test file uses a part")]

use aws_lc_rs::digest::{SHA512, digest};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

/// The releases of the repository as GitHub names them.
pub const GITHUB: &str = "https://github.com/tomtomat0/farscreen/releases";
/// Its path on our server.
pub const PATH: &str = "/tomtomat0/farscreen/releases";

#[derive(Clone)]
pub enum Route {
    File(Bytes),
    Redirect(String),
    Status(u16),
    /// Reads the request and never answers.
    Hang,
    /// Sends a head with this `Content-Length`, then no body at all.
    HeadOnly(u64),
}

#[derive(Default)]
struct Shared {
    routes: RefCell<BTreeMap<String, Route>>,
    requests: RefCell<Vec<String>>,
}

pub struct Server {
    pub port: u16,
    shared: Rc<Shared>,
    task: JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Server {
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a loopback port");
        let port = listener.local_addr().expect("bound").port();
        let shared = Rc::new(Shared::default());
        let serving = shared.clone();
        let task = tokio::task::spawn_local(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let serving = serving.clone();
                tokio::task::spawn_local(async move {
                    let _ = serving.answer(socket).await;
                });
            }
        });
        Self { port, shared, task }
    }

    /// `http://127.0.0.1:<port>/tomtomat0/farscreen/releases`.
    pub fn releases(&self) -> String {
        format!("http://127.0.0.1:{}{PATH}", self.port)
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    pub fn route(&self, path: &str, route: Route) {
        self.shared
            .routes
            .borrow_mut()
            .insert(path.to_owned(), route);
    }

    /// A feed fixture of `tests/data`, with GitHub's address replaced by ours.
    pub fn feed(&self, fixture: &str) {
        let path = format!("{}/tests/data/{fixture}.atom", env!("CARGO_MANIFEST_DIR"));
        let text = std::fs::read_to_string(path).expect("the fixture exists");
        self.feed_text(&text.replace(GITHUB, &self.releases()));
    }

    pub fn feed_text(&self, text: &str) {
        let body = Bytes::from(text.to_owned());
        self.route(&format!("{PATH}.atom"), Route::File(body));
    }

    /// `latest.yml` and the installer of `tag`, as electron-builder writes them.
    pub fn publish(&self, tag: &str, installer: &[u8]) -> String {
        let version = tag.trim_start_matches('v');
        let file = format!("Farscreen-Setup-{version}.exe");
        let yml = latest_yml(version, &file, installer, installer.len() as u64);
        self.route(
            &format!("{PATH}/download/{tag}/latest.yml"),
            Route::File(yml.into()),
        );
        let body = Bytes::copy_from_slice(installer);
        self.route(&format!("{PATH}/download/{tag}/{file}"), Route::File(body));
        file
    }

    /// Paths asked for, in order.
    pub fn requests(&self) -> Vec<String> {
        self.shared.requests.borrow().clone()
    }
}

/// The text of a `latest.yml` for `installer`, with a size that may lie.
pub fn latest_yml(version: &str, file: &str, installer: &[u8], size: u64) -> String {
    let hash = STANDARD.encode(digest(&SHA512, installer).as_ref());
    format!(
        "version: {version}\nfiles:\n  - url: {file}\n    sha512: {hash}\n    size: {size}\n\
         path: {file}\nsha512: {hash}\nreleaseDate: '2026-12-20T10:00:00.000Z'\n"
    )
}

impl Shared {
    async fn answer(&self, mut socket: TcpStream) -> std::io::Result<()> {
        let mut lines = BufReader::new(&mut socket).lines();
        let first = lines.next_line().await?.unwrap_or_default();
        while lines.next_line().await?.is_some_and(|l| !l.is_empty()) {}
        let path = first.split(' ').nth(1).unwrap_or_default().to_owned();
        self.requests.borrow_mut().push(path.clone());
        let route = self.routes.borrow().get(&path).cloned();
        match route {
            Some(Route::Hang) => return std::future::pending().await,
            Some(Route::HeadOnly(length)) => {
                let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\n\r\n");
                socket.write_all(head.as_bytes()).await?;
                return std::future::pending().await;
            }
            _ => {}
        }
        let (status, extra, body) = match route {
            Some(Route::File(body)) => ("200 OK", String::new(), body),
            Some(Route::Redirect(to)) => ("302 Found", format!("Location: {to}\r\n"), Bytes::new()),
            Some(Route::Status(code)) => (status_line(code), String::new(), Bytes::new()),
            Some(Route::Hang | Route::HeadOnly(_)) | None => {
                ("404 Not Found", String::new(), Bytes::new())
            }
        };
        let head = format!(
            "HTTP/1.1 {status}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        socket.write_all(head.as_bytes()).await?;
        socket.write_all(&body).await?;
        socket.shutdown().await
    }
}

fn status_line(code: u16) -> &'static str {
    match code {
        500 => "500 Internal Server Error",
        503 => "503 Service Unavailable",
        403 => "403 Forbidden",
        _ => "404 Not Found",
    }
}
