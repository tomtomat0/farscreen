//! The wiring with fake devices: every command has a handler, standby, the end of the session
//! and the shutdown (2.6, 2.7).

use super::*;
use crate::profile::Args;
use farscreen_core::ReceiverRegistry;
use farscreen_core::testing::{
    FakeDriver, FakeEngine, FakeNet, FakePlatform, FakeSources, FakeStore, TempFolder,
    capture_sources, fake_deps, receiver_draft, settle,
};
use farscreen_model::{DiscoverySource, ReceiverFamily, SessionState};
use std::sync::Arc;

struct World {
    app: Rc<App>,
    engine: Rc<FakeEngine>,
    platform: Rc<FakePlatform>,
    cast: Rc<FakeDriver>,
    registry: Rc<Registry>,
    store: Rc<FakeStore>,
    _inbox: mpsc::Receiver<ToCore>,
    _folder: TempFolder,
}

#[cfg(windows)]
struct NoLauncher;

#[cfg(windows)]
impl Launcher for NoLauncher {
    fn start(&self, _: &std::path::Path, _: &[&str]) -> std::io::Result<()> {
        Err(std::io::Error::other("not in tests"))
    }
}

fn world() -> World {
    let folder = TempFolder::new();
    let words = ["--headless", "--port", "0", "--data-dir"].map(String::from);
    let args = Args::parse(
        words
            .into_iter()
            .chain([folder.path().display().to_string()]),
    );
    let profile = Profile::choose(false, &args, folder.path().to_owned());
    let (base, store, _clock) = fake_deps();
    let engine = FakeEngine::new();
    let platform = FakePlatform::new();
    let cast = FakeDriver::new(ReceiverFamily::Cast);
    let registry_cell: Rc<OnceCell<Rc<Registry>>> = Rc::default();
    let (to_core, inbox) = mpsc::channel(16);
    let parts = Parts {
        discovery: discovery_options(&profile),
        profile,
        base,
        net: FakeNet::new(),
        engine: engine.clone(),
        sources: FakeSources::new(capture_sources()),
        platform: platform.clone(),
        close_platform: Rc::new(|| Box::pin(std::future::ready(()))),
        assets: Rc::new(farscreen_server::StaticAssets::new(&[])),
        drivers: Box::new({
            let (cast, registry_cell) = (cast.clone(), registry_cell.clone());
            move |inputs: &DriverInputs| {
                let _ = registry_cell.set(inputs.registry.clone());
                Drivers {
                    browser: FakeDriver::new(ReceiverFamily::Browser),
                    cast,
                    dlna: FakeDriver::new(ReceiverFamily::Dlna),
                    airplay: FakeDriver::new(ReceiverFamily::Airplay),
                }
            }
        }),
        decode_probe: Arc::new(|_| None),
        install_dir: None,
        #[cfg(windows)]
        launcher: Rc::new(NoLauncher),
        shell: Rc::default(),
        lock: None,
        to_core,
    };
    let app = App::compose(parts);
    let registry = registry_cell.get().expect("drivers were made").clone();
    World {
        app,
        engine,
        platform,
        cast,
        registry,
        store,
        _inbox: inbox,
        _folder: folder,
    }
}

impl World {
    async fn run(&self, command: Command) -> CommandResult {
        self.app
            .base
            .bus
            .execute(command, CommandOrigin::Panel)
            .await
    }

    fn add_tv(&self) {
        let draft = receiver_draft("tv", ReceiverFamily::Cast);
        self.registry.upsert(draft, DiscoverySource::Mdns);
    }

    fn state_of_tv(&self) -> Option<SessionState> {
        let sessions = self.app.sessions.list();
        sessions
            .iter()
            .find(|s| s.receiver_id == "tv")
            .map(|s| s.state)
    }
}

fn connect_tv() -> Command {
    Command::ReceiverConnect {
        receiver_id: "tv".into(),
        source: None,
    }
}

/// The real platform and sources register the rest; the black-box test checks the real wiring.
#[tokio::test(flavor = "local")]
async fn every_command_but_those_of_the_real_platform_has_a_handler() {
    use CommandType as T;
    let w = world();
    let platform = [
        T::SourcesRefresh,
        T::AppOpenSystemCast,
        T::VirtualDisplayEnable,
        T::VirtualDisplayDisable,
        T::VirtualDisplayRefresh,
        T::InputPointerMove,
        T::InputPointerButton,
        T::InputScroll,
        T::InputText,
        T::InputKey,
    ];
    assert_eq!(w.app.unhandled(), platform);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn nothing_starts_after_suspend_until_resume() {
    let w = world();
    w.add_tv();
    // A connect that is still under way when the computer goes to sleep.
    let held = w.cast.connect_answers.hold();
    let early =
        tokio::task::spawn_local(w.app.base.bus.execute(connect_tv(), CommandOrigin::Panel));
    settle().await;
    let stopped = w.app.suspend();
    // Refused at once, before anything was awaited.
    let refused = w.run(connect_tv()).await;
    assert!(!refused.ok);
    assert_eq!(
        refused.error.as_deref(),
        Some("The computer is going to sleep.")
    );
    held.release();
    let early = early.await.unwrap_or_else(|e| panic!("{e}"));
    stopped.await;
    assert!(!early.ok, "{early:?}");
    assert_eq!(w.engine.running(), 0);
    assert_ne!(w.state_of_tv(), Some(SessionState::Active));

    assert!(w.engine.pipelines.borrow().is_empty());

    w.app.resume();
    settle().await;
    // The fake encoder delivers nothing, so the connect fails later; the engine did start.
    let _ = w.run(connect_tv()).await;
    assert_eq!(w.engine.pipelines.borrow().len(), 1);
}

/// A connect whose capture runs, held before the receiver plays.
async fn sending(
    w: &World,
) -> (
    tokio::task::JoinHandle<CommandResult>,
    farscreen_core::testing::Held,
) {
    w.add_tv();
    let held = w.engine.start_answers.hold();
    let bus = w.app.base.bus.clone();
    let pending = tokio::task::spawn_local(bus.execute(connect_tv(), CommandOrigin::Panel));
    settle().await;
    assert_eq!(w.engine.running(), 1);
    (pending, held)
}

#[tokio::test(flavor = "local")]
async fn the_end_of_the_session_saves_stops_and_is_never_undone() {
    let w = world();
    let (_pending, _held) = sending(&w).await;
    let ended = w.app.end_session();
    ended.await;
    assert_eq!(w.engine.running(), 0);
    assert!(w.store.flushes.get() >= 1);
    // A resume that Windows sends anyway changes nothing.
    w.app.resume();
    let refused = w.run(connect_tv()).await;
    assert!(!refused.ok);
}

#[tokio::test(flavor = "local")]
async fn the_shutdown_stops_everything_in_time() {
    let w = world();
    w.app.begin(None);
    let (_pending, _held) = sending(&w).await;
    let started = Instant::now();
    w.app.shutdown().await;
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(w.engine.running(), 0);
    assert!(w.app.sessions.list().is_empty());
    assert_eq!(w.app.http.port(), 0);
    let refused = w.run(Command::SettingsReset).await;
    assert!(!refused.ok);
    // A second shutdown has nothing left to do.
    w.app.shutdown().await;
}

#[tokio::test(flavor = "local")]
async fn links_and_the_receiver_page() {
    let w = world();
    let open = |url: &str| Command::AppOpenExternal { url: url.into() };
    assert!(w.run(open("https://github.com/farscreen")).await.ok);
    let refused = w.run(open("https://evil.example/")).await;
    assert_eq!(
        refused.error.as_deref(),
        Some("Farscreen does not open this link.")
    );
    // The server has not started.
    let page = w.run(Command::AppOpenReceiverPage).await;
    assert!(!page.ok);
    assert_eq!(w.platform.urls.borrow().len(), 1);
}

/// From `helpers.test.ts`: a pin for this run only does not change the saved choice.
#[tokio::test(flavor = "local")]
async fn a_pin_for_this_run_only_does_not_change_the_saved_choice() {
    let w = world();
    let saved = || w.store.values.borrow().get(PINNED_KEY).cloned();
    w.app.event(AppEvent::Pinned {
        pinned: true,
        remember: false,
    });
    assert_eq!(saved(), None);
    w.app.event(AppEvent::Pinned {
        pinned: true,
        remember: true,
    });
    assert_eq!(saved(), Some(Value::Bool(true)));
    w.app.event(AppEvent::Pinned {
        pinned: false,
        remember: false,
    });
    assert_eq!(saved(), Some(Value::Bool(true)));
}

fn newest_notice(w: &World) -> String {
    let notices = w.app.base.notices.list();
    notices.last().map(|n| n.text.clone()).unwrap_or_default()
}

/// The reason comes from a Linux shell, which may know more than that the keys are taken.
#[tokio::test(flavor = "local")]
async fn a_shortcut_that_does_not_work_is_told_with_what_helps() {
    let w = world();
    w.app.event(AppEvent::HotkeyRefused {
        id: PANEL_HOTKEY,
        reason: None,
    });
    assert_eq!(
        newest_notice(&w),
        "Another app already uses Ctrl+Shift+F. Pick a different shortcut to open Farscreen in \
         Settings."
    );
    w.app.event(AppEvent::HotkeyRefused {
        id: PANEL_HOTKEY,
        reason: Some("the desktop was not asked for it yet. Choose it again.".into()),
    });
    assert_eq!(
        newest_notice(&w),
        "Ctrl+Shift+F cannot open Farscreen: the desktop was not asked for it yet. Choose it again."
    );
}

/// A Wayland desktop may take the shortcut later, and with other keys.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "local")]
async fn what_was_said_about_a_shortcut_goes_when_it_works() {
    let w = world();
    let texts = || -> Vec<String> {
        let notices = w.app.base.notices.list();
        notices.into_iter().map(|n| n.text).collect()
    };
    let refused = |id, reason: &str| AppEvent::HotkeyRefused {
        id,
        reason: Some(reason.to_owned()),
    };
    w.app.event(AppEvent::HotkeyWaits(PANEL_HOTKEY));
    assert_eq!(
        texts(),
        [
            "To open Farscreen with Ctrl+Shift+F, choose this shortcut in Settings. Your desktop then \
          asks you to allow it."
        ]
    );
    w.app.event(refused(PANEL_HOTKEY, "one."));
    w.app.event(refused(STOP_HOTKEY, "other."));
    w.app.event(refused(PANEL_HOTKEY, "two."));
    w.app.event(refused(PANEL_HOTKEY, "two."));
    let texts_now = texts();
    assert_eq!(texts_now.len(), 2, "{texts_now:?}");
    assert!(texts_now[0].ends_with("other.") && texts_now[1].ends_with("two."));
    let keys = "CommandOrControl+Alt+J".to_owned();
    w.app.event(AppEvent::HotkeyWorks {
        id: PANEL_HOTKEY,
        keys: keys.clone(),
    });
    assert_eq!(texts(), texts_now[..1]);
    assert_eq!(w.app.base.store.settings().panel_shortcut, keys);
}

/// The settings go back to the keys that work, and the reason names those that were refused.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "local")]
async fn a_refused_change_brings_the_old_shortcut_back() {
    let w = world();
    let (old, new) = ("CommandOrControl+Alt+J", "CommandOrControl+Alt+Y");
    let idle = || w.app.base.state.snapshot().idle_shortcuts.clone();
    let panel = [SettingsKey::PanelShortcut];
    let choose = |keys: &str| {
        let patch = SettingsPatch(serde_json::json!({ "panelShortcut": keys }));
        w.app.base.store.update_settings(patch).unwrap();
        w.app.chosen_shortcuts(&panel)
    };
    w.app.event(AppEvent::HotkeyWaits(PANEL_HOTKEY));
    assert_eq!(idle().as_deref(), Some(&panel[..]));
    assert_eq!(choose(old), [PANEL_HOTKEY]);
    assert_eq!(idle(), None, "nobody knows yet");
    w.app.event(AppEvent::HotkeyOff(PANEL_HOTKEY));
    assert_eq!(idle().as_deref(), Some(&panel[..]));
    w.app.event(AppEvent::HotkeyWorks {
        id: PANEL_HOTKEY,
        keys: old.into(),
    });
    assert_eq!(idle(), None);

    assert_eq!(choose(new), [PANEL_HOTKEY]);
    w.app.event(AppEvent::HotkeyRefused {
        id: PANEL_HOTKEY,
        reason: Some("it was not allowed.".into()),
    });
    w.app.event(AppEvent::HotkeyKept {
        id: PANEL_HOTKEY,
        keys: old.into(),
    });
    assert_eq!(w.app.base.store.settings().panel_shortcut, old);
    // The settings have followed, which is no choice and leaves the reason.
    assert!(w.app.chosen_shortcuts(&panel).is_empty());
    assert_eq!(
        newest_notice(&w),
        "Ctrl+Alt+Y cannot open Farscreen: it was not allowed."
    );
    assert_eq!(idle(), None);

    // Its keys from before did not work either. They can be chosen all the same.
    w.app.event(AppEvent::HotkeyOff(PANEL_HOTKEY));
    assert!(w.app.chosen_shortcuts(&panel).is_empty(), "only followed");
    let patch = SettingsPatch(serde_json::json!({ "panelShortcut": old }));
    assert_eq!(w.app.repeated_shortcuts(&patch), [PANEL_HOTKEY]);
    // One that works after all takes the reason away, too.
    w.app.event(AppEvent::HotkeyWorks {
        id: PANEL_HOTKEY,
        keys: old.into(),
    });
    assert_eq!(idle(), None);
    assert!(w.app.base.notices.list().is_empty());
}

/// Hyprland never says that a shortcut has keys there.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "local")]
async fn a_press_proves_that_a_shortcut_works() {
    let w = world();
    let idle = || w.app.base.state.snapshot().idle_shortcuts.clone();
    let refused = |id| AppEvent::HotkeyRefused {
        id,
        reason: Some("the desktop shows no keys for it.".into()),
    };
    w.app.event(refused(PANEL_HOTKEY));
    w.app.event(refused(STOP_HOTKEY));
    w.app.event(AppEvent::Hotkey(PANEL_HOTKEY));
    assert_eq!(idle(), Some(vec![SettingsKey::StopShortcut]));
    assert_eq!(w.app.base.notices.list().len(), 1);
    w.app.event(AppEvent::Hotkey(STOP_HOTKEY));
    assert_eq!(idle(), None);
    assert!(w.app.base.notices.list().is_empty());

    // The keys from before say nothing about those that were refused.
    w.app.event(refused(PANEL_HOTKEY));
    w.app.event(AppEvent::HotkeyKept {
        id: PANEL_HOTKEY,
        keys: "CommandOrControl+Alt+J".into(),
    });
    w.app.event(AppEvent::Hotkey(PANEL_HOTKEY));
    assert_eq!(w.app.base.notices.list().len(), 1);
}

/// Choosing the same shortcut again is how somebody asks a Wayland desktop for it.
#[tokio::test(flavor = "local")]
async fn a_shortcut_that_is_chosen_again_is_noticed() {
    let w = world();
    let again = |key: &str, keys: &str| {
        let patch = SettingsPatch(serde_json::json!({ key: keys }));
        w.app.repeated_shortcuts(&patch)
    };
    let panel = again("panelShortcut", "CommandOrControl+Shift+F");
    assert_eq!(panel, [PANEL_HOTKEY]);
    assert!(again("panelShortcut", "CommandOrControl+Shift+G").is_empty());
    assert!(again("panelShortcut", "").is_empty());
    assert!(
        again("stopShortcut", "").is_empty(),
        "none was set and none is chosen"
    );
    assert!(again("theme", "dark").is_empty());
}

/// A desktop is asked only for what the user chose, and not when the settings follow it.
#[tokio::test(flavor = "local")]
async fn settings_that_follow_the_desktop_choose_no_shortcut() {
    let w = world();
    let both = [SettingsKey::PanelShortcut, SettingsKey::StopShortcut];
    let choose = |key: &str, keys: &str| {
        let patch = SettingsPatch(serde_json::json!({ key: keys }));
        w.app.base.store.update_settings(patch).unwrap();
    };
    let works = |id, keys: &str| {
        let keys = keys.to_owned();
        w.app.event(AppEvent::HotkeyWorks { id, keys });
    };
    choose("stopShortcut", "Alt+H");
    assert_eq!(w.app.chosen_shortcuts(&both[1..]), [STOP_HOTKEY]);

    // One answer with other keys for both, before any word of the settings has arrived.
    works(PANEL_HOTKEY, "Alt+J");
    works(STOP_HOTKEY, "Alt+K");
    assert_eq!(w.app.base.store.settings().stop_shortcut, "Alt+K");
    assert!(w.app.chosen_shortcuts(&both[..1]).is_empty());
    assert!(w.app.chosen_shortcuts(&both[1..]).is_empty());

    choose("stopShortcut", "Alt+P");
    assert_eq!(w.app.chosen_shortcuts(&both[1..]), [STOP_HOTKEY]);
    // Not what the desktop has any more.
    choose("stopShortcut", "Alt+K");
    assert_eq!(w.app.chosen_shortcuts(&both[1..]), [STOP_HOTKEY]);
    choose("panelShortcut", "");
    assert_eq!(w.app.chosen_shortcuts(&both[..1]), [PANEL_HOTKEY]);
}

/// An update that is only told about needs no longer end.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "local")]
async fn no_update_lengthens_the_end_or_runs_at_it() {
    let w = world();
    assert!(!w.app.update_ready() && !w.app.finish_quit());
}
