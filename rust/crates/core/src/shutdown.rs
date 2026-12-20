use crate::tasks::{drop_caught, panic_text, with_causes};
use crate::{Result, Task};
use futures_util::FutureExt;
use std::future::Future;
use std::io;
use std::panic::AssertUnwindSafe;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

/// One part of the shutdown.
pub struct Step {
    pub name: &'static str,
    pub limit: Duration,
    pub run: Task<Result<()>>,
}

impl Step {
    pub fn new(
        name: &'static str,
        limit_ms: u64,
        run: impl Future<Output = Result<()>> + 'static,
    ) -> Self {
        Self {
            name,
            limit: Duration::from_millis(limit_ms),
            run: Box::pin(run),
        }
    }
}

/// Runs the steps in order. One that fails, panics or takes too long is logged, and the next one
/// runs, also when the cleanup of a cancelled step panics. Returns the names and problems of those.
///
/// A limit only acts while the step waits. Against one that blocks the thread there is the
/// [`Watchdog`].
pub async fn run_steps(steps: Vec<Step>) -> Vec<(&'static str, String)> {
    let mut problems = Vec::new();
    for Step { name, limit, run } in steps {
        let started = tokio::time::Instant::now();
        let mut run = Box::pin(AssertUnwindSafe(run).catch_unwind());
        let outcome = tokio::time::timeout(limit, &mut run).await;
        drop_caught(name, run);
        let problem = match outcome {
            Ok(Ok(Ok(()))) => {
                tracing::debug!("{name}: {} ms", started.elapsed().as_millis());
                continue;
            }
            Ok(Ok(Err(error))) => with_causes(&error),
            Ok(Err(panic)) => panic_text(&*panic).to_owned(),
            Err(_) => format!("timed out after {} ms", limit.as_millis()),
        };
        tracing::warn!("shutdown, {name}: {problem}");
        problems.push((name, problem));
    }
    problems
}

/// Acts on a thread of its own when the shutdown hangs, even if the core thread is stuck.
/// Dropping it calls it off.
pub struct Watchdog(#[expect(dead_code, reason = "only its end is noticed")] mpsc::Sender<()>);

impl Watchdog {
    pub fn start(after: Duration, expired: impl FnOnce() + Send + 'static) -> io::Result<Self> {
        let (alive, gone) = mpsc::channel();
        let deadline = Instant::now() + after;
        std::thread::Builder::new()
            .name("watchdog".into())
            .spawn(move || {
                let left = deadline.saturating_duration_since(Instant::now());
                if gone.recv_timeout(left) == Err(RecvTimeoutError::Timeout) {
                    expired();
                }
            })?;
        Ok(Self(alive))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use farscreen_model::{ErrorCode, FarscreenError};
    use std::cell::RefCell;
    use std::rc::Rc;

    #[tokio::test(flavor = "local", start_paused = true)]
    async fn shutdown_continues_past_failing_and_hanging_steps() {
        let done = Rc::new(RefCell::new(Vec::new()));
        let note = |name| {
            let done = done.clone();
            async move {
                done.borrow_mut().push(name);
                Ok(())
            }
        };
        let problems = run_steps(vec![
            Step::new("first", 100, note("first")),
            Step::new("fails", 100, async {
                Err(FarscreenError::new(ErrorCode::Internal, "no"))
            }),
            Step::new("hangs", 30, std::future::pending()),
            Step::new("breaks", 100, async { panic!("boom") }),
            Step::new("hangs and breaks", 30, async {
                let _guard = crate::Lease::new(|| panic!("boom"));
                std::future::pending().await
            }),
            Step::new("last", 100, note("last")),
        ])
        .await;
        assert_eq!(*done.borrow(), ["first", "last"]);
        assert_eq!(
            problems,
            [
                ("fails", "no".to_owned()),
                ("hangs", "timed out after 30 ms".to_owned()),
                ("breaks", "boom".to_owned()),
                ("hangs and breaks", "timed out after 30 ms".to_owned()),
            ]
        );
    }

    #[test]
    fn the_watchdog_acts_unless_it_is_called_off() {
        let (fired, events) = mpsc::channel();
        let quiet = Watchdog::start(Duration::from_millis(40), {
            let fired = fired.clone();
            move || fired.send("quiet").unwrap()
        });
        drop(quiet.unwrap());
        let _loud = Watchdog::start(Duration::from_millis(80), move || {
            fired.send("loud").unwrap();
        });
        assert_eq!(events.recv_timeout(Duration::from_secs(5)), Ok("loud"));
        assert!(events.try_recv().is_err());
    }
}
