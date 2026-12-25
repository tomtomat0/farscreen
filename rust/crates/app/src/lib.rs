//! The program: wiring, start and shutdown (ARCHITECTURE.md, sections 2.6, 2.7, 7.2 and 8).
//!
//! The main thread runs the shell; one core thread runs every service on a single-threaded
//! runtime. They talk through [`app::ToCore`] messages and the published state.

#![deny(clippy::await_holding_refcell_ref)]

pub mod app;
mod assets;
pub mod desktop;
pub mod helpers;
#[cfg(target_os = "linux")]
pub mod linux;
pub mod profile;
pub mod starts;
mod stdio;
pub mod toasts;
#[cfg(windows)]
pub mod windows;

/// The calls to the system that app makes itself.
#[cfg(target_os = "linux")]
use crate::linux as system;
#[cfg(windows)]
use crate::windows as system;

pub use system::end_process;

use crate::app::{App, DriverInputs, PINNED_KEY, Parts, ToCore, discovery_options};
use crate::desktop::Desktop;
use crate::profile::{Args, Profile};
use crate::starts::Starts;
use farscreen_airplay::{AirplayDeps, AirplayDriver};
use farscreen_browser::{BrowserDeps, BrowserDriver};
use farscreen_cast::CastDriver;
use farscreen_codec::{FileReader, Track};
use farscreen_core::log::{Log, LogOptions};
use farscreen_core::{
    AppInfo, BaseDeps, Drivers, Lease, PublishedState, ReceiverRegistry, Store, SystemClock,
    Watchdog, local_runtime, spawn_scoped,
};
use farscreen_dlna::DlnaDriver;
use farscreen_engine::{Engine, EngineOptions, Sources};
use farscreen_media::{Decodable, DecodeProbe, Decoded};
#[cfg(target_os = "linux")]
use farscreen_model::NoticeLevel;
use farscreen_platform::{Platform, PlatformDeps};
use farscreen_raop::Raop;
use farscreen_rtc::audio::LocalMute;
use farscreen_shell::{Instance, Shell, ShellHandle, ShellOptions, acquire_instance};
use farscreen_store::{JsonStore, LockFile};
use serde_json::{Value, json};
use std::cell::OnceCell;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::level_filters::LevelFilter;

/// The version of this build.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// The process ends this long after quit was asked for, whatever still runs (2.7).
const WATCHDOG: Duration = Duration::from_secs(12);
/// Replaces [`WATCHDOG`] after the last step when an installer is ready: its hash is computed
/// again before it starts, which can take seconds (2.7).
const INSTALLER_WATCHDOG: Duration = Duration::from_secs(30);
/// How long another copy may hold the data folder before we give up.
const LOCK_WAIT: Duration = Duration::from_secs(3);
/// Messages waiting for the core thread.
const INBOX: usize = 1024;
/// What the runtime gives its tasks to end after the shutdown steps.
const RUNTIME_END: Duration = Duration::from_millis(500);

/// What the core thread tells main once the services exist.
struct Ready {
    published: PublishedState,
    pinned: bool,
}

/// Runs Farscreen and returns the exit code.
pub fn run() -> i32 {
    #[cfg(target_os = "linux")]
    if std::env::args().nth(1).as_deref() == Some("--version") {
        use std::io::Write;
        // Who asks may not wait for the answer, and `println` would panic then.
        let _ = writeln!(std::io::stdout(), "Farscreen {VERSION}");
        return 0;
    }
    #[cfg(target_os = "linux")]
    linux::set_up_memory();
    let args = Args::parse(std::env::args().skip(1));
    let profile = Profile::new(&args);
    #[cfg(target_os = "linux")]
    {
        let home = farscreen_platform::config_home();
        if let Some(text) =
            linux::no_place(profile.release, args.data_dir.as_deref(), home.as_deref())
        {
            linux::show_error("Farscreen", text);
            return 1;
        }
        // SAFETY: always succeeds.
        let user = unsafe { libc::geteuid() };
        if linux::is_foreign(&profile.data_dir, user) {
            linux::show_error("Farscreen", linux::FOREIGN);
            return 1;
        }
    }
    // Before anything else, so that a start that breaks below is counted (7.2).
    let (starts, failed_before) = Starts::begin(&profile.starts_file());
    system::set_app_id();

    // A headless copy has no window that a second copy could ask; the lock file keeps two
    // copies off one data folder anyway.
    let _instance = if profile.headless {
        None
    } else {
        match acquire_instance(&profile.instance) {
            Ok(Instance::First(guard)) => Some(guard),
            #[cfg(target_os = "linux")]
            Ok(Instance::Second { asked: false }) => {
                starts.not_counted();
                linux::show_error("Farscreen", linux::NO_ANSWER);
                return 1;
            }
            Ok(Instance::Second { .. }) => {
                // The running copy shows its panel.
                starts.not_counted();
                return 0;
            }
            Err(error) => {
                eprintln!("no instance guard: {error}");
                None
            }
        }
    };
    let lock = match LockFile::acquire(&profile.data_dir, LOCK_WAIT) {
        Ok(lock) => lock,
        Err(error) => {
            let text = system::lock_failed(&profile.data_dir, &error);
            eprintln!("{text} ({error})");
            if !profile.headless {
                system::show_error("Farscreen", &text);
            }
            starts.not_counted();
            return 1;
        }
    };
    let log = Log::init(LogOptions {
        file: Some(profile.log_file()),
        level: if profile.release {
            LevelFilter::INFO
        } else {
            LevelFilter::DEBUG
        },
        console: !profile.release && !profile.stdio,
    });
    let log = match log {
        Ok(log) => Some(log),
        Err(error) => {
            eprintln!("no log: {error}");
            None
        }
    };
    tracing::info!(
        "Farscreen {VERSION} ({}), data in {}",
        if profile.release {
            "release"
        } else {
            "development"
        },
        profile.data_dir.display()
    );
    if profile.release
        && starts::check_first(failed_before)
        && system::install_dir().is_some()
        && starts::rescue::offer(VERSION)
    {
        tracing::info!("an update is installed after starts that did not last");
        return 0;
    }

    let log = Arc::new(log);
    let code = run_threads(profile, lock, starts, log.clone());
    drop(log);
    code
}

/// Starts the core thread, then the shell on this one, and waits for both to end.
#[cfg_attr(windows, allow(unused_variables))]
fn run_threads(profile: Profile, lock: LockFile, starts: Starts, log: Arc<Option<Log>>) -> i32 {
    let (to_core, inbox) = mpsc::channel(INBOX);
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let shell_cell = Arc::new(OnceLock::new());
    let watchdog = WatchdogSlot::default();
    let (running, core_ended) = std::sync::mpsc::channel();
    let core = {
        let (profile, to_core) = (profile.clone(), to_core.clone());
        let ends = CoreEnds {
            shell: shell_cell.clone(),
            watchdog: watchdog.clone(),
            _running: running,
        };
        std::thread::Builder::new()
            .name("farscreen-core".into())
            .spawn(move || core_thread(profile, lock, starts, to_core, inbox, ready_tx, ends))
    };
    let core = match core {
        Ok(core) => core,
        Err(error) => {
            tracing::error!("cannot start the core thread: {error}");
            return 1;
        }
    };
    let Ok(ready) = ready_rx.recv() else {
        tracing::error!("the core thread ended before it was ready");
        let _ = core.join();
        return 1;
    };
    if profile.stdio {
        stdio::read_commands(to_core.clone(), shell_cell.clone());
    }
    let mut code = 0;
    if profile.headless {
        #[cfg(target_os = "linux")]
        linux::quit_on_signals(to_core.clone());
        let _ = to_core.blocking_send(ToCore::Begin(None));
    } else {
        let mut options = ShellOptions::new(
            profile.instance.clone(),
            assets::ShellFiles::new(&profile),
            profile.webview_dir(),
        );
        options.dev = !profile.release;
        options.pinned = ready.pinned;
        options.take_focus = profile.take_focus;
        // On a Linux desktop without tray icons, a start by hand has to show something.
        options.show_without_tray = !profile.hidden;
        let desktop = Desktop {
            to_core: to_core.clone(),
            published: ready.published,
            shell: shell_cell.clone(),
            #[cfg(target_os = "linux")]
            asleep: std::cell::Cell::new(false),
        };
        // What follows below, for when the shell does not return.
        #[cfg(target_os = "linux")]
        {
            let (to_core, watchdog) = (to_core.clone(), watchdog.clone());
            let core_ended = parking_lot::Mutex::new(core_ended);
            options.finish = Arc::new(move || {
                quit_core(&to_core, &watchdog);
                let _ = core_ended.lock().recv();
                if let Some(log) = &*log {
                    log.flush();
                }
                system::end_process(0);
            });
        }
        match Shell::new(options, desktop) {
            Ok(shell) => {
                let handle = shell.handle();
                let _ = shell_cell.set(handle.clone());
                // Fails when the core thread broke down: its inbox goes before it looks for the
                // shell, so either it ends the loop or the loop never runs.
                if to_core.blocking_send(ToCore::Begin(Some(handle))).is_err() {
                    tracing::error!("the core thread ended before the shell ran");
                    code = 1;
                } else if let Err(error) = shell.run() {
                    tracing::error!("the message loop failed: {error}");
                }
                // Also when another program closed our windows: the shutdown still runs.
            }
            Err(error) => {
                tracing::error!("the shell could not start: {error}");
                system::show_error("Farscreen could not start", &error.to_string());
                code = 1;
            }
        }
        quit_core(&to_core, &watchdog);
    }
    let joined = core.join();
    watchdog.disarm();
    if joined.is_err() {
        tracing::error!("the core thread broke down");
        code = 1;
    }
    code
}

/// The shell is gone, and the services follow it.
fn quit_core(to_core: &mpsc::Sender<ToCore>, watchdog: &WatchdogSlot) {
    watchdog.arm(WATCHDOG, expired);
    #[cfg(target_os = "linux")]
    linux::finish_despite_signals();
    let _ = to_core.blocking_send(ToCore::Quit);
}

/// The watchdog of the shutdown (2.7), one for main and core: main holds it until the core thread
/// has ended, and core gives an installer that is ready a longer one.
#[derive(Clone, Default)]
struct WatchdogSlot(Arc<parking_lot::Mutex<Option<Watchdog>>>);

impl WatchdogSlot {
    /// Starts one unless one runs: the end has one budget, counted from whoever asked first.
    fn arm(&self, after: Duration, expired: impl FnOnce() + Send + 'static) {
        let mut slot = self.0.lock();
        if slot.is_none() {
            *slot = start_watchdog(after, expired);
        }
    }

    /// Starts a new one, then calls off the one before, so that there is no moment without.
    fn replace(&self, after: Duration, expired: impl FnOnce() + Send + 'static) {
        if let Some(next) = start_watchdog(after, expired) {
            let previous = self.0.lock().replace(next);
            drop(previous);
        }
    }

    /// Calls it off.
    fn disarm(&self) {
        let previous = self.0.lock().take();
        drop(previous);
    }
}

fn start_watchdog(after: Duration, expired: impl FnOnce() + Send + 'static) -> Option<Watchdog> {
    match Watchdog::start(after, expired) {
        Ok(watchdog) => Some(watchdog),
        Err(error) => {
            tracing::error!("no watchdog: {error}");
            None
        }
    }
}

/// What the core thread leaves behind however it ends, also by a panic: the shell's message loop
/// ends, so no tray icon stays without a program behind it.
struct CoreEnds {
    shell: Arc<OnceLock<ShellHandle>>,
    watchdog: WatchdogSlot,
    /// Nothing is sent: it goes away with the core thread.
    _running: std::sync::mpsc::Sender<()>,
}

impl Drop for CoreEnds {
    fn drop(&mut self) {
        if let Some(shell) = self.shell.get() {
            shell.quit();
        }
    }
}

/// The watchdog fired: something blocks a thread past every limit.
fn expired() {
    tracing::error!("the shutdown hung, ending the process");
    system::end_process(2);
}

fn core_thread(
    profile: Profile,
    lock: LockFile,
    starts: Starts,
    to_core: mpsc::Sender<ToCore>,
    mut inbox: mpsc::Receiver<ToCore>,
    ready: std::sync::mpsc::Sender<Ready>,
    // Dropped after the inbox (which goes with the future below), as `run_threads` relies on.
    ends: CoreEnds,
) {
    let watchdog = ends.watchdog.clone();
    let runtime = match local_runtime() {
        Ok(runtime) => runtime,
        Err(error) => {
            tracing::error!("no runtime: {error}");
            return;
        }
    };
    let stdio = profile.stdio;
    runtime.block_on(async move {
        let base = base_deps(&profile);
        // After a crash while this computer was silenced for a receiver (3.2, rule 10). Touches
        // no sound device without a marker file.
        #[cfg(windows)]
        LocalMute::new(profile.mute_marker()).restore();
        // A sound server that does not answer must not hold up the start.
        #[cfg(target_os = "linux")]
        LocalMute::new(profile.mute_marker()).restore_in_background();
        let pinned = base.store.value(PINNED_KEY) == Some(Value::Bool(true));
        let app = App::compose(real_parts(profile, base.clone(), lock, to_core));
        let unhandled = app.unhandled();
        if !unhandled.is_empty() {
            tracing::error!("commands without a handler: {unhandled:?}");
        }
        let published = base.state.published();
        let _ = ready.send(Ready { published, pinned });
        if stdio {
            let unhandled: Vec<_> = unhandled.iter().map(|t| t.as_str()).collect();
            let pid = std::process::id();
            stdio::print(&json!({ "farscreen": "ready", "pid": pid, "unhandled": unhandled }));
        }
        let starts = Rc::new(starts);
        let lasted = spawn_scoped("start count", {
            let starts = starts.clone();
            async move {
                tokio::time::sleep(starts::LASTED).await;
                starts.lasted();
                Ok(())
            }
        });
        run_loop(&app, &mut inbox, &starts).await;
        #[cfg(target_os = "linux")]
        if let Some(shell) = app.shell_handle() {
            shell.leave();
        }
        watchdog.arm(WATCHDOG, expired);
        app.shutdown().await;
        drop(lasted);
        starts.lasted();
        if app.update_ready() {
            watchdog.replace(INSTALLER_WATCHDOG, expired);
        }
        if app.finish_quit() {
            let who = if cfg!(windows) {
                "the installer"
            } else {
                "the new version"
            };
            tracing::info!("{who} takes over");
        }
        if let Some(shell) = app.shell_handle() {
            shell.quit();
        }
        if stdio {
            stdio::print(&json!({ "farscreen": "ended" }));
        }
    });
    runtime.shutdown_timeout(RUNTIME_END);
    drop(ends);
}

/// Handles messages until quit is asked for.
async fn run_loop(app: &Rc<App>, inbox: &mut mpsc::Receiver<ToCore>, starts: &Starts) {
    while let Some(message) = inbox.recv().await {
        match message {
            ToCore::Begin(shell) => app.begin(shell),
            ToCore::Command {
                origin,
                command,
                answer,
            } => app.command(origin, command, answer),
            ToCore::Event(event) => app.event(event),
            ToCore::Suspend(done) => {
                let stopping = app.suspend();
                tokio::task::spawn_local(async move {
                    stopping.await;
                    let _ = done.send(());
                });
            }
            ToCore::Resume => app.resume(),
            ToCore::EndSession(done) => {
                // An orderly end, and the system may end the process right after the answer (7.2).
                starts.lasted();
                let ending = app.end_session();
                tokio::task::spawn_local(async move {
                    ending.await;
                    let _ = done.send(());
                });
            }
            ToCore::Quit => break,
            ToCore::Block(time) => std::thread::sleep(time),
            ToCore::Crash => panic!("the core thread was asked to break down"),
        }
    }
}

/// Store, state, bus and notices. Must run inside the core runtime.
fn base_deps(profile: &Profile) -> BaseDeps {
    let computer_name = system::computer_name().unwrap_or_else(|| "Computer".into());
    let store = JsonStore::open(&profile.data_dir, &computer_name);
    #[cfg(target_os = "linux")]
    let set_aside = store.set_aside().map(linux::set_aside);
    let store: Rc<dyn Store> = store;
    let info = AppInfo {
        version: VERSION.into(),
        data_dir: profile.data_dir.clone(),
        dev: !profile.release,
        computer_name,
    };
    let base = BaseDeps::new(info, store, Rc::new(SystemClock));
    #[cfg(target_os = "linux")]
    if let Some(text) = set_aside {
        base.notices.add(NoticeLevel::Warning, text, None);
    }
    base
}

/// The real services of this computer.
fn real_parts(
    profile: Profile,
    base: BaseDeps,
    lock: LockFile,
    to_core: mpsc::Sender<ToCore>,
) -> Parts {
    let shell: Rc<OnceCell<ShellHandle>> = Rc::default();
    let hold = {
        let shell = shell.clone();
        Rc::new(move || match shell.get() {
            Some(shell) => {
                let guard = shell.system_prompt();
                Lease::new(move || drop(guard))
            }
            None => Lease::none(),
        })
    };
    let net = farscreen_net::LanNetwork::new();
    let options = EngineOptions {
        mute_marker: Some(profile.mute_marker()),
        rtc_network: profile.rtc_network,
        rtc_ports: None,
    };
    // Before the sources are listed.
    #[cfg(target_os = "linux")]
    farscreen_video::portal::set_token_file(profile.capture_token());
    // Files the system cannot play go through media's ffmpeg (5.2); on Linux that is all of them.
    let engine = Engine::with_decoder(options, farscreen_media::decoder_factory());
    let platform = Platform::new(PlatformDeps {
        base: base.clone(),
        hold,
    });
    let sources = Sources::new(&base);
    let close_platform = {
        let platform = platform.clone();
        Rc::new(move || platform.close())
    };
    let install_dir = if profile.release {
        system::install_dir()
    } else {
        None
    };
    Parts {
        discovery: discovery_options(&profile),
        assets: assets::server_files(&profile),
        profile,
        base,
        net,
        engine,
        sources,
        platform,
        close_platform,
        drivers: Box::new(real_drivers),
        decode_probe: decode_probe(),
        install_dir,
        #[cfg(windows)]
        launcher: Rc::new(farscreen_update::SystemLauncher),
        shell,
        lock: Some(lock),
        to_core,
    }
}

fn real_drivers(inputs: &DriverInputs) -> Drivers {
    let client = farscreen_net::Client::default();
    let registry = inputs.registry.clone();
    let browser = BrowserDriver::new(BrowserDeps {
        base: inputs.base.clone(),
        net: inputs.net.clone(),
        http: inputs.http.clone(),
        hub: inputs.hub.clone(),
        registry: Rc::new(move || Some(registry.clone() as Rc<dyn ReceiverRegistry>)),
    });
    let airplay = AirplayDriver::new(AirplayDeps {
        base: inputs.base.clone(),
        raop: Rc::new(Raop::new()),
    });
    Drivers {
        browser,
        cast: Rc::new(CastDriver::new(inputs.base.clone(), client.clone())),
        dlna: Rc::new(DlnaDriver::new(client, inputs.base.clock.clone())),
        airplay,
    }
}

/// Media Foundation's answer for media (5.3), so media does not depend on codec. On Linux codec
/// knows AIFF only, and media takes no answer as "ffmpeg has to play it".
fn decode_probe() -> DecodeProbe {
    fn decodable<T>(track: &Track<T>) -> Decodable {
        match track {
            Track::Missing => Decodable::Missing,
            Track::Unreadable => Decodable::Unreadable,
            Track::Ready(_) => Decodable::Ready,
        }
    }
    Arc::new(|path| {
        let info = FileReader::probe(path).ok()?;
        Some(Decoded {
            sound: decodable(&info.sound),
            picture: decodable(&info.picture),
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};

    fn flag() -> (Arc<AtomicBool>, impl FnOnce() + Send + 'static) {
        let fired = Arc::new(AtomicBool::new(false));
        let set = {
            let fired = fired.clone();
            move || fired.store(true, SeqCst)
        };
        (fired, set)
    }

    /// 2.7: the end has one budget, and an installer that is ready gets a longer one instead.
    #[test]
    fn an_installer_gets_a_watchdog_of_its_own() {
        let slot = WatchdogSlot::default();
        let (first, set_first) = flag();
        slot.arm(Duration::from_millis(300), set_first);
        // The other thread asks too: the budget that runs stays.
        let (second, set_second) = flag();
        slot.arm(Duration::from_millis(50), set_second);
        let (installer, set_installer) = flag();
        slot.replace(Duration::from_millis(900), set_installer);
        std::thread::sleep(Duration::from_millis(600));
        assert!(!first.load(SeqCst) && !second.load(SeqCst) && !installer.load(SeqCst));
        std::thread::sleep(Duration::from_millis(900));
        assert!(installer.load(SeqCst), "the installer's watchdog runs");

        let (last, set_last) = flag();
        slot.replace(Duration::from_millis(100), set_last);
        slot.disarm();
        std::thread::sleep(Duration::from_millis(300));
        assert!(
            !last.load(SeqCst),
            "a watchdog that was called off never fires"
        );
    }
}
