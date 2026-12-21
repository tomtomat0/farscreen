//! The socket under every connection: counts connections and writes `HTTP/1.1` where hyper wrote
//! `HTTP/1.0` (ARCHITECTURE 4.2).
//!
//! hyper adds chunked encoding to every HTTP/1.1 answer without a length and leaves it out only
//! for HTTP/1.0. TVs got `HTTP/1.1 200` without length and without chunks from Node, so a live
//! answer is marked as 1.0 and its first line is corrected here. Answers to HTTP/1.0 requests get
//! the same correction, because Node always said 1.1.
//!
//! hyper wants the socket of a connection with upgrades to be `Send`, so the state shared with the
//! request handler is in `Arc` atomics, the one exception to the `Rc` rule.
//!
//! A live answer ends with the connection, so a reader that stopped reading would keep it for ever:
//! hyper polls the body, which streams ends for such a reader, only when it can write. Writes of a
//! live connection that make no progress for a while therefore end it with an error.
//!
//! Vectored writes stay on (hyper's default): the head is the first slice of such a write, and
//! the correction is written by itself before it. A 512 MB file went at 540 to 700 MB/s this way
//! against 250 to 280 MB/s from the TypeScript server, both to Windows' curl over loopback.

use futures_util::task::AtomicWaker;
use std::future::{Future, poll_fn};
use std::io::{self, IoSlice};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::task::{Context, Poll, ready};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::time::Sleep;

const OLD: &[u8] = b"HTTP/1.0 ";

/// What the request handler and the socket of one connection share.
#[derive(Default)]
pub struct Shared {
    /// Set right before an answer whose head says HTTP/1.0 is handed to hyper.
    patch: AtomicBool,
    /// Flushes that hyper asked for. hyper only flushes the socket when its own buffer is empty.
    flushes: AtomicU64,
    flushed: AtomicWaker,
    /// The connection carries a live answer, which ends with it.
    live: AtomicBool,
}

impl Shared {
    /// Waits until hyper has written everything it holds, so that the next head starts a write
    /// and nothing of an earlier answer comes before it. Then the next head gets `HTTP/1.1`.
    ///
    /// hyper 1.13 reads a pipelined request only after the answer before it was flushed (read in
    /// `src/proto/h1/conn.rs`: `poll_flush` finishes the socket's flush before `try_keep_alive`
    /// lets reading start again), so this is a guard against a later hyper: the pipelined test
    /// passed without it too. It costs one turn of hyper's loop.
    pub async fn patch_next_head(&self) {
        let start = self.flushes.load(Ordering::Acquire);
        poll_fn(|cx| {
            self.flushed.register(cx.waker());
            if self.flushes.load(Ordering::Acquire) > start {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
        self.patch.store(true, Ordering::Release);
    }

    /// From now on writes that make no progress for the stall limit end the connection.
    pub fn mark_live(&self) {
        self.live.store(true, Ordering::Release);
    }
}

/// Holds one place among the connections, and gives it back when dropped.
pub struct Slot {
    total: Arc<AtomicUsize>,
    address: Option<Arc<AtomicUsize>>,
}

impl Slot {
    /// Takes a place unless `total` or `address` (when counted) has reached its limit.
    pub fn take(
        total: &Arc<AtomicUsize>,
        max_total: usize,
        address: Option<(&Arc<AtomicUsize>, usize)>,
    ) -> Option<Self> {
        let address = match address {
            Some((count, max)) => {
                if count.fetch_add(1, Ordering::AcqRel) >= max {
                    count.fetch_sub(1, Ordering::AcqRel);
                    return None;
                }
                Some(count.clone())
            }
            None => None,
        };
        if total.fetch_add(1, Ordering::AcqRel) >= max_total {
            total.fetch_sub(1, Ordering::AcqRel);
            if let Some(count) = address {
                count.fetch_sub(1, Ordering::AcqRel);
            }
            return None;
        }
        Some(Self {
            total: total.clone(),
            address,
        })
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.total.fetch_sub(1, Ordering::AcqRel);
        if let Some(count) = &self.address {
            count.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

/// A TCP connection as hyper sees it.
pub struct Socket {
    stream: TcpStream,
    shared: Arc<Shared>,
    /// Bytes of the corrected first line that are still to be written.
    head: Option<([u8; 8], usize)>,
    /// How long a write of a live answer may wait for the reader.
    stall_limit: Duration,
    /// Runs while a write of a live answer waits.
    stalled: Option<Pin<Box<Sleep>>>,
    _slot: Slot,
}

impl Socket {
    /// Wraps an accepted stream that holds `slot`. A write of a live answer that waits longer than
    /// `stall_limit` fails.
    pub fn new(stream: TcpStream, shared: Arc<Shared>, slot: Slot, stall_limit: Duration) -> Self {
        Self {
            stream,
            shared,
            head: None,
            stall_limit,
            stalled: None,
            _slot: slot,
        }
    }

    /// Passes the outcome of a write on, unless a live answer has waited too long for its reader.
    fn watch(
        &mut self,
        cx: &mut Context<'_>,
        polled: Poll<io::Result<usize>>,
    ) -> Poll<io::Result<usize>> {
        if !polled.is_pending() {
            self.stalled = None;
            return polled;
        }
        if !self.shared.live.load(Ordering::Acquire) {
            return polled;
        }
        let limit = self.stall_limit;
        let timer = self
            .stalled
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(limit)));
        if timer.as_mut().poll(cx).is_pending() {
            return Poll::Pending;
        }
        self.stalled = None;
        let error = io::Error::new(io::ErrorKind::TimedOut, "the receiver stopped reading");
        Poll::Ready(Err(error))
    }

    /// Whether the next bytes to write are the corrected first line, starting one when a correction
    /// is due and `data` begins a head.
    fn begin_patch(&mut self, data: &[u8]) -> bool {
        if self.head.is_none() && self.shared.patch.swap(false, Ordering::AcqRel) {
            if data.starts_with(OLD) {
                let mut line = [0; 8];
                line.copy_from_slice(&data[..8]);
                line[7] = b'1';
                self.head = Some((line, 0));
            } else {
                tracing::error!("an answer did not start a write; its first line stays");
            }
        }
        self.head.is_some()
    }

    fn poll_patched(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<usize>> {
        let Some((line, done)) = self.head else {
            return Poll::Ready(Ok(0));
        };
        let polled = Pin::new(&mut self.stream).poll_write(cx, &line[done..]);
        let n = ready!(self.watch(cx, polled))?;
        self.head = (done + n < line.len()).then_some((line, done + n));
        Poll::Ready(Ok(n))
    }
}

impl AsyncRead for Socket {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for Socket {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if !data.is_empty() && this.begin_patch(data) {
            return this.poll_patched(cx);
        }
        let polled = Pin::new(&mut this.stream).poll_write(cx, data);
        this.watch(cx, polled)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        // hyper writes the head as the first slice of its queue.
        if let Some(first) = bufs.iter().find(|b| !b.is_empty())
            && this.begin_patch(first)
        {
            return this.poll_patched(cx);
        }
        let polled = Pin::new(&mut this.stream).poll_write_vectored(cx, bufs);
        this.watch(cx, polled)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        ready!(Pin::new(&mut this.stream).poll_flush(cx))?;
        this.shared.flushes.fetch_add(1, Ordering::AcqRel);
        this.shared.flushed.wake();
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slots_are_limited_and_given_back() {
        let total = Arc::new(AtomicUsize::new(0));
        let one = Arc::new(AtomicUsize::new(0));
        let a = Slot::take(&total, 3, Some((&one, 2))).unwrap();
        let b = Slot::take(&total, 3, Some((&one, 2))).unwrap();
        assert!(Slot::take(&total, 3, Some((&one, 2))).is_none());
        let c = Slot::take(&total, 3, None).unwrap();
        assert!(Slot::take(&total, 3, None).is_none());
        drop((a, b, c));
        assert_eq!(total.load(Ordering::Acquire), 0);
        assert_eq!(one.load(Ordering::Acquire), 0);
    }
}
