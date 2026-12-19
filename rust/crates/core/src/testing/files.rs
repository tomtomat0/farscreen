use crate::{Lease, spawn_scoped};
use bytes::Bytes;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io;
use std::rc::Rc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

/// A real HTTP server on 127.0.0.1 with a few files in memory, for drivers whose receiver, also a
/// simulated one, fetches what it plays. Answers GET and HEAD with single ranges and closes after
/// every answer.
pub struct FileServer {
    port: u16,
    shared: Rc<Shared>,
    _running: Lease,
}

struct Shared {
    /// Path with a slash, then type and content.
    files: BTreeMap<String, (String, Bytes)>,
    requests: RefCell<Vec<String>>,
}

impl FileServer {
    /// `files`: name, MIME type and content.
    pub async fn start(files: &[(&str, &str, Bytes)]) -> io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let file = |(name, mime, data): &(&str, &str, Bytes)| {
            (format!("/{name}"), ((*mime).to_owned(), data.clone()))
        };
        let shared = Rc::new(Shared {
            files: files.iter().map(file).collect(),
            requests: RefCell::default(),
        });
        let server = shared.clone();
        let running = spawn_scoped("test file server", async move {
            while let Ok((socket, _)) = listener.accept().await {
                let server = server.clone();
                tokio::task::spawn_local(async move {
                    // Receivers hang up in the middle all the time.
                    let _ = server.answer(socket).await;
                });
            }
            Ok(())
        });
        Ok(Self {
            port,
            shared,
            _running: running,
        })
    }

    pub fn url(&self, name: &str) -> String {
        format!("http://127.0.0.1:{}/{name}", self.port)
    }

    /// Such as `GET /film.mp4 bytes=0-`, in the order they came.
    pub fn requests(&self) -> Vec<String> {
        self.shared.requests.borrow().clone()
    }
}

impl Shared {
    async fn answer(&self, mut socket: TcpStream) -> io::Result<()> {
        let mut lines = BufReader::new(&mut socket).lines();
        let first = lines.next_line().await?.unwrap_or_default();
        let mut range = None;
        while let Some(line) = lines.next_line().await?.filter(|l| !l.is_empty()) {
            if let Some((name, value)) = line.split_once(':')
                && name.eq_ignore_ascii_case("range")
            {
                range = Some(value.trim().to_owned());
            }
        }
        let mut words = first.split(' ');
        let method = words.next().unwrap_or_default();
        let target = words.next().unwrap_or_default();
        let path = target.split('?').next().unwrap_or_default();
        let request = [Some(method), Some(path), range.as_deref()];
        let request: Vec<_> = request.into_iter().flatten().collect();
        self.requests.borrow_mut().push(request.join(" "));

        let Some((mime, data)) = self.files.get(path) else {
            let head = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            socket.write_all(head.as_bytes()).await?;
            return socket.shutdown().await;
        };
        let size = data.len();
        let (status, extra, part) = match range.map(|range| part_of(&range, size)) {
            None => ("200 OK", String::new(), data.clone()),
            Some(Some((from, to))) => (
                "206 Partial Content",
                format!("Content-Range: bytes {from}-{}/{size}\r\n", to - 1),
                data.slice(from..to),
            ),
            Some(None) => (
                "416 Range Not Satisfiable",
                format!("Content-Range: bytes */{size}\r\n"),
                Bytes::new(),
            ),
        };
        let head = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\n\
             Accept-Ranges: bytes\r\n{extra}Connection: close\r\n\r\n",
            part.len()
        );
        socket.write_all(head.as_bytes()).await?;
        if method != "HEAD" {
            socket.write_all(&part).await?;
        }
        socket.shutdown().await
    }
}

/// Start and end of `bytes=a-b`, `bytes=a-` or `bytes=-n`. `None` when nothing lies in it.
fn part_of(range: &str, size: usize) -> Option<(usize, usize)> {
    let (from, to) = range.strip_prefix("bytes=")?.split_once('-')?;
    let part = match (from, to) {
        ("", last) => (size.saturating_sub(last.parse().ok()?), size),
        (from, "") => (from.parse().ok()?, size),
        (from, to) => {
            let end = to.parse::<usize>().ok()?.saturating_add(1);
            (from.parse().ok()?, end.min(size))
        }
    };
    (part.0 < part.1).then_some(part)
}
