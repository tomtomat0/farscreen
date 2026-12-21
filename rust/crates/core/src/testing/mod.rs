//! Fakes for every service, and helpers for tests.
//!
//! Tests of the control plane use `#[tokio::test(flavor = "local", start_paused = true)]`: time
//! stands still while anything can run and then jumps to the next timer. [`settle`] waits until
//! everything has reacted. Tests with real sockets must not pause the time, because it would jump
//! ahead while they wait for the network.
//!
//! A fake records what it is asked for, shows it in public fields, and lets the test send events.
//! Its [`Answers`] make a method fail or wait. Like real operations, calls count from the moment
//! they are awaited.

mod basics;
mod decode;
mod engine;
mod files;
mod http;
mod receivers;
mod samples;
mod services;
mod streams;

pub use basics::*;
pub use decode::*;
pub use engine::*;
pub use files::*;
pub use http::*;
pub use receivers::*;
pub use samples::*;
pub use services::*;
pub use streams::*;

use crate::{Event, EventStream, Result};
use farscreen_model::{ErrorCode, FarscreenError};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::future::pending;
use std::rc::Rc;
use std::time::Duration;
use tokio::sync::oneshot;

/// Waits until no task can go on. Needs paused time, of which it takes 1 ms; blocking work is
/// waited for too.
pub async fn settle() {
    // Paused time only moves when there is nothing else to do.
    tokio::time::sleep(Duration::from_millis(1)).await;
}

/// The events that wait now.
pub fn drain<E: Event>(stream: &mut EventStream<E>) -> Vec<E> {
    std::iter::from_fn(|| stream.try_recv()).collect()
}

/// How the next calls of a method end, in order. Calls without an instruction succeed at once.
#[derive(Clone, Default)]
pub struct Answers(Rc<RefCell<VecDeque<Answer>>>);

enum Answer {
    Ready(Result<()>),
    Held(oneshot::Receiver<Result<()>>),
}

impl Answers {
    /// The next call succeeds. For tests where only a later one fails.
    pub fn pass(&self) {
        self.0.borrow_mut().push_back(Answer::Ready(Ok(())));
    }

    pub fn fail(&self, code: ErrorCode, message: &str) {
        let error = FarscreenError::new(code, message);
        self.0.borrow_mut().push_back(Answer::Ready(Err(error)));
    }

    /// The next call waits for the test.
    #[must_use = "without it the call waits for ever"]
    pub fn hold(&self) -> Held {
        let (send, receive) = oneshot::channel();
        self.0.borrow_mut().push_back(Answer::Held(receive));
        Held(send)
    }

    /// For the fake: the outcome of one call.
    pub async fn next(&self) -> Result<()> {
        let answer = self.0.borrow_mut().pop_front();
        match answer {
            None => Ok(()),
            Some(Answer::Ready(result)) => result,
            Some(Answer::Held(result)) => match result.await {
                Ok(result) => result,
                Err(_) => pending().await,
            },
        }
    }
}

/// A call that waits. Dropping this leaves it waiting for ever.
pub struct Held(oneshot::Sender<Result<()>>);

impl Held {
    pub fn release(self) {
        let _ = self.0.send(Ok(()));
    }

    pub fn fail(self, code: ErrorCode, message: &str) {
        let _ = self.0.send(Err(FarscreenError::new(code, message)));
    }

    /// The caller gave up.
    pub fn is_cancelled(&self) -> bool {
        self.0.is_closed()
    }
}

#[cfg(test)]
mod tests;
