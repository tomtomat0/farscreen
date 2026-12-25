//! The GlobalShortcuts portal. It is two programs on the bus: the front end, which is the same on every
//! desktop, and the back end of the desktop, which has the dialog and the keys. Each can end and come
//! again without the other.

use std::{
    collections::HashMap,
    pin::Pin,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use ashpd::desktop::{
    CreateSessionOptions, ResponseError, Session,
    global_shortcuts::{
        Activated, BindShortcutsOptions, GlobalShortcuts, ListShortcutsOptions, NewShortcut,
        Shortcut,
    },
};
use futures_util::{Stream, StreamExt};
use tokio::time::{Instant, sleep, timeout};
use zbus::{
    Address, Connection, MatchRule, Message, MessageStream, Proxy,
    fdo::DBusProxy,
    message::Type,
    names::BusName,
    proxy::{Builder, CacheProperties, MethodFlags},
    zvariant::{OwnedObjectPath, OwnedValue},
};

use super::{AT_ONCE, Entry, Memory, plasma};
use crate::{
    desktop::{APP_ID, LIMIT, START_LIMIT},
    hotkey::{portal_trigger, read_trigger},
};

pub(super) const PORTAL: &str = "org.freedesktop.portal.Desktop";
pub(super) const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
pub(super) const SHORTCUTS: &str = "org.freedesktop.portal.GlobalShortcuts";
/// The names of the back ends begin with this.
pub(super) const BACK_ENDS: &str = "org.freedesktop.impl.portal.desktop";
pub(super) const BACK_SHORTCUTS: &str = "org.freedesktop.impl.portal.GlobalShortcuts";
const SESSION: &str = "org.freedesktop.portal.Session";
pub(super) const BACK_SESSION: &str = "org.freedesktop.impl.portal.Session";

/// Between two looks at what GNOME remembers, and how many. It may answer before it has written them.
const LOOK_AGAIN: Duration = Duration::from_millis(100);
const LOOKS: u32 = 10;

/// The session bus.
#[derive(Clone)]
pub(crate) struct Link {
    /// Never used for the front end.
    pub bus: Connection,
    pub address: Address,
}

/// Names of shortcuts and the keys that the desktop has for them, empty for none.
pub(super) type Known = Vec<(String, String)>;

/// Which of the desktops with habits of their own has the back end.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Kind {
    Gnome,
    Plasma,
    Other,
}

/// What happens to the two programs.
pub(super) enum Change {
    /// The next owner of the name of the front end, or `None` when it has gone.
    Front(Option<String>),
    BackEnded,
    BackCame,
    /// The back end named a session of an earlier front end with a key, which was ended now.
    Left(Pressed),
}

/// The name of a shortcut and what came with the press.
pub(super) type Pressed = (String, HashMap<String, OwnedValue>);

/// The back ends that run: the name, who has it, and whether shortcuts are a part of it.
#[derive(Default)]
struct Running(Mutex<HashMap<String, (String, bool)>>);

/// The front end and the back ends, as they come and go.
pub(super) struct Watch {
    bus: Connection,
    owners: MessageStream,
    running: Arc<Running>,
    left: Option<Left>,
}

/// Sessions of front ends that ended while a dialog could be open. They must stay until it is answered,
/// and only the back end hears of that. A key that it reports for one shows it.
struct Left {
    paths: Vec<String>,
    pressed: MessageStream,
}

impl Left {
    async fn next(left: &mut Option<Self>) -> zbus::Result<Message> {
        let next = match left {
            Some(left) => left.pressed.next().await,
            None => None,
        };
        match next {
            Some(message) => message,
            None => std::future::pending().await,
        }
    }
}

impl Watch {
    pub async fn start(bus: &Connection) -> zbus::Result<Self> {
        let rule = MatchRule::builder()
            .msg_type(Type::Signal)
            .sender("org.freedesktop.DBus")?
            .interface("org.freedesktop.DBus")?
            .member("NameOwnerChanged")?
            .arg0ns("org.freedesktop")?
            .build();
        Ok(Self {
            bus: bus.clone(),
            owners: MessageStream::for_match_rule(rule, bus, None).await?,
            running: Arc::default(),
            left: None,
        })
    }

    pub async fn next(&mut self) -> Change {
        loop {
            let message = tokio::select! {
                message = self.owners.next() => message,
                message = Left::next(&mut self.left) => {
                    match message.ok().and_then(|message| self.left_behind(&message)) {
                        Some((path, pressed)) => {
                            self.end_session(&path).await;
                            return Change::Left(pressed);
                        }
                        None => continue,
                    }
                }
            };
            let Some(message) = message else {
                return std::future::pending().await;
            };
            let body = message.as_ref().map(|m| m.body());
            let Some(Ok((name, old, new))) =
                (body.ok()).map(|b| b.deserialize::<(String, String, String)>())
            else {
                continue;
            };
            if name == PORTAL {
                return Change::Front(Some(new).filter(|new| !new.is_empty()));
            }
            if !name.starts_with(BACK_ENDS) {
                continue;
            }
            if self.running.ended(&name, &old) {
                // With all its sessions.
                self.left = None;
                return Change::BackEnded;
            }
            if !new.is_empty() {
                return Change::BackCame;
            }
        }
    }

    /// A front end has ended, and a dialog for this session can still be open.
    pub async fn leave(&mut self, path: String) -> zbus::Result<()> {
        if let Some(left) = &mut self.left {
            left.paths.push(path);
            return Ok(());
        }
        let rule = MatchRule::builder()
            .msg_type(Type::Signal)
            .interface(BACK_SHORTCUTS)?
            .member("Activated")?
            .build();
        self.left = Some(Left {
            paths: vec![path],
            pressed: MessageStream::for_match_rule(rule, &self.bus, None).await?,
        });
        Ok(())
    }

    /// The session that this press is for and that nobody serves any more, which is forgotten with this.
    fn left_behind(&mut self, message: &Message) -> Option<(String, Pressed)> {
        let header = message.header();
        let sender = header.sender()?.as_str();
        if !(self.running.with_shortcuts().iter()).any(|(_, owner)| owner == sender) {
            return None;
        }
        let body = message.body();
        let (path, name, _time, about): (OwnedObjectPath, String, u64, HashMap<_, _>) =
            body.deserialize().ok()?;
        let left = self.left.as_mut()?;
        let found = left.paths.iter().position(|left| *left == path.as_str())?;
        let path = left.paths.swap_remove(found);
        if left.paths.is_empty() {
            self.left = None;
        }
        Some((path, (name, about)))
    }

    /// Ends a session that a front end left behind. GNOME goes on naming the oldest one with each key,
    /// and the next front end knows nothing of it.
    pub async fn end_session(&self, path: &str) {
        for (_, owner) in self.running.with_shortcuts() {
            let close = end(&self.bus, &owner, path, BACK_SESSION);
            if let Ok(Err(e)) = timeout(LIMIT, close).await {
                tracing::debug!(%e, "an old session with the desktop could not be ended");
            }
        }
    }
}

/// Closes a session. When the desktop ends, the portal can be gone already, and must not start for this.
async fn end(bus: &Connection, to: &str, path: &str, interface: &str) -> zbus::Result<()> {
    let session = Proxy::new(bus, to, path, interface).await?;
    let flags = MethodFlags::NoAutoStart.into();
    let ended = session.call_with_flags("Close", flags, &()).await;
    ended.map(|_: Option<()>| ())
}

impl Running {
    /// Whether this was a back end with shortcuts.
    fn ended(&self, name: &str, owner: &str) -> bool {
        let mut running = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let is_it = running.get(name).is_some_and(|(o, _)| o == owner);
        is_it && running.remove(name).is_some_and(|(_, has)| has)
    }

    fn with_shortcuts(&self) -> Vec<(String, String)> {
        let running = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let with = running.iter().filter(|(_, (_, has))| *has);
        with.map(|(name, (owner, _))| (name.clone(), owner.clone()))
            .collect()
    }

    /// Finds the ones that have come. They run since the first call to the front end at the latest.
    async fn look(&self, bus: &Connection) -> zbus::Result<()> {
        let names = DBusProxy::new(bus).await?;
        for name in names.list_names().await? {
            if !name.starts_with(BACK_ENDS) {
                continue;
            }
            let Ok(owner) = names.get_name_owner(name.as_ref()).await else {
                continue;
            };
            let (name, owner) = (name.to_string(), owner.to_string());
            let seen = {
                let running = self.0.lock().unwrap_or_else(PoisonError::into_inner);
                running.get(&name).is_some_and(|(o, _)| *o == owner)
            };
            if seen {
                continue;
            }
            let has = async {
                let back = Builder::<Proxy<'_>>::new(bus)
                    .destination(owner.as_str())?
                    .path(PORTAL_PATH)?
                    .interface(BACK_SHORTCUTS)?
                    .cache_properties(CacheProperties::No);
                back.build().await?.get_property::<u32>("version").await
            };
            // One that does not answer is asked again the next time.
            if let Ok(has) = timeout(LIMIT, has).await {
                let mut running = self.0.lock().unwrap_or_else(PoisonError::into_inner);
                running.insert(name, (owner, has.is_ok()));
            }
        }
        Ok(())
    }

    fn kind(&self) -> Kind {
        let kind = |(name, _): &(String, String)| match name.rsplit('.').next() {
            Some("gnome") => Some(Kind::Gnome),
            Some("kde") => Some(Kind::Plasma),
            _ => None,
        };
        let known = self.with_shortcuts().iter().find_map(kind);
        known.unwrap_or(Kind::Other)
    }
}

/// Whether the keys are in this sentence, and not only as a part of others: `F1` is not in `F12`.
pub(super) fn has_keys(shown: &str, keys: &str) -> bool {
    !keys.is_empty()
        && shown.match_indices(keys).any(|(at, _)| {
            let before = shown[..at].chars().next_back();
            let after = shown[at + keys.len()..].chars().next();
            // No word of a language has these signs, but letters can follow without a space.
            !before.is_some_and(|c| c.is_ascii_alphanumeric() || "_>".contains(c))
                && !after.is_some_and(|c| c.is_ascii_digit() || c == '_')
        })
}

type Shown = Vec<(String, HashMap<String, OwnedValue>)>;

/// What the front end tells.
pub(super) struct Signals {
    pub pressed: Pin<Box<dyn Stream<Item = Activated> + Send>>,
    /// The session, and the shortcuts that it has now. Some desktops may name only those that changed.
    pub changed: Pin<Box<dyn Stream<Item = (String, Known)> + Send>>,
}

type OpenSession = Arc<Session<GlobalShortcuts>>;

/// One front end, until it ends.
pub(super) struct Front {
    portal: GlobalShortcuts,
    link: Link,
    running: Arc<Running>,
    gnome: Memory,
    /// Its name on the bus.
    pub owner: Option<String>,
    /// It took the name of the program.
    pub named: bool,
    open: Mutex<Option<(String, OpenSession)>>,
    /// Since when a dialog can be open, and what for.
    asks: Mutex<Option<(Instant, Vec<Entry>)>>,
}

/// What the desktop said to a request: for each shortcut the keys as it writes them, or `None` when it
/// did not take it.
pub(super) struct Answer {
    pub path: String,
    pub shown: Vec<Option<String>>,
    /// Nobody can have been asked.
    pub at_once: bool,
}

/// Why there is no answer.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Refusal {
    /// The user said no.
    Declined,
    Failed,
}

fn failed(e: ashpd::Error) -> Refusal {
    tracing::warn!(%e, "the desktop refused the shortcuts");
    Refusal::Failed
}

impl Front {
    /// Over a connection of its own: the front end takes the name of the program only with the first
    /// call, and forgets it when it ends.
    pub async fn connect(
        link: &Link,
        watch: &Watch,
        gnome: &Memory,
    ) -> ashpd::Result<(Self, Signals)> {
        let bus = zbus::connection::Builder::address(link.address.clone())?;
        let bus = bus.build().await?;
        // Portals show and remember this name. It fails with older portals and without an installed
        // desktop file; then they find a name of their own.
        let mut named = false;
        if let Ok(id) = ashpd::AppID::try_from(APP_ID) {
            let name = ashpd::register_host_app_with_connection(bus.clone(), id);
            match timeout(START_LIMIT, name).await {
                Ok(Ok(())) => named = true,
                Ok(Err(e)) => tracing::debug!(%e, "the portal did not take the name"),
                Err(_) => return Err(ashpd::Error::NoResponse),
            }
        }
        // The property shows whether the portal is there and has this part; ashpd only looks for the
        // part.
        let asked = Proxy::new(&bus, PORTAL, PORTAL_PATH, SHORTCUTS).await?;
        asked.get_property::<u32>("version").await?;
        let name = BusName::try_from(PORTAL).map_err(zbus::Error::from)?;
        let owner = DBusProxy::new(&bus).await?.get_name_owner(name).await;
        let portal = GlobalShortcuts::with_connection(bus).await?;
        // ashpd would drop the whole signal when a shortcut comes without a word about its keys. GNOME
        // sends them so when the user has removed all.
        let changed = portal.receive_signal("ShortcutsChanged").await?;
        let changed = changed.filter_map(|message| async move {
            let body = message.body();
            let (path, shown): (OwnedObjectPath, Shown) = body.deserialize().ok()?;
            let keys = |about: HashMap<String, OwnedValue>| {
                let shown = about.get("trigger_description");
                let shown = shown.and_then(|text| <&str>::try_from(text).ok());
                shown.unwrap_or_default().to_owned()
            };
            let shown = shown.into_iter().map(|(name, about)| (name, keys(about)));
            Some((path.to_string(), shown.collect()))
        });
        let signals = Signals {
            pressed: Box::pin(portal.receive_activated().await?),
            changed: Box::pin(changed),
        };
        let front = Self {
            portal,
            link: link.clone(),
            running: watch.running.clone(),
            gnome: gnome.clone(),
            owner: owner.ok().map(|name| name.to_string()),
            named,
            open: Mutex::default(),
            asks: Mutex::default(),
        };
        Ok((front, signals))
    }

    /// The path of the open session, which the signals name.
    pub fn path(&self) -> Option<String> {
        let open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        open.as_ref().map(|(path, _)| path.clone())
    }

    /// Whether the user was asked and has not answered. With `surely` only after the time in which
    /// answers without a dialog come.
    pub fn asks(&self, surely: bool) -> bool {
        let asks = self.asks.lock().unwrap_or_else(PoisonError::into_inner);
        let since = asks.as_ref().map(|(since, _)| since);
        since.is_some_and(|since| !surely || since.elapsed() > AT_ONCE)
    }

    /// What the open dialog is about.
    pub fn asked(&self) -> Vec<Entry> {
        let asks = self.asks.lock().unwrap_or_else(PoisonError::into_inner);
        asks.iter().flat_map(|(_, about)| about).cloned().collect()
    }

    fn set_asks(&self, asks: Option<(Instant, Vec<Entry>)>) {
        *self.asks.lock().unwrap_or_else(PoisonError::into_inner) = asks;
    }

    pub fn kind(&self) -> Kind {
        self.running.kind()
    }

    /// A session that stays open sends its shortcuts too, and the panel would open and close. Never
    /// during a dialog: an answer to a dialog without a session makes the back end of GNOME crash.
    pub async fn close(&self) {
        self.set_asks(None);
        let open = (self.open.lock().unwrap_or_else(PoisonError::into_inner)).take();
        if let Some((path, _)) = open {
            let bus = self.portal.connection();
            let _ = timeout(START_LIMIT, end(bus, PORTAL, &path, SESSION)).await;
        }
    }

    /// A new session, in place of the open one. A session takes shortcuts only once.
    pub async fn start(&self) -> Result<(), Refusal> {
        self.close().await;
        let session = self.portal.create_session(CreateSessionOptions::default());
        let session = timeout(START_LIMIT, session).await;
        let session = session.map_err(|_| failed(ashpd::Error::NoResponse))?;
        let session = session.map_err(failed)?;
        let path = serde_json::to_value(&session).unwrap_or_default();
        let path = path.as_str().unwrap_or_default().to_owned();
        let session = Some((path, Arc::new(session)));
        *self.open.lock().unwrap_or_else(PoisonError::into_inner) = session;
        if let Ok(Err(e)) = timeout(START_LIMIT, self.running.look(&self.link.bus)).await {
            tracing::debug!(%e, "the bus does not tell what runs");
        }
        Ok(())
    }

    fn session(&self) -> Result<(String, OpenSession), Refusal> {
        let open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        open.clone().ok_or(Refusal::Failed)
    }

    /// What Plasma knows, which it tells in a new session. The others only tell what the session has.
    pub async fn known(&self) -> Option<Known> {
        let (_, session) = self.session().ok()?;
        let list = async {
            let options = ListShortcutsOptions::default();
            let list = self.portal.list_shortcuts(&session, options).await?;
            list.response()
        };
        match timeout(START_LIMIT, list).await {
            Ok(Ok(list)) => {
                let keys = |s: &Shortcut| (s.id().to_owned(), s.trigger_description().to_owned());
                let known = list.shortcuts().iter().map(keys).collect();
                Some(self.readable(known).await)
            }
            Ok(Err(e)) => {
                tracing::debug!(%e, "the desktop does not tell which shortcuts it knows");
                None
            }
            Err(_) => None,
        }
    }

    /// Plasma names the keys in the language of the desktop, and GNOME puts them into a sentence, which
    /// can go on after them. Those that cannot be read are looked up where the desktop has them.
    pub async fn readable(&self, mut shown: Known) -> Known {
        // It has them under the name of the program.
        if !self.named {
            return shown;
        }
        for (name, keys) in &mut shown {
            if keys.is_empty() || read_trigger(keys).is_some() {
                continue;
            }
            let read = match self.kind() {
                Kind::Plasma => (timeout(LIMIT, plasma::keys(&self.link.bus, name)).await)
                    .ok()
                    .flatten(),
                Kind::Gnome => self.in_gnome(name, keys).await,
                Kind::Other => None,
            };
            if let Some(read) = read {
                *keys = read;
            }
        }
        shown
    }

    /// The keys in this sentence, as GNOME remembers them. It may still have the ones from before.
    async fn in_gnome(&self, name: &str, shown: &str) -> Option<String> {
        for look in 0..LOOKS {
            if look > 0 {
                sleep(LOOK_AGAIN).await;
            }
            let known = (self.gnome)()?;
            let known = known.into_iter().find(|(known, _)| known == name);
            if let Some((_, keys)) = known.filter(|(_, keys)| has_keys(shown, keys)) {
                return Some(keys);
            }
        }
        None
    }

    /// Gives the shortcuts to the session, and waits for the user where the desktop asks, which
    /// it may do when `asks`.
    pub async fn bind(&self, entries: &[Entry], asks: bool) -> Result<Answer, Refusal> {
        let (path, session) = self.session()?;
        let shortcuts: Vec<_> = (entries.iter())
            .map(|e| {
                NewShortcut::new(e.name.as_str(), super::describe(e.id))
                    .preferred_trigger(portal_trigger(&e.key).as_str())
            })
            .collect();
        let asked = Instant::now();
        self.set_asks(asks.then(|| (asked, entries.to_vec())));
        let options = BindShortcutsOptions::default();
        let answer = (self.portal).bind_shortcuts(&session, &shortcuts, None, options);
        let answer = answer.await.map(|answer| answer.response());
        self.set_asks(None);
        let at_once = asked.elapsed() < AT_ONCE;
        let taken = answer.map_err(failed)?.map_err(|e| match e {
            ashpd::Error::Response(ResponseError::Cancelled) => Refusal::Declined,
            // That is Cancel in the dialog of GNOME 50.
            ashpd::Error::Response(ResponseError::Other) if !at_once => Refusal::Declined,
            e => failed(e),
        })?;
        // GNOME leaves out one that has no keys. Plasma 5.27 leaves out all of them, for every program.
        let nothing = (self.kind() == Kind::Gnome).then(String::new);
        let taken = taken.shortcuts().iter();
        let taken = taken.map(|s| (s.id().to_owned(), s.trigger_description().to_owned()));
        let taken = self.readable(taken.collect()).await;
        let shown = |e: &Entry| {
            let taken = taken.iter().find(|(name, _)| *name == e.name);
            let shown = taken.map(|(_, shown)| shown.clone());
            shown.or_else(|| nothing.clone())
        };
        Ok(Answer {
            path,
            shown: entries.iter().map(shown).collect(),
            at_once,
        })
    }
}
