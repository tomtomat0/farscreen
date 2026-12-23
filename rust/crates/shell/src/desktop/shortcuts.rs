//! Global shortcuts on Wayland, where no program can take keys for itself: the GlobalShortcuts
//! portal asks the desktop for them.
//!
//! The first request for a shortcut opens a dialog of the desktop. Farscreen must not do that by
//! itself at every start, so of the shortcuts in the saved settings it asks only for those that the
//! desktop has taken before, and for one that the user has just chosen. The settings change without
//! that too: they follow the desktop, and one shortcut can be cleared. Shortcuts that do not work are
//! told at the first start with them, not at every one. The portal may come late, or be
//! started again while Farscreen runs; it is then asked for what it had taken.
//!
//! GNOME and Plasma remember a shortcut by its name and answer at once with the keys that it has there.
//! Other keys under a known name change nothing, and Plasma asks about a refused name never again, all
//! of it without a word. So what the user chooses gets a new name when the old one is used up. The
//! desktops forget names that are not asked for any more. The user may also give a shortcut other keys
//! in the desktop; the settings then follow.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    pin::Pin,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use ashpd::desktop::{
    CreateSessionOptions, ResponseError, Session,
    global_shortcuts::{
        Activated, BindShortcutsOptions, GlobalShortcuts, NewShortcut, Shortcut, ShortcutsChanged,
    },
};
use futures_util::{Stream, StreamExt};
use tokio::{
    sync::mpsc,
    time::{Instant, sleep, sleep_until, timeout},
};
use zbus::{
    Connection, Proxy,
    fdo::{DBusProxy, NameOwnerChangedStream},
    names::BusName,
    zvariant::OwnedValue,
};

use super::{Event, START_LIMIT, tell};
use crate::{
    error::ShellError,
    handle::ShellHandle,
    hotkey::{Hotkey, accelerator, portal_trigger, read_trigger},
};

const PORTAL: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const SHORTCUTS: &str = "org.freedesktop.portal.GlobalShortcuts";

/// In the file: the desktop has taken them.
const TAKEN: &str = "taken";
/// The user was told that they do not work.
const TOLD: &str = "told";

/// How long a portal that took the shortcuts before may be missing until the user hears of it.
const LATE: Duration = Duration::from_secs(60);
/// Between the end of a portal and the first question to the next one, which that may start.
const SETTLE: Duration = Duration::from_secs(1);

/// Nobody has answered a dialog when the answer comes as fast as this.
const AT_ONCE: Duration = Duration::from_millis(700);

/// The shortcut that opens the panel; the other one stops sending. The ids are those of app.
const PANEL: u16 = 1;

/// What works without the portal: a second start shows the panel. Nothing like it stops sending.
fn by_hand(id: u16) -> &'static str {
    match id {
        PANEL => {
            "add one in the settings of the desktop that starts Farscreen, which opens the panel"
        }
        _ => "use the panel or the menu of the tray icon instead",
    }
}

const ASK_AGAIN: &str = "choose it once more in Settings to be asked again";

type Keys = Vec<(u16, Hotkey)>;

/// A shortcut as the desktop knows it.
#[derive(Clone, PartialEq, Debug)]
struct Entry {
    id: u16,
    /// The id, and mostly a number behind it.
    name: String,
    key: Hotkey,
}

impl Entry {
    fn id_of(name: &str) -> Option<u16> {
        name.split('.').next()?.parse().ok()
    }

    /// Under the name that a desktop shows in its settings where the user has to give it keys there.
    fn plain(id: u16, key: Hotkey) -> Self {
        let name = id.to_string();
        Self { id, name, key }
    }

    /// Under a name that the desktop cannot know yet.
    fn fresh(id: u16, key: Hotkey) -> Self {
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        let name = format!("{id}.{}", now.unwrap_or_default().as_millis());
        Self { id, name, key }
    }

    /// Whether the desktop shows none or other keys. One that writes them in another language is
    /// believed.
    fn differs(&self, shown: &str) -> bool {
        shown.is_empty() || read_trigger(shown).is_some_and(|key| key != self.key)
    }
}

/// The shortcuts of the settings as they are now.
#[derive(Default)]
pub(super) struct Wish {
    pub keys: Keys,
    /// Those that the user has just chosen, also when they are as before: a dialog or an answer is
    /// expected for them, and for no other.
    pub chosen: Vec<u16>,
}

/// The shortcuts of a session with the portal.
#[derive(Clone, Default)]
struct Bound {
    /// The path of the session, which the signals name. Empty when it was closed.
    path: String,
    entries: Vec<Entry>,
    /// Those that have keys in the desktop.
    working: Vec<u16>,
}

/// What the desktop said to a request: for each shortcut the keys as it writes them, or `None` when it
/// did not take it.
struct Answer {
    path: String,
    shown: Vec<Option<String>>,
    /// Nobody can have been asked.
    at_once: bool,
}

/// Why there is no answer.
enum Refusal {
    /// The user said no.
    Declined,
    Failed,
}

struct Shortcuts {
    desk: Desk,
    /// Whose name the portal has: it starts, or ends when it crashes or is updated.
    owners: Option<NameOwnerChangedStream>,
    wanted: mpsc::UnboundedReceiver<Wish>,
    wish: Wish,
}

/// Who is told about shortcuts, and where they are noted.
struct Desk {
    shell: ShellHandle,
    known: PathBuf,
}

/// The program that wanted shortcuts has ended.
struct Ended;

pub(super) async fn run(
    shell: ShellHandle,
    bus: Option<Connection>,
    known: PathBuf,
    mut wanted: mpsc::UnboundedReceiver<Wish>,
) {
    // Without shortcuts the portal is not even started.
    let wish = loop {
        match wanted.recv().await {
            Some(wish) if wish.keys.is_empty() => {}
            Some(wish) => break wish,
            None => return,
        }
    };
    let owners = match &bus {
        Some(bus) => owner_changes(bus).await.ok(),
        None => None,
    };
    let mut me = Shortcuts {
        desk: Desk { shell, known },
        owners,
        wanted,
        wish,
    };
    loop {
        let connected = timeout(START_LIMIT, connect(bus.clone())).await;
        let ended = match connected {
            Ok(Ok(portal)) => me.serve(portal).await,
            Ok(Err(e)) => {
                tracing::info!(%e, "no shortcuts");
                me.wait_for_portal().await
            }
            Err(_) => {
                tracing::info!("the portal for shortcuts does not answer");
                me.wait_for_portal().await
            }
        };
        if ended.is_err() {
            return;
        }
    }
}

async fn owner_changes(bus: &Connection) -> zbus::Result<NameOwnerChangedStream> {
    let bus = DBusProxy::new(bus).await?;
    let changes = bus.receive_name_owner_changed_with_args(&[(0, PORTAL)]);
    changes.await
}

/// The next owner, or `None` when it has gone. Never comes without a bus.
async fn next_owner(owners: &mut Option<NameOwnerChangedStream>) -> Option<String> {
    let change = match owners {
        Some(owners) => owners.next().await,
        None => None,
    };
    let Some(change) = change else {
        return std::future::pending().await;
    };
    let owner = change.args().ok()?.new_owner().as_ref()?.to_string();
    Some(owner)
}

struct Portal {
    shortcuts: GlobalShortcuts,
    pressed: Pin<Box<dyn Stream<Item = Activated> + Send>>,
    changed: Pin<Box<dyn Stream<Item = ShortcutsChanged> + Send>>,
    /// Its name on the bus.
    owner: Option<String>,
}

async fn connect(bus: Option<Connection>) -> ashpd::Result<Portal> {
    // The property shows whether the portal is there and has this part; ashpd only looks for the part.
    let bus = bus.ok_or(zbus::Error::InterfaceNotFound)?;
    let asked = Proxy::new(&bus, PORTAL, PORTAL_PATH, SHORTCUTS).await?;
    asked.get_property::<u32>("version").await?;
    let name = BusName::try_from(PORTAL).map_err(zbus::Error::from)?;
    let owner = DBusProxy::new(&bus).await?.get_name_owner(name).await;
    let shortcuts = GlobalShortcuts::with_connection(bus).await?;
    let pressed = Box::pin(shortcuts.receive_activated().await?);
    let changed = Box::pin(shortcuts.receive_shortcuts_changed().await?);
    Ok(Portal {
        shortcuts,
        pressed,
        changed,
        owner: owner.ok().map(|name| name.to_string()),
    })
}

impl Shortcuts {
    /// There is no portal now. Returns when it is worth another look: a portal has come, or the user
    /// has chosen other shortcuts. Says so unless the user knows. For those that the desktop had taken
    /// before, the portal is only late, and that is worth words only when it stays away.
    async fn wait_for_portal(&mut self) -> Result<(), Ended> {
        let refuse = |desk: &Desk, id| {
            let what = "this desktop has no shortcuts for programs";
            desk.refuse(id, what, by_hand(id));
        };
        // Not noted as told: a portal that comes after all says that they can be chosen.
        let chosen = std::mem::take(&mut self.wish.chosen);
        chosen.iter().for_each(|id| refuse(&self.desk, *id));
        let mut rest = self.wish.keys.clone();
        rest.retain(|(id, _)| !chosen.contains(id));
        let had = taken(&self.desk.known, &rest);
        let (late, missing) = (rest.iter()).partition(|(id, _)| had.iter().any(|e| e.id == *id));
        for (id, _) in self.desk.untold(missing) {
            refuse(&self.desk, id);
        }
        let mut late = Some(late);
        let tell_at = Instant::now() + LATE;
        loop {
            tokio::select! {
                () = sleep_until(tell_at), if late.is_some() => {
                    for (id, _) in self.desk.untold(late.take().unwrap_or_default()) {
                        refuse(&self.desk, id);
                    }
                }
                Some(_) = next_owner(&mut self.owners) => return Ok(()),
                newer = self.wanted.recv() => return self.take(newer),
            }
        }
    }

    /// Of a shortcut that was not chosen the keys stay: the desktop has them, and the settings may not
    /// have followed yet.
    fn take(&mut self, newer: Option<Wish>) -> Result<(), Ended> {
        let Wish { mut keys, chosen } = newer.ok_or(Ended)?;
        for (id, key) in &mut keys {
            let ours = self.wish.keys.iter().find(|(ours, _)| ours == id);
            if let Some((_, ours)) = ours.filter(|_| !chosen.contains(id)) {
                *key = *ours;
            }
        }
        self.wish.chosen.extend(chosen);
        self.wish
            .chosen
            .retain(|id| keys.iter().any(|(k, _)| k == id));
        self.wish.keys = keys;
        Ok(())
    }

    /// Returns when the portal is another one than this, which knows nothing of the shortcuts.
    async fn serve(&mut self, mut portal: Portal) -> Result<(), Ended> {
        let mut bound: Option<Bound> = None;
        // A session that stays open sends its shortcuts too, and the panel would open and close.
        let mut open: Vec<Session<GlobalShortcuts>> = Vec::new();
        loop {
            // Leaves the wish as one that was dealt with, for the next portal.
            let chosen = std::mem::take(&mut self.wish.chosen);
            let binding = (self.desk).bind(
                &portal.shortcuts,
                &mut open,
                &self.wish.keys,
                &chosen,
                bound.as_ref(),
            );
            let now = tokio::select! {
                now = binding => now,
                // The answer to the dialog may take for ever; a newer wish replaces it.
                newer = self.wanted.recv() => {
                    self.wish.chosen = chosen;
                    self.take(newer)?;
                    if let Some(bound) = &mut bound {
                        bound.path.clear();
                    }
                    continue;
                }
                () = other_owner(&mut self.owners, &portal.owner) => {
                    self.wish.chosen = chosen;
                    sleep(SETTLE).await;
                    return Ok(());
                }
            };
            for entry in now.iter().flat_map(|b| &b.entries) {
                self.follow(entry);
            }
            bound = now;
            loop {
                tokio::select! {
                    newer = self.wanted.recv() => {
                        self.take(newer)?;
                        break;
                    }
                    Some(key) = portal.pressed.next() => {
                        let ours = bound.as_ref().map(|b| b.path.as_str());
                        if ours == Some(key.session_handle().as_str())
                            && let Some(id) = Entry::id_of(key.shortcut_id())
                        {
                            let token = token_of(key.options());
                            tell(&self.desk.shell, Event::Hotkey { id, token });
                        }
                    }
                    Some(news) = portal.changed.next() => {
                        if let Some(bound) = &mut bound
                            && bound.path == news.session_handle().as_str()
                        {
                            self.changed(bound, news.shortcuts());
                        }
                    }
                    () = other_owner(&mut self.owners, &portal.owner) => {
                        tracing::info!("the portal for shortcuts has ended");
                        sleep(SETTLE).await;
                        return Ok(());
                    }
                }
            }
        }
    }

    /// The wish takes the keys that the desktop has, as the settings do.
    fn follow(&mut self, entry: &Entry) {
        if let Some((_, key)) = self.wish.keys.iter_mut().find(|(id, _)| *id == entry.id) {
            *key = entry.key;
        }
    }

    /// The user has changed something in the settings of the desktop.
    fn changed(&mut self, bound: &mut Bound, news: &[Shortcut]) {
        for entry in &mut bound.entries {
            let Some(news) = news.iter().find(|s| s.id() == entry.name) else {
                continue;
            };
            let (id, worked) = (entry.id, bound.working.contains(&entry.id));
            bound.working.retain(|w| *w != id);
            if news.trigger_description().is_empty() {
                if worked {
                    self.desk
                        .refuse(id, "its keys were taken away in the desktop", ASK_AGAIN);
                }
                continue;
            }
            bound.working.push(id);
            let key = read_trigger(news.trigger_description()).unwrap_or(entry.key);
            if key != entry.key || !worked {
                entry.key = key;
                self.desk.works(entry);
                self.follow(entry);
            }
        }
        note_taken(&self.desk.known, &bound.entries);
    }
}

impl Desk {
    fn refuse(&self, id: u16, what: &'static str, detail: &str) {
        let error = ShellError::system(what, detail);
        tell(&self.shell, Event::HotkeyRefused { id, error });
    }

    /// Makes the shortcuts of the desktop those of `keys`, as far as it lets us. It is asked for what it
    /// has taken already, which needs no question, and for the chosen ones. The others wait.
    async fn bind(
        &self,
        portal: &GlobalShortcuts,
        open: &mut Vec<Session<GlobalShortcuts>>,
        keys: &Keys,
        chosen: &[u16],
        before: Option<&Bound>,
    ) -> Option<Bound> {
        // Without a session the notes tell what the desktop took.
        let before = before.cloned().unwrap_or_else(|| Bound {
            entries: taken(&self.known, keys),
            ..Bound::default()
        });
        // One that does not work is asked for again when it is chosen again.
        let stays = |id: &u16| before.working.contains(id) || !chosen.contains(id);
        let stays = |e: &&Entry| stays(&e.id) && keys.contains(&(e.id, e.key));
        let had: Vec<Entry> = before.entries.iter().filter(stays).cloned().collect();
        let mut missing = keys.clone();
        missing.retain(|(id, _)| !had.iter().any(|e| e.id == *id));
        let (asked, waiting): (Keys, Keys) =
            (missing.iter()).partition(|(id, _)| chosen.contains(id));
        for (id, _) in self.untold(waiting) {
            tell(&self.shell, Event::HotkeyWaits(id));
        }
        if asked.is_empty() && had.len() == before.entries.len() && !before.path.is_empty() {
            // As it is already.
            return Some(before);
        }
        if !asked.is_empty() {
            let new = asked.iter().map(|(id, key)| self.name(*id, *key));
            let entries: Vec<Entry> = had.iter().cloned().chain(new).collect();
            let refusal = match self.ask(portal, open, entries, had.len()).await {
                Ok((entries, answer)) => return Some(self.accept(entries, &answer, chosen)),
                Err(refusal) => refusal,
            };
            note_told(&self.known, &asked);
            for (id, _) in asked {
                match refusal {
                    Refusal::Declined => self.refuse(id, "it was not allowed", ASK_AGAIN),
                    Refusal::Failed => self.refuse(id, "the desktop refused it", by_hand(id)),
                }
            }
        }
        close(open).await;
        if had.is_empty() {
            return None;
        }
        match request(portal, open, &had).await {
            Ok(answer) => Some(self.accept(had, &answer, &[])),
            Err(_) => {
                let keys = had.iter().map(|e| (e.id, e.key)).collect();
                for (id, _) in self.untold(keys) {
                    self.refuse(id, "the desktop refused it", ASK_AGAIN);
                }
                close(open).await;
                None
            }
        }
    }

    /// Those of the keys that the user was not told about yet, and notes them as told.
    fn untold(&self, mut keys: Keys) -> Keys {
        keys.retain(|key| !is_told(&self.known, &vec![*key]));
        if !keys.is_empty() {
            note_told(&self.known, &keys);
        }
        keys
    }

    /// The name for a shortcut that the user has just chosen.
    fn name(&self, id: u16, key: Hotkey) -> Entry {
        match noted_entry(&self.known, id) {
            Some((name, trigger)) if trigger == portal_trigger(&key) => Entry { id, name, key },
            Some(_) => Entry::fresh(id, key),
            None => Entry::plain(id, key),
        }
    }

    /// Asks the desktop. The first `had` of the entries it has taken already.
    async fn ask(
        &self,
        portal: &GlobalShortcuts,
        open: &mut Vec<Session<GlobalShortcuts>>,
        entries: Vec<Entry>,
        had: usize,
    ) -> Result<(Vec<Entry>, Answer), Refusal> {
        close(open).await;
        let answer = request(portal, open, &entries).await?;
        // It knows a name from an earlier time and has asked nobody.
        let is_stale = |(entry, shown): (&Entry, &Option<String>)| {
            shown.as_ref().is_some_and(|shown| entry.differs(shown))
        };
        let stale: Vec<bool> = entries.iter().zip(&answer.shown).map(is_stale).collect();
        if !answer.at_once || !stale[had..].contains(&true) {
            return Ok((entries, answer));
        }
        let renewed = |(i, e): (usize, &Entry)| match i >= had && stale[i] {
            true => Entry::fresh(e.id, e.key),
            false => e.clone(),
        };
        let renewed: Vec<Entry> = entries.iter().enumerate().map(renewed).collect();
        close(open).await;
        let second = request(portal, open, &renewed).await?;
        let mut shown = renewed.iter().zip(&second.shown).skip(had);
        if !second.at_once || !shown.any(is_stale) {
            return Ok((renewed, second));
        }
        // This desktop never asks: the user gives keys to a name there, and it must stay the same.
        let plain = |(i, e): (usize, Entry)| match i >= had {
            true => Entry::plain(e.id, e.key),
            false => e,
        };
        let entries: Vec<Entry> = entries.into_iter().enumerate().map(plain).collect();
        close(open).await;
        let answer = request(portal, open, &entries).await?;
        Ok((entries, answer))
    }

    /// Notes what the desktop did, and tells what the user does not know: about the chosen ones, and
    /// about others the first time.
    fn accept(&self, entries: Vec<Entry>, answer: &Answer, chosen: &[u16]) -> Bound {
        let mut bound = Bound {
            path: answer.path.clone(),
            ..Bound::default()
        };
        for (mut entry, shown) in entries.into_iter().zip(&answer.shown) {
            let id = entry.id;
            let is_news = || {
                let key = vec![(id, entry.key)];
                let told = is_told(&self.known, &key);
                note_told(&self.known, &key);
                !told || chosen.contains(&id)
            };
            match shown.as_deref() {
                // Plasma 5.27 says yes and takes none, for every program and every time.
                None if is_news() => {
                    self.refuse(id, "the desktop did not take it", by_hand(id));
                }
                None => {}
                Some("") => {
                    if is_news() {
                        let what = "the desktop has no keys for it";
                        let detail = match answer.at_once && chosen.contains(&id) {
                            true => "give it keys in the shortcut settings of the desktop",
                            false => ASK_AGAIN,
                        };
                        self.refuse(id, what, detail);
                    }
                    bound.entries.push(entry);
                }
                Some(shown) => {
                    entry.key = read_trigger(shown).unwrap_or(entry.key);
                    bound.working.push(id);
                    bound.entries.push(entry);
                }
            }
        }
        note_taken(&self.known, &bound.entries);
        bound
            .entries
            .iter()
            .filter(|e| bound.working.contains(&e.id))
            .for_each(|e| self.works(e));
        bound
    }

    fn works(&self, entry: &Entry) {
        let (id, keys) = (entry.id, accelerator(&entry.key));
        tell(&self.shell, Event::HotkeyWorks { id, keys });
    }
}

/// Waits until the portal is not the one of this name any more.
async fn other_owner(owners: &mut Option<NameOwnerChangedStream>, ours: &Option<String>) {
    while next_owner(owners).await == *ours {}
}

async fn close(open: &mut Vec<Session<GlobalShortcuts>>) {
    for session in open.drain(..) {
        let _ = timeout(START_LIMIT, session.close()).await;
    }
}

/// Waits for the user where the desktop asks. The session goes to the open ones, whatever happens.
async fn request(
    portal: &GlobalShortcuts,
    open: &mut Vec<Session<GlobalShortcuts>>,
    entries: &[Entry],
) -> Result<Answer, Refusal> {
    let failed = |e: ashpd::Error| {
        tracing::warn!(%e, "the desktop refused the shortcuts");
        Refusal::Failed
    };
    let session = portal.create_session(CreateSessionOptions::default());
    let session = timeout(START_LIMIT, session).await;
    let session = session.map_err(|_| failed(ashpd::Error::NoResponse))?;
    open.push(session.map_err(failed)?);
    let session = &open[open.len() - 1];
    let path = serde_json::to_value(session).unwrap_or_default();
    let shortcuts: Vec<_> = (entries.iter())
        .map(|e| {
            NewShortcut::new(e.name.as_str(), describe(e.id))
                .preferred_trigger(portal_trigger(&e.key).as_str())
        })
        .collect();
    let asked = Instant::now();
    let options = BindShortcutsOptions::default();
    let answer = portal.bind_shortcuts(session, &shortcuts, None, options);
    let answer = answer.await.map_err(failed)?.response();
    let at_once = asked.elapsed() < AT_ONCE;
    let taken = answer.map_err(|e| match e {
        ashpd::Error::Response(ResponseError::Cancelled) => Refusal::Declined,
        // That is Cancel in the dialog of GNOME 50.
        ashpd::Error::Response(ResponseError::Other) if !at_once => Refusal::Declined,
        e => failed(e),
    })?;
    let shown = |e: &Entry| {
        let taken = taken.shortcuts().iter().find(|s| s.id() == e.name);
        taken.map(|s| s.trigger_description().to_owned())
    };
    Ok(Answer {
        path: path.as_str().unwrap_or_default().to_owned(),
        shown: entries.iter().map(shown).collect(),
        at_once,
    })
}

/// Shown in the dialog and the settings of the desktop. The ids are those of app.
fn describe(id: u16) -> &'static str {
    match id {
        1 => "Open Farscreen",
        2 => "Stop sending",
        _ => "Farscreen",
    }
}

fn token_of(options: &HashMap<String, OwnedValue>) -> Option<String> {
    options
        .get("activation_token")
        .and_then(|t| t.try_clone().ok())
        .and_then(|t| t.try_into().ok())
}

/// The lines below `what` in the file: a name or an id, and the keys.
fn noted(file: &Path, what: &str) -> Vec<(String, String)> {
    let text = std::fs::read_to_string(file).unwrap_or_default();
    let below = text.lines().skip_while(|line| *line != what).skip(1);
    below
        .take_while(|line| ![TAKEN, TOLD].contains(line))
        .filter_map(|line| line.split_once(' '))
        .map(|(name, keys)| (name.to_owned(), keys.to_owned()))
        .collect()
}

/// The name and the keys under which the desktop has taken a shortcut.
fn noted_entry(file: &Path, id: u16) -> Option<(String, String)> {
    let noted = noted(file, TAKEN);
    (noted.into_iter()).find(|(name, _)| Entry::id_of(name) == Some(id))
}

/// Those of the keys that the desktop has taken before.
fn taken(file: &Path, keys: &Keys) -> Vec<Entry> {
    let entry = |(id, key): &(u16, Hotkey)| {
        let (name, trigger) = noted_entry(file, *id)?;
        let (id, key) = (*id, *key);
        (trigger == portal_trigger(&key)).then_some(Entry { id, name, key })
    };
    keys.iter().filter_map(entry).collect()
}

fn is_told(file: &Path, keys: &Keys) -> bool {
    let told = noted(file, TOLD);
    let line = |(id, key): &(u16, Hotkey)| (id.to_string(), portal_trigger(key));
    keys.iter().all(|key| told.contains(&line(key)))
}

fn note_taken(file: &Path, entries: &[Entry]) {
    let taken = entries.iter();
    let taken = taken.map(|e| (e.name.clone(), portal_trigger(&e.key)));
    write_notes(file, &taken.collect::<Vec<_>>(), &noted(file, TOLD));
}

fn note_told(file: &Path, keys: &Keys) {
    let mut told = noted(file, TOLD);
    for (id, key) in keys {
        let id = id.to_string();
        told.retain(|(told, _)| *told != id);
        told.push((id, portal_trigger(key)));
    }
    write_notes(file, &noted(file, TAKEN), &told);
}

fn write_notes(file: &Path, taken: &[(String, String)], told: &[(String, String)]) {
    let mut text = String::new();
    for (what, lines) in [(TAKEN, taken), (TOLD, told)] {
        if !lines.is_empty() {
            text.push_str(&format!("{what}\n"));
            text.extend(lines.iter().map(|(name, keys)| format!("{name} {keys}\n")));
        }
    }
    if std::fs::read_to_string(file).unwrap_or_default() == text {
        return;
    }
    let folder = file.parent().map_or(Ok(()), std::fs::create_dir_all);
    if let Err(e) = folder.and_then(|()| std::fs::write(file, text)) {
        tracing::warn!(%e, "could not note what the desktop did with the shortcuts");
    }
}

#[cfg(test)]
mod tests;
