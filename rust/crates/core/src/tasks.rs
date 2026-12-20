use crate::{Lease, Result, Task};
use farscreen_model::{ErrorCode, FarscreenError};
use futures_util::FutureExt;
use std::any::Any;
use std::error::Error;
use std::future::Future;
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::Duration;
use tokio::runtime::{Builder, LocalOptions, LocalRuntime};

/// What the user reads when code of ours broke. The cause is in the log.
pub(crate) const BROKEN: &str = "Something went wrong inside Farscreen.";

/// Seconds to wait after the first, second, ... panic of a supervised task.
const RESTART_AFTER: [u64; 5] = [0, 1, 5, 15, 60];
/// A task that ran this long before it broke counts as healthy again.
const HEALTHY: Duration = Duration::from_secs(300);

/// The runtime of the core thread: that one thread and at most 8 short-lived ones for
/// [`blocking`]. There are no worker threads.
pub fn local_runtime() -> io::Result<LocalRuntime> {
    Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(8)
        .thread_keep_alive(Duration::from_secs(5))
        .thread_name("farscreen-blocking")
        .build_local(LocalOptions::default())
}

/// Runs something nobody waits for. Errors and panics go to the log.
pub fn spawn_logged(what: &'static str, task: impl Future<Output = Result<()>> + 'static) {
    tokio::task::spawn_local(logged(what, task));
}

/// Like [`spawn_logged`], but the task ends when the lease is dropped.
pub fn spawn_scoped(what: &'static str, task: impl Future<Output = Result<()>> + 'static) -> Lease {
    let handle = tokio::task::spawn_local(logged(what, task));
    Lease::new(move || handle.abort())
}

/// For tasks that live as long as the app: starts `make` again when it panics, at the latest after
/// a minute. Returning ends it for good, and so does dropping the lease.
pub fn supervise(what: &'static str, mut make: impl FnMut() -> Task<()> + 'static) -> Lease {
    let handle = tokio::task::spawn_local(async move {
        let mut failures = 0;
        loop {
            let started = tokio::time::Instant::now();
            // The call itself can panic too, so it belongs inside.
            let run = AssertUnwindSafe(async { make().await }).catch_unwind();
            let Err(panic) = run.await else { return };
            if started.elapsed() >= HEALTHY {
                failures = 0;
            }
            let wait = RESTART_AFTER[failures.min(RESTART_AFTER.len() - 1)];
            failures += 1;
            tracing::error!(
                "{what} broke, starting again in {wait} s: {}",
                panic_text(&*panic)
            );
            tokio::time::sleep(Duration::from_secs(wait)).await;
        }
    });
    Lease::new(move || handle.abort())
}

/// Runs short blocking work (files, a little computing) on the pool. Dropping the task does not
/// stop work that has begun. Nothing that can hang belongs here: the pool has 8 threads.
pub fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Task<Result<T>> {
    Box::pin(async move {
        match tokio::task::spawn_blocking(work).await {
            Ok(result) => result,
            Err(error) => Err(FarscreenError::new(ErrorCode::Internal, BROKEN).with_source(error)),
        }
    })
}

/// The result of `task`, or `error()` when it takes longer than `limit`. It is cancelled then; a
/// panic while it cleans up goes to the log. A panic of the running task reaches the caller.
pub async fn within<T>(
    limit: Duration,
    task: impl Future<Output = Result<T>>,
    error: impl FnOnce() -> FarscreenError,
) -> Result<T> {
    let mut task = Box::pin(task);
    match tokio::time::timeout(limit, &mut task).await {
        Ok(result) => result,
        Err(_) => {
            drop_caught("cancelled work", task);
            Err(error())
        }
    }
}

/// Drops something foreign without letting a panic out.
pub(crate) fn drop_caught(what: &str, value: impl Sized) {
    if let Err(panic) = catch_unwind(AssertUnwindSafe(|| drop(value))) {
        tracing::error!("{what} broke while it ended: {}", panic_text(&*panic));
    }
}

async fn logged(what: &'static str, task: impl Future<Output = Result<()>>) {
    match AssertUnwindSafe(task).catch_unwind().await {
        Ok(Ok(())) => {}
        Ok(Err(error)) if error.code == ErrorCode::Cancelled => {}
        Ok(Err(error)) => tracing::warn!("{what} failed: {}", with_causes(&error)),
        Err(panic) => tracing::error!("{what} broke: {}", panic_text(&*panic)),
    }
}

/// The message and everything that led to it, for the log.
pub(crate) fn with_causes(error: &(dyn Error + 'static)) -> String {
    let mut text = error.to_string();
    let mut cause = error.source();
    while let Some(error) = cause {
        text += &format!(" ({error})");
        cause = error.source();
    }
    text
}

pub(crate) fn panic_text(panic: &(dyn Any + Send)) -> &str {
    (panic.downcast_ref::<&str>().copied())
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("no message")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::settle;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    #[tokio::test(flavor = "local", start_paused = true)]
    async fn a_limit_cancels_the_work() {
        let undone = Rc::new(Cell::new(false));
        let guard = Lease::new({
            let undone = undone.clone();
            move || undone.set(true)
        });
        let work = async move {
            let _guard = guard;
            std::future::pending::<Result<()>>().await
        };
        let late = || FarscreenError::new(ErrorCode::Unreachable, "late");
        let error = within(Duration::from_secs(20), work, late).await;
        assert_eq!(error.unwrap_err().message, "late");
        assert!(undone.get());
        let quick = within(Duration::from_secs(1), async { Ok(5) }, late).await;
        assert_eq!(quick.unwrap(), 5);
    }

    #[tokio::test(flavor = "local", start_paused = true)]
    async fn cancelled_work_may_break_while_it_ends() {
        let late = || FarscreenError::new(ErrorCode::Unreachable, "late");
        let work = async {
            let _guard = Lease::new(|| panic!("boom"));
            std::future::pending::<Result<()>>().await
        };
        let error = within(Duration::from_secs(1), work, late).await;
        assert_eq!(error.unwrap_err().message, "late");
    }

    #[tokio::test(flavor = "local", start_paused = true)]
    async fn a_broken_task_starts_again() {
        let runs = Rc::new(RefCell::new(Vec::new()));
        let begin = tokio::time::Instant::now();
        let lease = supervise("test", {
            let runs = runs.clone();
            move || {
                runs.borrow_mut().push(begin.elapsed().as_secs());
                assert!(runs.borrow().len() > 1, "before the first await");
                Box::pin(async { panic!("later") })
            }
        });
        tokio::time::sleep(Duration::from_secs(30)).await;
        assert_eq!(*runs.borrow(), [0, 0, 1, 6, 21]);
        drop(lease);
        tokio::time::sleep(Duration::from_secs(600)).await;
        assert_eq!(runs.borrow().len(), 5);
    }

    #[tokio::test(flavor = "local", start_paused = true)]
    async fn spawned_work_survives_panics_and_ends_with_its_lease() {
        let done = Rc::new(Cell::new(0));
        spawn_logged("broken", async { panic!("boom") });
        spawn_logged("failing", async {
            Err(FarscreenError::new(ErrorCode::Busy, "no"))
        });
        let count = || {
            let done = done.clone();
            async move {
                tokio::time::sleep(Duration::from_secs(1)).await;
                done.set(done.get() + 1);
                Ok(())
            }
        };
        let kept = spawn_scoped("kept", count());
        drop(spawn_scoped("dropped", count()));
        settle().await;
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(done.get(), 1);
        drop(kept);
    }

    #[tokio::test(flavor = "local")]
    async fn blocking_work_reports_results_and_panics() {
        assert_eq!(blocking(|| Ok(1)).await.unwrap(), 1);
        let error = blocking(|| -> Result<()> { panic!("boom") }).await;
        assert_eq!(error.unwrap_err().message, BROKEN);
    }

    #[test]
    fn the_runtime_runs_local_tasks() {
        let done = local_runtime().unwrap().block_on(async {
            let value = Rc::new(3);
            tokio::task::spawn_local(async move { *value }).await
        });
        assert_eq!(done.unwrap(), 3);
    }

    #[test]
    fn causes_are_listed() {
        let error = FarscreenError::new(ErrorCode::Internal, "No port.")
            .with_source(io::Error::other("in use"));
        assert_eq!(with_causes(&error), "No port. (in use)");
    }
}
