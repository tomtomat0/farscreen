//! Serves the receiver page as it is, and speaks its WebSocket protocol.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Result;
use farscreen_rtc::rtc::RtcSignal;
use farscreen_video::Timestamp;
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

use crate::cast::{Cast, print};

/// The messages of the page that matter here (`ReceiverToServer` in src/shared/web.ts).
#[derive(Deserialize)]
#[serde(tag = "t", rename_all_fields = "camelCase")]
enum FromPage {
    #[serde(rename = "hello")]
    Hello,
    #[serde(rename = "rtc.signal")]
    Signal {
        session_id: String,
        signal: RtcSignal,
    },
    #[serde(rename = "rtc.state")]
    State { session_id: String, state: String },
    #[serde(other)]
    Other,
}

pub struct Server {
    pub web: PathBuf,
    pub cast: Arc<Cast>,
}

impl Server {
    /// Only for this computer, because the page gets the screen without being asked for a code.
    pub async fn run(self: Arc<Self>, port: u16) -> Result<()> {
        let listener = TcpListener::bind(("127.0.0.1", port)).await?;
        print(json!({ "open": format!("http://127.0.0.1:{port}/") }));
        loop {
            let (stream, _) = listener.accept().await?;
            let server = self.clone();
            tokio::spawn(async move {
                if let Err(err) = server.serve(stream).await {
                    tracing::debug!(%err, "a browser connection ended");
                }
            });
        }
    }

    async fn serve(&self, mut stream: TcpStream) -> Result<()> {
        // Only a look: the WebSocket library has to read the request itself.
        let mut head = [0; 4096];
        let length = stream.peek(&mut head).await?;
        let head = String::from_utf8_lossy(&head[..length]).into_owned();
        let path = head.split(' ').nth(1).unwrap_or("/").to_owned();
        if path == "/ws" {
            return self.page(stream).await;
        }
        let file = match path.as_str() {
            "/" => Some(("receiver.html", "text/html; charset=utf-8")),
            "/receiver.js" => Some(("receiver.js", "text/javascript; charset=utf-8")),
            "/receiver.css" => Some(("receiver.css", "text/css; charset=utf-8")),
            _ => None,
        };
        let (status, mime, body) = match file {
            Some((name, mime)) => ("200 OK", mime, tokio::fs::read(self.web.join(name)).await?),
            None if path.starts_with("/test/") => {
                let answer = self.test(&path).to_string().into_bytes();
                ("200 OK", "application/json", answer)
            }
            None => ("404 Not Found", "text/plain", Vec::new()),
        };
        let mut request = vec![0; length];
        stream.read_exact(&mut request).await?;
        let head = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(head.as_bytes()).await?;
        stream.write_all(&body).await?;
        stream.shutdown().await?;
        Ok(())
    }

    /// Controls for the measuring scripts.
    fn test(&self, path: &str) -> Value {
        match path.split_once('?').unwrap_or((path, "")) {
            // The clock that examples/pattern.rs stamps its pictures with, in milliseconds.
            ("/test/clock", _) => return json!({ "ms": Timestamp::now().0 as f64 / 10_000.0 }),
            ("/test/limit", query) => {
                let kbps = query.strip_prefix("kbps=").and_then(|v| v.parse().ok());
                let kbps = kbps.unwrap_or(0);
                self.cast.limit_kbps.store(kbps, Ordering::Relaxed);
                print(json!({ "limitKbps": kbps }));
            }
            ("/test/restart-ice", _) => self.cast.restart_ice(),
            _ => {}
        }
        self.cast.report()
    }

    async fn page(&self, stream: TcpStream) -> Result<()> {
        let mut session = String::new();
        let result = self.talk(stream, &mut session).await;
        self.cast.end(&session);
        result
    }

    async fn talk(&self, stream: TcpStream, session: &mut String) -> Result<()> {
        let (mut out, mut inbox) = tokio_tungstenite::accept_async(stream).await?.split();
        let (to_page, mut outbox) = mpsc::unbounded_channel::<Value>();
        let mut ping = tokio::time::interval(Duration::from_secs(5));
        loop {
            let message = tokio::select! {
                Some(value) = outbox.recv() => {
                    out.send(Message::text(value.to_string())).await?;
                    continue;
                }
                _ = ping.tick() => {
                    out.send(Message::text(json!({ "t": "ping" }).to_string())).await?;
                    continue;
                }
                message = inbox.next() => message,
            };
            let Some(Ok(message)) = message else {
                return Ok(());
            };
            let Message::Text(text) = message else {
                continue;
            };
            match serde_json::from_str(&text) {
                Ok(FromPage::Hello) => {
                    let _ = to_page.send(json!({
                        "t": "welcome", "v": 1, "hostName": "Example", "receiverId": "example",
                    }));
                    *session = self.cast.start(&to_page)?;
                }
                Ok(FromPage::Signal { session_id, signal }) => {
                    self.cast.signal(&session_id, signal);
                }
                Ok(FromPage::State { session_id, state }) => {
                    print(json!({ "session": session_id, "pageState": state }));
                }
                Ok(FromPage::Other) => {}
                Err(err) => tracing::warn!(%err, "unexpected message"),
            }
        }
    }
}
