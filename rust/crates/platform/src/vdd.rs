//! Client for the control pipe of the MIT-licensed "Virtual Display Driver" (MttVDD).
//! One UTF-16LE command per connection; replies are 8-bit or UTF-16LE text, possibly mixed with
//! log lines, so the received bytes are searched for the expected word.

use farscreen_core::Task;
use std::io;
use std::rc::Rc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::windows::named_pipe::ClientOptions;
use tokio::sync::Semaphore;
use tokio::time::{Instant, timeout_at};

/// The pipe of the driver.
pub(crate) const VDD_PIPE: &str = r"\\.\pipe\MTTVirtualDisplayPipe";
/// The driver reads at most 127 UTF-16 code units.
const MAX_COMMAND: usize = 120;
const MAX_REPLY: usize = 64 * 1024;
const ERROR_PIPE_BUSY: i32 = 231;
const ERROR_NO_DATA: i32 = 232;

/// What the service needs of the driver.
pub(crate) trait VddLink {
    /// True when the driver is loaded and answers.
    fn ping(&self) -> Task<bool>;
    /// Re-initialises the adapter: virtual monitors leave and come back (at least one).
    fn reload(&self) -> Task<io::Result<()>>;
}

pub(crate) struct VddClient {
    path: String,
    /// The driver serves one client at a time: commands run strictly one after another.
    turn: Rc<Semaphore>,
}

impl VddClient {
    pub fn new(path: &str) -> Self {
        Self {
            path: path.to_owned(),
            turn: Rc::new(Semaphore::new(1)),
        }
    }

    /// What the driver wrote back, without NULs. Fails when the pipe is missing.
    pub fn command(
        &self,
        command: &str,
        wait_for: Option<&'static str>,
        limit: Duration,
    ) -> Task<io::Result<String>> {
        let valid = command.len() <= MAX_COMMAND && valid_command(command);
        let (path, turn, command) = (self.path.clone(), self.turn.clone(), command.to_owned());
        Box::pin(async move {
            if !valid {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid VDD command",
                ));
            }
            let _turn = turn.acquire().await.map_err(io::Error::other)?;
            once(&path, &command, wait_for, limit).await
        })
    }

    fn command_with_retry(&self, command: &'static str, limit: Duration) -> Task<io::Result<()>> {
        let (path, turn) = (self.path.clone(), self.turn.clone());
        let client = Self { path, turn };
        Box::pin(async move {
            let mut attempt = 0;
            loop {
                match client.command(command, None, limit).await {
                    Ok(_) => return Ok(()),
                    // Right after a re-initialisation the pipe is briefly missing or busy.
                    Err(e) if attempt < 4 && transient(&e) => {
                        attempt += 1;
                        tokio::time::sleep(Duration::from_millis(250)).await;
                    }
                    Err(e) => return Err(e),
                }
            }
        })
    }
}

impl VddLink for VddClient {
    fn ping(&self) -> Task<bool> {
        let task = self.command("PING", Some("PONG"), Duration::from_millis(1500));
        // Reaching the pipe at all proves the driver is loaded; PONG only ends the wait early.
        Box::pin(async move { task.await.is_ok() })
    }

    fn reload(&self) -> Task<io::Result<()>> {
        self.command_with_retry("RELOAD_DRIVER", Duration::from_secs(5))
    }
}

/// Upper-case words with underscores, then optionally a space and up to three digits.
fn valid_command(command: &str) -> bool {
    let (word, number) = match command.split_once(' ') {
        Some((word, number)) => (word, Some(number)),
        None => (command, None),
    };
    !word.is_empty()
        && word.bytes().all(|b| b.is_ascii_uppercase() || b == b'_')
        && number
            .is_none_or(|n| (1..=3).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit()))
}

fn transient(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound
        || error.kind() == io::ErrorKind::BrokenPipe
        || matches!(error.raw_os_error(), Some(ERROR_PIPE_BUSY | ERROR_NO_DATA))
}

async fn once(
    path: &str,
    command: &str,
    wait_for: Option<&str>,
    limit: Duration,
) -> io::Result<String> {
    let deadline = Instant::now() + limit;
    let mut pipe = ClientOptions::new().open(path)?;
    let bytes: Vec<u8> = command.encode_utf16().flat_map(u16::to_le_bytes).collect();
    pipe.write_all(&bytes).await?;
    let (mut received, mut buf) = (Vec::new(), [0u8; 4096]);
    loop {
        // A silent driver is not an error: the command was delivered.
        let Ok(read) = timeout_at(deadline, pipe.read(&mut buf)).await else {
            break;
        };
        match read {
            Ok(0) => break,
            Ok(n) => {
                if received.len() + n > MAX_REPLY {
                    break;
                }
                received.extend_from_slice(&buf[..n]);
                if wait_for.is_some_and(|w| text(&received).contains(w)) {
                    break;
                }
            }
            // The driver closed its end after answering.
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => break,
            Err(e) => return Err(e),
        }
    }
    Ok(text(&received))
}

/// The bytes as Latin-1, without NULs: finds ASCII words in 8-bit and UTF-16LE replies alike.
fn text(bytes: &[u8]) -> String {
    bytes
        .iter()
        .filter(|&&b| b != 0)
        .map(|&b| char::from(b))
        .collect()
}
