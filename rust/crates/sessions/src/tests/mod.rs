//! The sessions with fakes of everything they talk to. Nothing here touches the network.

mod cut;
mod live;
mod media;
mod mirror;
mod portal;

use crate::{SessionDeps, SessionTimeouts, Sessions};
use farscreen_core::testing::{
    FakeClock, FakeConnection, FakeDriver, FakeEngine, FakeLive, FakeMedia, FakeRegistry,
    FakeSources, FakeStore, capture_sources, fake_deps, receiver, settle,
};
use farscreen_core::{
    BaseDeps, Drivers, Lease, PipelineEvent, PipelineOutput, RtcLink, spawn_scoped,
};
use farscreen_model::{
    Command, CommandOrigin, CommandResult, MediaItem, Notice, NoticeLevel, Receiver,
    ReceiverFamily, Session, SourceSpec,
};
use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

pub(crate) struct World {
    pub sessions: Rc<Sessions>,
    pub base: BaseDeps,
    pub store: Rc<FakeStore>,
    pub _clock: Rc<FakeClock>,
    pub engine: Rc<FakeEngine>,
    pub live: Rc<FakeLive>,
    pub media: Rc<FakeMedia>,
    pub sources: Rc<FakeSources>,
    pub registry: Rc<FakeRegistry>,
    pub browser: Rc<FakeDriver>,
    pub cast: Rc<FakeDriver>,
    pub dlna: Rc<FakeDriver>,
    pub airplay: Rc<FakeDriver>,
    answering: RefCell<Option<Lease>>,
}

impl World {
    pub fn new() -> Self {
        Self::with(Vec::new(), SessionTimeouts::default())
    }

    pub fn with(items: Vec<MediaItem>, timeouts: SessionTimeouts) -> Self {
        let (base, store, clock) = fake_deps();
        let engine = FakeEngine::new();
        let live = FakeLive::new();
        let media = FakeMedia::new(items);
        let sources = FakeSources::new(capture_sources());
        let registry = FakeRegistry::new();
        let [browser, cast, dlna, airplay] = [
            ReceiverFamily::Browser,
            ReceiverFamily::Cast,
            ReceiverFamily::Dlna,
            ReceiverFamily::Airplay,
        ]
        .map(FakeDriver::new);
        let sessions = Sessions::with_timeouts(
            SessionDeps {
                base: base.clone(),
                engine: engine.clone(),
                sources: sources.clone(),
                registry: registry.clone(),
                drivers: Drivers {
                    browser: browser.clone(),
                    cast: cast.clone(),
                    dlna: dlna.clone(),
                    airplay: airplay.clone(),
                },
                live: live.clone(),
                media: media.clone(),
            },
            timeouts,
        );
        Self {
            sessions,
            base,
            store,
            _clock: clock,
            engine,
            live,
            media,
            sources,
            registry,
            browser,
            cast,
            dlna,
            airplay,
            answering: RefCell::default(),
        }
    }

    /// Browser pages answer their peer connections from now on.
    pub fn auto_rtc(&self) {
        let engine = self.engine.clone();
        let mut up = engine.pipelines.borrow().len();
        let answering = spawn_scoped("answering peer connections", async move {
            loop {
                tokio::time::sleep(Duration::from_millis(1)).await;
                let pipelines = engine.pipelines.borrow().clone();
                for p in pipelines.iter().skip(up) {
                    if matches!(*p.output.borrow(), PipelineOutput::Rtc) {
                        p.events.send(PipelineEvent::Link(RtcLink::Connected));
                    }
                }
                up = pipelines.len();
            }
        });
        *self.answering.borrow_mut() = Some(answering);
    }

    pub fn add(&self, id: &str, family: ReceiverFamily) {
        self.registry.add(receiver(id, family));
    }

    pub fn add_receiver(&self, receiver: Receiver) {
        self.registry.add(receiver);
    }

    pub fn driver(&self, family: ReceiverFamily) -> &Rc<FakeDriver> {
        match family {
            ReceiverFamily::Browser => &self.browser,
            ReceiverFamily::Cast => &self.cast,
            ReceiverFamily::Dlna => &self.dlna,
            ReceiverFamily::Airplay => &self.airplay,
        }
    }

    /// The last connection of that family.
    pub fn conn(&self, family: ReceiverFamily) -> Rc<FakeConnection> {
        self.driver(family).last()
    }

    pub async fn run(&self, command: Command) -> CommandResult {
        self.run_as(command, CommandOrigin::Panel).await
    }

    pub async fn run_as(&self, command: Command, origin: CommandOrigin) -> CommandResult {
        self.base.bus.execute(command, origin).await
    }

    /// Starts a command and lets it run in the background.
    pub fn start(&self, command: Command) -> tokio::task::JoinHandle<CommandResult> {
        tokio::task::spawn_local(self.base.bus.execute(command, CommandOrigin::Panel))
    }

    pub async fn connect(&self, id: &str, source: Option<SourceSpec>) {
        let result = self.run(connect(id, source)).await;
        assert!(result.ok, "connecting {id}: {result:?}");
    }

    pub fn session(&self, id: &str) -> Option<Session> {
        self.sessions
            .list()
            .into_iter()
            .find(|s| s.receiver_id == id)
    }

    pub fn notices(&self) -> Vec<Notice> {
        self.base.notices.list()
    }

    pub fn errors(&self) -> usize {
        self.notices()
            .iter()
            .filter(|n| n.level == NoticeLevel::Error)
            .count()
    }

    pub fn in_use(&self, id: &str) -> bool {
        self.registry.in_use.borrow().contains(id)
    }
}

pub(crate) fn connect(id: &str, source: Option<SourceSpec>) -> Command {
    Command::ReceiverConnect {
        receiver_id: id.into(),
        source,
    }
}

pub(crate) fn select(source: SourceSpec) -> Command {
    Command::SourceSelect { source }
}

pub(crate) fn disconnect(id: &str) -> Command {
    Command::ReceiverDisconnect {
        receiver_id: id.into(),
    }
}

/// Waits until `check` holds, at most a minute of the paused time.
pub(crate) async fn until(what: &str, check: impl Fn() -> bool) {
    for _ in 0..6000 {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for {what}");
}

/// Lets time pass.
pub(crate) async fn wait(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
    settle().await;
}
