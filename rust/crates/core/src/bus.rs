use crate::tasks::{BROKEN, panic_text, with_causes};
use crate::{Lease, Result, Task};
use farscreen_model::{Command, CommandOrigin, CommandResult, CommandType, ErrorCode, Settings};
use futures_util::FutureExt;
use std::cell::RefCell;
use std::collections::HashMap;
use std::future::ready;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::{Rc, Weak};

type Handler = Rc<dyn Fn(Command, CommandOrigin) -> Task<Result<()>>>;

/// Brings each command to the service that registered for it, and its outcome back.
pub struct CommandBus {
    me: Weak<Self>,
    settings: Box<dyn Fn() -> Rc<Settings>>,
    handlers: RefCell<HashMap<CommandType, Handler>>,
    refusals: RefCell<Vec<Refusal>>,
}

struct Refusal {
    id: Rc<()>,
    origins: &'static [CommandOrigin],
    text: &'static str,
}

impl CommandBus {
    /// `settings` decide what a phone may do.
    pub fn new(settings: impl Fn() -> Rc<Settings> + 'static) -> Rc<Self> {
        Rc::new_cyclic(|me| Self {
            me: me.clone(),
            settings: Box::new(settings),
            handlers: RefCell::default(),
            refusals: RefCell::default(),
        })
    }

    /// `handler` is called inside `execute`, in the order of the commands; the task it returns
    /// overlaps with others. So what must keep the order goes before the first `await`, best
    /// into the mailbox of its owner.
    ///
    /// # Panics
    /// On a second handler for the same type: that is a mistake in the wiring.
    pub fn register(
        &self,
        types: &[CommandType],
        handler: impl Fn(Command, CommandOrigin) -> Task<Result<()>> + 'static,
    ) {
        let handler: Handler = Rc::new(handler);
        let mut handlers = self.handlers.borrow_mut();
        for &kind in types {
            let old = handlers.insert(kind, handler.clone());
            assert!(old.is_none(), "two handlers for \"{kind}\"");
        }
    }

    /// Types that no service handles.
    pub fn unhandled(&self) -> Vec<CommandType> {
        let handlers = self.handlers.borrow();
        let all = CommandType::ALL.iter().copied();
        all.filter(|kind| !handlers.contains_key(kind)).collect()
    }

    /// Refuses commands from `origins` until the lease is dropped, for standby and shutdown.
    /// Those that have started go on.
    pub fn refuse(&self, origins: &'static [CommandOrigin], text: &'static str) -> Lease {
        let id = Rc::new(());
        self.refusals.borrow_mut().push(Refusal {
            id: id.clone(),
            origins,
            text,
        });
        let me = self.me.clone();
        Lease::new(move || {
            if let Some(bus) = me.upgrade() {
                let mut refusals = bus.refusals.borrow_mut();
                refusals.retain(|r| !Rc::ptr_eq(&r.id, &id));
            }
        })
    }

    /// Starts the command at once, in a task of its own. The returned task only waits for the
    /// outcome: dropping it cancels nothing.
    pub fn execute(&self, command: Command, origin: CommandOrigin) -> Task<CommandResult> {
        let kind = command.command_type();
        let handler = match self.handler(kind, origin) {
            Ok(handler) => handler,
            Err(refusal) => return Box::pin(ready(refusal)),
        };
        // Only the type is ever logged: commands carry passwords and typed text.
        let task = match catch_unwind(AssertUnwindSafe(|| handler(command, origin))) {
            Ok(task) => task,
            Err(panic) => return Box::pin(ready(broke(kind, &*panic))),
        };
        let running = tokio::task::spawn_local(async move {
            match AssertUnwindSafe(task).catch_unwind().await {
                Ok(Ok(())) => CommandResult::OK,
                Ok(Err(error)) => {
                    if !kind.is_input() {
                        tracing::warn!("command \"{kind}\" failed: {}", with_causes(&error));
                    }
                    error.into()
                }
                Err(panic) => broke(kind, &*panic),
            }
        });
        Box::pin(async move {
            let stopped = |_| CommandResult::failed(ErrorCode::Cancelled, "Farscreen is stopping.");
            running.await.unwrap_or_else(stopped)
        })
    }

    fn handler(&self, kind: CommandType, origin: CommandOrigin) -> Result<Handler, CommandResult> {
        if let Some(refusal) = self
            .refusals
            .borrow()
            .iter()
            .find(|r| r.origins.contains(&origin))
        {
            return Err(CommandResult::failed(ErrorCode::Cancelled, refusal.text));
        }
        if origin == CommandOrigin::Remote
            && let Some(refusal) = kind.refusal_for_remote(&(self.settings)())
        {
            return Err(refusal);
        }
        self.handlers.borrow().get(&kind).cloned().ok_or_else(|| {
            tracing::warn!("no handler for command \"{kind}\"");
            CommandResult::failed(ErrorCode::Internal, format!("Nothing handles \"{kind}\"."))
        })
    }
}

fn broke(kind: CommandType, panic: &(dyn std::any::Any + Send)) -> CommandResult {
    tracing::error!("command \"{kind}\" broke: {}", panic_text(panic));
    CommandResult::failed(ErrorCode::Internal, BROKEN)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::settle;
    use farscreen_model::FarscreenError;
    use std::cell::Cell;
    use std::time::Duration;

    const QUIT: Command = Command::AppQuit;
    const PAUSE: Command = Command::MediaPause;

    fn bus() -> (Rc<CommandBus>, Rc<RefCell<Settings>>) {
        let settings = Rc::new(RefCell::new(Settings::default()));
        let read = settings.clone();
        let bus = CommandBus::new(move || Rc::new(read.borrow().clone()));
        (bus, settings)
    }

    fn fine(_: Command, _: CommandOrigin) -> Task<Result<()>> {
        Box::pin(ready(Ok(())))
    }

    fn text() -> Command {
        Command::InputText { text: "x".into() }
    }

    #[tokio::test(flavor = "local")]
    async fn command_bus_enforces_the_remote_allow_list_and_maps_errors() {
        use CommandOrigin::{Panel, Remote};
        let (bus, settings) = bus();
        bus.register(&[CommandType::AppQuit, CommandType::InputText], fine);
        bus.register(&[CommandType::MediaPause], |_, _| {
            let busy = FarscreenError::new(ErrorCode::Busy, "Receiver is busy.");
            Box::pin(ready(Err(busy)))
        });
        assert_eq!(bus.execute(QUIT, Panel).await, CommandResult::OK);
        assert!(!bus.execute(QUIT, Remote).await.ok);
        assert_eq!(
            bus.execute(PAUSE, Remote).await,
            CommandResult::failed(ErrorCode::Busy, "Receiver is busy.")
        );
        assert!(!bus.execute(text(), Remote).await.ok);
        settings.borrow_mut().remote_input_enabled = true;
        assert!(bus.execute(text(), Remote).await.ok);
        settings.borrow_mut().remote_enabled = false;
        assert!(!bus.execute(PAUSE, Remote).await.ok);
        let unhandled = bus.execute(Command::MediaNext, Panel).await;
        assert_eq!(unhandled.error_code, Some(ErrorCode::Internal));
        assert_eq!(bus.unhandled().len(), CommandType::ALL.len() - 3);
    }

    #[tokio::test(flavor = "local", start_paused = true)]
    async fn commands_start_in_order_overlap_and_outlive_the_caller() {
        let (bus, _) = bus();
        let log = Rc::new(RefCell::new(Vec::new()));
        let seen = log.clone();
        bus.register(&[CommandType::MediaSeek], move |command, _| {
            let Command::MediaSeek { position_sec } = command else {
                unreachable!()
            };
            let log = seen.clone();
            log.borrow_mut().push(format!("start {position_sec}"));
            Box::pin(async move {
                tokio::time::sleep(Duration::from_secs_f64(position_sec)).await;
                log.borrow_mut().push(format!("end {position_sec}"));
                Ok(())
            })
        });
        for position_sec in [3.0, 1.0, 2.0] {
            drop(bus.execute(Command::MediaSeek { position_sec }, CommandOrigin::Panel));
        }
        assert_eq!(*log.borrow(), ["start 3", "start 1", "start 2"]);
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(log.borrow()[3..], ["end 1", "end 2", "end 3"]);
    }

    #[tokio::test(flavor = "local")]
    async fn a_handler_that_breaks_answers_with_an_error() {
        let (bus, _) = bus();
        bus.register(&[CommandType::AppQuit], |_, _| panic!("early"));
        bus.register(&[CommandType::MediaPause], |_, _| {
            Box::pin(async { panic!("late") })
        });
        for command in [QUIT, PAUSE] {
            let result = bus.execute(command, CommandOrigin::Tray).await;
            assert_eq!(result, CommandResult::failed(ErrorCode::Internal, BROKEN));
        }
    }

    #[tokio::test(flavor = "local")]
    async fn work_that_breaks_while_it_ends_answers_with_an_error() {
        let (bus, _) = bus();
        bus.register(&[CommandType::MediaPause], |_, _| {
            let guard = Lease::new(|| panic!("boom"));
            Box::pin(async move {
                let _guard = guard;
                Ok(())
            })
        });
        let result = bus.execute(PAUSE, CommandOrigin::Panel).await;
        assert_eq!(result, CommandResult::failed(ErrorCode::Internal, BROKEN));
    }

    #[tokio::test(flavor = "local")]
    async fn a_handler_may_use_the_bus() {
        let (bus, _) = bus();
        let me = Rc::downgrade(&bus);
        bus.register(&[CommandType::AppQuit], move |_, _| {
            let bus = me.upgrade().unwrap();
            bus.register(&[CommandType::MediaPause], fine);
            let refusal = bus.refuse(CommandOrigin::ALL, "Not now.");
            let refused = bus.execute(PAUSE, CommandOrigin::Internal);
            drop(refusal);
            let inner = bus.execute(PAUSE, CommandOrigin::Internal);
            Box::pin(async move {
                assert!(!refused.await.ok && inner.await.ok);
                Ok(())
            })
        });
        let result = bus.execute(QUIT, CommandOrigin::Panel).await;
        assert_eq!(result, CommandResult::OK);
    }

    #[tokio::test(flavor = "local")]
    async fn commands_are_refused_while_somebody_asks_for_it() {
        use CommandOrigin::{Internal, Panel, Remote};
        let (bus, _) = bus();
        let runs = Rc::new(Cell::new(0));
        let count = runs.clone();
        bus.register(&[CommandType::MediaPause], move |_, _| {
            count.set(count.get() + 1);
            Box::pin(ready(Ok(())))
        });
        let standby = bus.refuse(&[Remote], "The computer is going to sleep.");
        let stopping = bus.refuse(&[Remote, Panel], "Farscreen is stopping.");
        assert!(!bus.execute(PAUSE, Panel).await.ok);
        assert!(bus.execute(PAUSE, Internal).await.ok);
        drop(stopping);
        assert!(bus.execute(PAUSE, Panel).await.ok);
        let refused = bus.execute(PAUSE, Remote).await;
        assert_eq!(
            refused.error.as_deref(),
            Some("The computer is going to sleep.")
        );
        drop(standby);
        assert!(bus.execute(PAUSE, Remote).await.ok);
        settle().await;
        assert_eq!(runs.get(), 3);
    }

    #[test]
    #[should_panic(expected = "two handlers for \"app.quit\"")]
    fn a_second_handler_is_a_mistake() {
        let (bus, _) = bus();
        bus.register(&[CommandType::AppQuit], fine);
        bus.register(&[CommandType::AppQuit], fine);
    }
}
