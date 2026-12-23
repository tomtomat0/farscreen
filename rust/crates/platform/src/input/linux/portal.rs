//! Remote input on Wayland: the RemoteDesktop portal.
//!
//! The first input opens a session. The desktop asks the user then, unless a token says that they
//! allowed it before. A refusal, or the user ending it, ends remote input until the program starts
//! again, so that nobody is asked twice.

use super::chars::char_key;
use super::events::{Event, events};
use crate::input::map::Step;
use crate::input::worker::Sink;
use crate::linux::bus::{Bus, PORTAL, portal_version, watch_owner};
use ashpd::PortalError;
use ashpd::desktop::remote_desktop::{DeviceType, KeyState, RemoteDesktop, SelectDevicesOptions};
use ashpd::desktop::{PersistMode, ResponseError, Session};
use ashpd::enumflags2::BitFlags;
use farscreen_model::PointerButton;
use futures_util::StreamExt;
use std::collections::VecDeque;
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::rc::Rc;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};
use zbus::Proxy;

const REFUSED: &str =
    "Remote control of this computer was not allowed. Farscreen asks again after it is restarted.";
const ENDED: &str =
    "The desktop ended remote control of this computer. Restart Farscreen to use it again.";
const MISSING: &str = "This desktop does not let Farscreen control the pointer and the keyboard. It \
                       needs xdg-desktop-portal with a part for remote control.";

const LOCKED: &str = "The screen of this computer is locked. Unlock it to control it from here.";

const VERSION_WITH_TOKENS: u32 = 2;
/// Batches of events that wait for the desktop.
const QUEUE: usize = 256;
/// The portal counts scrolling as Wayland does, where a notch is 10. The steps have 120.
const SCROLL: f64 = 10.0 / 120.0;

#[derive(Debug, Clone, Copy)]
pub(crate) struct PortalTiming {
    /// For the calls before the dialog.
    pub prepare: Duration,
    /// For the user to answer.
    pub dialog: Duration,
    /// For one event.
    pub event: Duration,
    /// Input from before the session was open still counts for so long. Somebody who tapped ten
    /// times while the dialog was open does not want ten clicks.
    pub fresh: Duration,
    /// After a failure before the dialog.
    pub retry: Duration,
    /// After a try while the screen was locked.
    pub locked: Duration,
    /// How long the desktop may take to say that the screen is locked now.
    pub lock: Duration,
}

impl Default for PortalTiming {
    fn default() -> Self {
        Self {
            prepare: Duration::from_secs(30),
            dialog: Duration::from_secs(300),
            event: Duration::from_secs(3),
            fresh: Duration::from_millis(1500),
            retry: Duration::from_secs(30),
            locked: Duration::from_secs(3),
            lock: Duration::from_secs(2),
        }
    }
}

enum State {
    /// Opens with the next input.
    Closed,
    Opening(Mailbox),
    Open(Mailbox),
    /// Not possible now. The next try is allowed then, because nobody was asked.
    Failed {
        until: Instant,
        text: &'static str,
    },
    /// For good. `told` once a sender was told.
    Over {
        text: &'static str,
        told: bool,
    },
}

type Mailbox = mpsc::Sender<Order>;

enum Order {
    Events(Instant, Vec<Event>),
    Close,
}

pub(crate) struct PortalSink {
    settings: Settings,
    state: Arc<Mutex<State>>,
}

#[derive(Clone)]
struct Settings {
    session: Bus,
    /// logind, which knows whether the screen is locked.
    system: Bus,
    /// Keeps the permission. Only the user may read the file.
    token: Option<PathBuf>,
    timing: PortalTiming,
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

impl PortalSink {
    pub fn new(session: Bus, system: Bus, token: Option<PathBuf>, timing: PortalTiming) -> Self {
        Self {
            settings: Settings {
                session,
                system,
                token,
                timing,
            },
            state: Arc::new(Mutex::new(State::Closed)),
        }
    }

    /// Starts the thread that owns the connection. It stays as long as the session, which is
    /// longer than the input thread lives.
    fn start(&self) -> io::Result<Mailbox> {
        let (mailbox, orders) = mpsc::channel(QUEUE);
        let (settings, state) = (self.settings.clone(), self.state.clone());
        let own = mailbox.clone();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        std::thread::Builder::new()
            .name("farscreen-input-portal".into())
            .spawn(move || {
                let serve = || runtime.block_on(serve(&settings, orders, &state, &own));
                let end = std::panic::catch_unwind(std::panic::AssertUnwindSafe(serve));
                let next = end.unwrap_or_else(|_| {
                    tracing::error!("remote input through the portal broke");
                    // The user may have been asked already.
                    over(ENDED)
                });
                let mut state = lock(&state);
                // `close` may have begun anew meanwhile.
                if let State::Opening(m) | State::Open(m) = &*state
                    && m.same_channel(&own)
                {
                    *state = next;
                }
            })?;
        Ok(mailbox)
    }
}

fn failed(retry: Duration, text: &'static str) -> State {
    let until = Instant::now() + retry;
    State::Failed { until, text }
}

fn over(text: &'static str) -> State {
    State::Over { text, told: false }
}

impl Sink for PortalSink {
    fn send(&self, steps: &[Step]) -> usize {
        let order = Order::Events(Instant::now(), events(steps));
        let mailbox = {
            let mut state = lock(&self.state);
            match &mut *state {
                State::Over { told, .. } => {
                    // Said once; after that remote input is simply off.
                    return if std::mem::replace(told, true) {
                        steps.len()
                    } else {
                        0
                    };
                }
                State::Failed { until, .. } if Instant::now() < *until => return 0,
                State::Closed | State::Failed { .. } => match self.start() {
                    Ok(mailbox) => {
                        // An empty mailbox takes it.
                        let _ = mailbox.try_send(order);
                        *state = State::Opening(mailbox);
                        return steps.len();
                    }
                    Err(e) => {
                        tracing::warn!("could not start remote input: {e}");
                        *state = failed(self.settings.timing.retry, MISSING);
                        return 0;
                    }
                },
                State::Opening(mailbox) => {
                    // What does not fit is too old anyway once the user has answered.
                    let _ = mailbox.try_send(order);
                    return steps.len();
                }
                State::Open(mailbox) => mailbox.clone(),
            }
        };
        // Waits while the desktop is behind, which is what the input thread is for. Every event has
        // a limit there. An error is a session that ends right now.
        let _ = mailbox.blocking_send(order);
        steps.len()
    }

    fn blocked(&self) -> &'static str {
        match &*lock(&self.state) {
            State::Over { text, .. } | State::Failed { text, .. } => text,
            _ => MISSING,
        }
    }

    /// Ends the session, and with it the sign with which desktops show remote control. With a token
    /// the next input opens it without a question.
    fn close(&self) {
        let mut state = lock(&self.state);
        if let State::Opening(mailbox) | State::Open(mailbox) = &*state {
            // When it is full, the thread sees that everybody has let go of the mailbox.
            let _ = mailbox.try_send(Order::Close);
            *state = State::Closed;
        }
    }
}

impl Drop for PortalSink {
    fn drop(&mut self) {
        self.close();
    }
}

/// How opening a session failed.
enum Failure {
    /// The user cannot be asked now.
    Locked,
    /// Before the user could be asked.
    Early(String),
    Refused,
    /// The user was or may have been asked.
    Late(String),
}

/// Runs one session. Returns what comes after it.
async fn serve(
    settings: &Settings,
    mut orders: mpsc::Receiver<Order>,
    state: &Mutex<State>,
    own: &Mailbox,
) -> State {
    let mut waiting = VecDeque::new();
    let opened = {
        let opening = Link::open(settings);
        tokio::pin!(opening);
        loop {
            tokio::select! {
                opened = &mut opening => break opened,
                // Letting go of the connection closes the dialog as well.
                () = ended(state, own) => return State::Closed,
                order = orders.recv() => match order {
                    Some(Order::Events(at, events)) => {
                        waiting.push_back((at, events));
                        if waiting.len() > QUEUE {
                            waiting.pop_front();
                        }
                    }
                    Some(Order::Close) | None => return State::Closed,
                },
            }
        }
    };
    let mut link = match opened {
        Ok(link) => link,
        Err(Failure::Locked) => {
            tracing::info!("no remote input while the screen is locked");
            return failed(settings.timing.locked, LOCKED);
        }
        Err(Failure::Early(e)) => {
            tracing::warn!("the desktop offers no remote input: {e}");
            return failed(settings.timing.retry, MISSING);
        }
        Err(Failure::Refused) => {
            tracing::info!(
                "the user did not allow remote input; not asking again before a restart"
            );
            settings.forget_token();
            return over(REFUSED);
        }
        Err(Failure::Late(e)) => {
            tracing::warn!("the desktop did not open remote input: {e}");
            return over(ENDED);
        }
    };
    {
        let mut state = lock(state);
        match &*state {
            State::Opening(m) if m.same_channel(own) => *state = State::Open(own.clone()),
            _ => return State::Closed,
        }
    }
    tracing::info!("the desktop allows remote input");
    waiting.retain(|(at, _)| at.elapsed() < settings.timing.fresh);
    loop {
        let events = match waiting.pop_front() {
            Some((_, events)) => events,
            None => tokio::select! {
                biased;
                () = &mut link.closed => break,
                order = orders.recv() => match order {
                    Some(Order::Events(_, events)) => events,
                    Some(Order::Close) | None => {
                        link.close().await;
                        return State::Closed;
                    }
                },
            },
        };
        for event in events {
            if let Err(e) = link.send(event, settings.timing.event).await {
                tracing::debug!("the desktop did not take {event:?}: {e}");
            }
        }
    }
    // Desktops end remote control when the screen is locked, too. That is no refusal, and with a
    // token nobody is asked again.
    if link.restorable && is_locked(settings, settings.timing.lock).await {
        tracing::info!("remote input ended because the screen was locked");
        return State::Closed;
    }
    tracing::info!("the desktop ended remote input; not opening it again before a restart");
    over(ENDED)
}

/// Waits until `close` was called with a full mailbox.
async fn ended(state: &Mutex<State>, own: &Mailbox) {
    loop {
        tokio::time::sleep(Duration::from_millis(250)).await;
        let ours =
            matches!(&*lock(state), State::Opening(m) | State::Open(m) if m.same_channel(own));
        if !ours {
            return;
        }
    }
}

struct Link {
    portal: RemoteDesktop,
    session: Rc<Session<RemoteDesktop>>,
    devices: BitFlags<DeviceType>,
    /// The session is over, or the portal has gone.
    closed: Pin<Box<dyn Future<Output = ()>>>,
    /// The desktop gave a token.
    restorable: bool,
}

impl Link {
    async fn open(settings: &Settings) -> Result<Self, Failure> {
        let timing = settings.timing;
        let early = |e: &dyn std::fmt::Display| Failure::Early(e.to_string());
        let late = |e: &dyn std::fmt::Display| Failure::Late(e.to_string());
        // Desktops refuse remote control then, which must not count as a refusal by the user.
        if is_locked(settings, Duration::ZERO).await {
            return Err(Failure::Locked);
        }
        let prepared = tokio::time::timeout(timing.prepare, async {
            match settings.prepare().await {
                // A damaged token must not end remote input for good. Nobody was asked yet.
                Err(ashpd::Error::Portal(PortalError::InvalidArgument(e))) => {
                    tracing::info!("the portal does not take the kept permission: {e}");
                    settings.forget_token();
                    settings.prepare().await
                }
                prepared => prepared,
            }
        });
        let prepared = prepared.await;
        let (portal, session, mut closed) = match prepared {
            Ok(prepared) => prepared.map_err(|e| early(&e))?,
            Err(_) => return Err(early(&"no answer in time")),
        };
        // Here the desktop shows its dialog.
        let start = portal.start(&session, None, Default::default());
        let answer = tokio::select! {
            answer = tokio::time::timeout(timing.dialog, start) => answer,
            () = &mut closed => return Err(late(&"the desktop ended the session")),
        };
        let answer = match answer {
            Ok(answer) => answer.and_then(|request| request.response()),
            Err(_) => return Err(late(&"nobody answered the dialog")),
        };
        let answer = match answer {
            Ok(answer) => answer,
            Err(ashpd::Error::Response(ResponseError::Cancelled)) => return Err(Failure::Refused),
            Err(e) => return Err(late(&e)),
        };
        // A token is good for one time. Without a new one the old one is worth nothing.
        match answer.restore_token() {
            Some(token) => settings.keep_token(token),
            None => settings.forget_token(),
        }
        Ok(Self {
            devices: answer.devices(),
            restorable: answer.restore_token().is_some(),
            portal,
            session,
            closed,
        })
    }

    async fn send(&self, event: Event, limit: Duration) -> Result<(), String> {
        let wanted = if event.is_keyboard() {
            DeviceType::Keyboard
        } else {
            DeviceType::Pointer
        };
        if !self.devices.contains(wanted) {
            return Err("the user did not allow this device".into());
        }
        let calls = async {
            let (portal, session) = (&self.portal, &self.session);
            let state = |down| {
                if down {
                    KeyState::Pressed
                } else {
                    KeyState::Released
                }
            };
            match event {
                Event::Move { dx, dy } => {
                    let (dx, dy) = (f64::from(dx), f64::from(dy));
                    let options = Default::default();
                    portal.notify_pointer_motion(session, dx, dy, options).await
                }
                Event::Wheel { v, h } => {
                    // Down and right are positive here.
                    let (dx, dy) = (f64::from(h) * SCROLL, f64::from(-v) * SCROLL);
                    let options = Default::default();
                    portal.notify_pointer_axis(session, dx, dy, options).await
                }
                Event::Button { button, down } => {
                    // BTN_LEFT, BTN_RIGHT and BTN_MIDDLE of the kernel.
                    let code = match button {
                        PointerButton::Left => 0x110,
                        PointerButton::Right => 0x111,
                        PointerButton::Middle => 0x112,
                    };
                    let (state, options) = (state(down), Default::default());
                    portal
                        .notify_pointer_button(session, code, state, options)
                        .await
                }
                Event::Key { key, down } => {
                    let (state, options) = (state(down), Default::default());
                    portal
                        .notify_keyboard_keysym(session, key.cast_signed(), state, options)
                        .await
                }
                Event::Char(c) => {
                    let key = char_key(c).cast_signed();
                    for down in [true, false] {
                        let (state, options) = (state(down), Default::default());
                        portal
                            .notify_keyboard_keysym(session, key, state, options)
                            .await?;
                    }
                    Ok(())
                }
            }
        };
        match tokio::time::timeout(limit, calls).await {
            Ok(result) => result.map_err(|e| e.to_string()),
            Err(_) => Err("no answer in time".into()),
        }
    }

    async fn close(self) {
        let closing = tokio::time::timeout(Duration::from_secs(2), self.session.close());
        if let Ok(Err(e)) = closing.await {
            tracing::debug!("could not close the remote input session: {e}");
        }
    }
}

type Prepared = (
    RemoteDesktop,
    Rc<Session<RemoteDesktop>>,
    Pin<Box<dyn Future<Output = ()>>>,
);

impl Settings {
    /// Everything before the dialog.
    async fn prepare(&self) -> ashpd::Result<Prepared> {
        let bus = self.session.connect().await?;
        let version = portal_version(&bus, "org.freedesktop.portal.RemoteDesktop").await?;
        let gone = watch_owner(&bus, PORTAL).await?;
        let portal = RemoteDesktop::with_connection(bus).await?;
        let wanted = DeviceType::Pointer | DeviceType::Keyboard;
        let devices = portal.available_device_types().await? & wanted;
        let session = Rc::new(portal.create_session(Default::default()).await?);
        let closed = closed(session.clone(), gone).await?;
        let mut options = SelectDevicesOptions::default().set_devices(devices);
        if version >= VERSION_WITH_TOKENS {
            let token = self.read_token();
            options = options
                .set_persist_mode(PersistMode::ExplicitlyRevoked)
                .set_restore_token(token.as_deref());
        }
        portal.select_devices(&session, options).await?.response()?;
        Ok((portal, session, closed))
    }

    fn read_token(&self) -> Option<String> {
        let token = std::fs::read_to_string(self.token.as_ref()?).ok()?;
        let token = token.trim();
        (!token.is_empty()).then(|| token.to_owned())
    }

    fn keep_token(&self, token: &str) {
        if let Some(path) = &self.token
            && let Err(e) = write_private(path, token)
        {
            tracing::warn!("could not keep the permission for remote input: {e}");
        }
    }

    fn forget_token(&self) {
        if let Some(path) = &self.token {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Resolves when the session or the portal is over. Already listening when this returns, so that
/// nothing is missed.
async fn closed(
    session: Rc<Session<RemoteDesktop>>,
    portal: impl Future<Output = ()> + 'static,
) -> ashpd::Result<Pin<Box<dyn Future<Output = ()>>>> {
    let (listening, ready) = oneshot::channel();
    let mut closed: Pin<Box<dyn Future<Output = ()>>> = Box::pin(async move {
        let signal = match session.receive_closed().await {
            Ok(signal) => signal,
            Err(e) => {
                let _ = listening.send(Err(e));
                return;
            }
        };
        let _ = listening.send(Ok(()));
        tokio::pin!(signal);
        tokio::select! {
            _ = signal.next() => {}
            () = portal => {}
        }
    });
    tokio::select! {
        biased;
        ready = ready => ready.unwrap_or(Err(ashpd::Error::NoResponse))?,
        () = &mut closed => return Err(ashpd::Error::NoResponse),
    }
    Ok(closed)
}

/// Replaces the file in one step. Nobody else can read it, not even for a moment.
fn write_private(path: &Path, text: &str) -> io::Result<()> {
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".new");
    let temporary = PathBuf::from(temporary);
    // One that a crash left behind could have other permissions.
    let _ = std::fs::remove_file(&temporary);
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)
        .and_then(|mut f| f.write_all(text.as_bytes()).and_then(|()| f.sync_all()))
        .and_then(|()| std::fs::rename(&temporary, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written
}

/// Whether logind says that the screen of our session is locked, now or within `wait`.
async fn is_locked(settings: &Settings, wait: Duration) -> bool {
    let look = async {
        let deadline = Instant::now() + wait;
        let bus = settings.system.connect().await?;
        let session = Proxy::new(
            &bus,
            "org.freedesktop.login1",
            "/org/freedesktop/login1/session/auto",
            "org.freedesktop.DBus.Properties",
        )
        .await?;
        loop {
            let property = ("org.freedesktop.login1.Session", "LockedHint");
            let value: zbus::zvariant::OwnedValue = session.call("Get", &property).await?;
            let locked = bool::try_from(value)?;
            if locked || Instant::now() >= deadline {
                return zbus::Result::Ok(locked);
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    };
    look.await
        .inspect_err(|e| tracing::debug!("logind does not say whether the screen is locked: {e}"))
        .unwrap_or(false)
}
