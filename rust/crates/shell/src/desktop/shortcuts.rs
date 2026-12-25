//! Global shortcuts on Wayland, where no program can take keys for itself: the GlobalShortcuts
//! portal asks the desktop for them.
//!
//! What the desktop does with a request depends on the name of the shortcut. GNOME and Plasma answer a
//! name that they know at once, with the keys that they have for it, and open a dialog for one that
//! they do not know. Other keys under a known name change nothing, and Plasma asks about a refused name
//! never again, all of it without a word. The desktops forget names that are not asked for any more. So:
//!
//! - Only the user may start a dialog. At a start, and whenever one of the two programs of the portal
//!   was started again, Farscreen asks for what the desktop has taken before, and only as far as it
//!   still knows the names. The user is told once about the others: those that they never chose, and
//!   those that they have removed in the desktop.
//! - What the user chooses gets a new name when the old one is used up. When the desktop refuses it, the
//!   keys from before go on working, and the settings go back to them.
//! - A dialog of GNOME can be answered after Farscreen has quit. The next start takes what was allowed then.
//! - Farscreen can end at any moment of a change, and the settings have the new keys by then. So every choice
//!   is noted at once. The next start takes the new keys when the desktop has them, and else the old ones.
//! - While a dialog is open, no other request is made and its session stays: a second dialog confuses,
//!   and an answer to a dialog without a session makes GNOME's portal crash. What the user chooses
//!   meanwhile is asked for after the answer, which then counts only as far as it is still wanted.
//!   When the portal ends during a dialog, nobody knows whether the dialog is still there; it is not
//!   opened again until the user chooses the shortcut once more. Its session stays too, and is ended as
//!   soon as the desktop names it with a key.
//! - A portal that ends at every request is not started again for ever. The user is told, and the next
//!   choice tries it again.
//! - A shortcut can get other keys or none in the settings of the desktop. The settings follow the keys,
//!   and the user is told when they are gone. They work again when the desktop has some again.
//! - The settings change without a choice of the user too: they follow the desktop, and one shortcut can
//!   be cleared. That asks nobody.
//! - The desktops give the same keys to both shortcuts and call only one of them. The one that had them first
//!   keeps them here.
//! - What does not work is told once and noted, until it works. Settings say so all the time.

use std::{
    collections::HashMap,
    path::PathBuf,
    pin::pin,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use ashpd::desktop::global_shortcuts::Activated;
use futures_util::StreamExt;
use tokio::{
    sync::mpsc,
    time::{Instant, sleep_until, timeout},
};
use zbus::zvariant::OwnedValue;

use super::{Event, START_LIMIT, tell};
use crate::{
    error::ShellError,
    handle::ShellHandle,
    hotkey::{Hotkey, SAME_KEYS, accelerator, is_shifted_character, portal_trigger, read_trigger},
};
use file::{
    asked_name, is_told, note_asked, note_chosen, note_followed, note_given, note_gone,
    note_refused, note_taken, note_told, note_works, noted_entry, taken,
};
pub(super) use portal::Link;
use portal::{Answer, Change, Front, Kind, Known, Pressed, Refusal, Signals, Watch};

mod file;
mod gnome;
mod plasma;
mod portal;

/// How long a portal that took the shortcuts before may be missing until the user hears of it.
const LATE: Duration = Duration::from_secs(60);
/// Between the end of a portal and the first question to the next one, which that may start. Twice as long
/// after each further one that ends early.
const SETTLE: Duration = Duration::from_secs(1);
/// How long a front end that has gone may stay away after that until a question starts it again. At the end of
/// the desktop it would start in the middle of that, and hold up the next one.
const AWAY: Duration = Duration::from_secs(10);
/// After so many portals that ended early, one after the other, the next one is left alone.
const TRIES: u32 = 5;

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
const DECLINED: &str = "it was not allowed";
const NOT_ON_PLASMA: &str = "KDE Plasma does not pass on Shift with a digit or Plus";
const NOT_ON_LAYOUT: &str = "KDE Plasma does not find this key with your keyboard layout";
const STOPPED: &str = "the desktop stopped asking";
const OTHERS: &str = "the desktop has other keys for it";
const FOLLOWED: &str = "Settings show them now";
const OTHER_KEYS: &str = "choose other keys in Settings";

/// KWin looks for the character that Shift makes of a key, such as `@`, and takes the digit without a word.
fn is_dead(kind: Kind, key: &Hotkey) -> bool {
    kind == Kind::Plasma && is_shifted_character(key)
}

/// The keys that a desktop shows, or why those of the settings do not work, and what helps. The `others`
/// belong to another shortcut.
fn read_shown(
    kind: Kind,
    shown: &str,
    others: &[Hotkey],
) -> Result<Hotkey, (&'static str, String)> {
    match read_trigger(shown) {
        Some(key) if others.contains(&key) => Err((SAME_KEYS, OTHER_KEYS.into())),
        Some(key) if is_dead(kind, &key) => Err((NOT_ON_PLASMA, OTHER_KEYS.into())),
        Some(key) => Ok(key),
        None => {
            let what = "the desktop may have other keys for it";
            let detail = format!("it shows them as {shown}. Choose yours once more in Settings");
            Err((what, detail))
        }
    }
}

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

    /// Whether the desktop shows none or other keys, or some that cannot be read.
    fn differs(&self, shown: &str) -> bool {
        read_trigger(shown) != Some(self.key)
    }

    /// The shortcut in what the desktop remembers, with these keys.
    fn found(memory: &Option<Known>, id: u16, key: Hotkey) -> Option<Self> {
        let is_it = |(name, shown): &&(String, String)| {
            Self::id_of(name) == Some(id) && read_trigger(shown) == Some(key)
        };
        let (name, _) = memory.iter().flatten().find(is_it)?;
        let name = name.clone();
        Some(Self { id, name, key })
    }
}

/// The shortcuts of the settings as they are now.
#[derive(Clone, Default)]
pub(super) struct Wish {
    pub keys: Keys,
    /// Those that the user has just chosen, also when they are as before: a dialog or an answer is
    /// expected for them, and for no other.
    pub chosen: Vec<u16>,
    /// Those with a letter or digit that the keyboard does not have without Shift.
    pub shifted: Vec<u16>,
}

impl Wish {
    fn key(&self, id: u16) -> Option<Hotkey> {
        let key = self.keys.iter().find(|(wished, _)| *wished == id);
        key.map(|(_, key)| *key)
    }

    /// Of a shortcut that was not chosen the keys stay: the desktop has them, and the settings may not
    /// have followed yet.
    fn take(&mut self, newer: Wish) {
        let Wish {
            mut keys,
            chosen,
            shifted,
        } = newer;
        for (id, key) in &mut keys {
            if let Some(ours) = self.key(*id).filter(|_| !chosen.contains(id)) {
                *key = ours;
            }
        }
        self.keys = keys;
        self.shifted = shifted;
        self.choose(chosen);
    }

    fn choose(&mut self, chosen: Vec<u16>) {
        self.chosen.extend(chosen);
        self.chosen.sort_unstable();
        self.chosen.dedup();
        let keys = &self.keys;
        (self.chosen).retain(|id| keys.iter().any(|(wished, _)| wished == id));
    }

    /// Whether another shortcut has the same keys and keeps them: one that was not just chosen, or the first.
    fn is_second(&self, id: u16, key: Hotkey) -> bool {
        let rank = |id: u16| (self.chosen.contains(&id), id);
        let mut others = self.keys.iter();
        others.any(|(other, k)| *k == key && rank(*other) < rank(id))
    }

    /// Why the desktop is not even asked for a shortcut.
    fn is_no_use(&self, kind: Kind, (id, key): &(u16, Hotkey)) -> Option<&'static str> {
        if self.is_second(*id, *key) {
            return Some(SAME_KEYS);
        }
        if is_dead(kind, key) {
            return Some(NOT_ON_PLASMA);
        }
        (kind == Kind::Plasma && self.shifted.contains(id)).then_some(NOT_ON_LAYOUT)
    }

    /// The wish takes the keys that the desktop has, as the settings do.
    fn follow(&mut self, entry: &Entry) {
        if let Some((_, key)) = self.keys.iter_mut().find(|(id, _)| *id == entry.id) {
            *key = entry.key;
        }
    }
}

/// The shortcuts of a session with the portal.
#[derive(Clone, Default)]
struct Bound {
    /// The path of the session. Empty when these are only the ones in the notes.
    path: String,
    entries: Vec<Entry>,
    /// Those that have the keys in the desktop that the settings show.
    working: Vec<u16>,
    /// Those that have keys which the settings cannot show. Keys that Plasma never calls are none.
    unread: Vec<u16>,
}

impl Bound {
    fn has_keys(&self, id: u16) -> bool {
        self.working.contains(&id) || self.unread.contains(&id)
    }

    /// Whether the settings say that it does not work. A desktop of another kind can have keys for it that it
    /// does not show: Hyprland never shows any.
    fn is_off(&self, id: u16, kind: Kind) -> bool {
        let is_bound = self.entries.iter().any(|e| e.id == id);
        let is_unknown = kind == Kind::Other && is_bound && !self.unread.contains(&id);
        !self.working.contains(&id) && !is_unknown
    }
}

/// What the shell hears about the shortcut with this id.
type News = Vec<(u16, Event)>;

struct Shortcuts {
    desk: Desk,
    link: Option<Link>,
    /// Nothing comes from it without a bus.
    watch: Option<Watch>,
    wanted: mpsc::UnboundedReceiver<Wish>,
    wish: Wish,
    /// How many portals have ended early, one after the other.
    ends: u32,
}

/// What GNOME remembers, or `None` where it does not say. It tells no program, so this looks at its
/// settings.
type Memory = Arc<dyn Fn() -> Option<Known> + Send + Sync>;

/// Where the shortcuts are noted.
struct Desk {
    known: PathBuf,
    gnome: Memory,
}

/// The program that wanted shortcuts has ended.
struct Ended;

pub(super) async fn run(
    shell: ShellHandle,
    link: Option<Link>,
    known: PathBuf,
    wanted: mpsc::UnboundedReceiver<Wish>,
) {
    serve_all(shell, link, known, Arc::new(gnome::known), wanted).await;
}

async fn serve_all(
    shell: ShellHandle,
    link: Option<Link>,
    known: PathBuf,
    gnome: Memory,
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
    let watch = match &link {
        Some(link) => Watch::start(&link.bus).await.ok(),
        None => None,
    };
    let mut me = Shortcuts {
        desk: Desk { known, gnome },
        link,
        watch,
        wanted,
        wish,
        ends: 0,
    };
    me.desk.note_choice(&me.wish);
    loop {
        let ended = match me.connect().await {
            Ok((front, signals)) => {
                let served = me.serve(&shell, front, signals).await;
                match served {
                    Ok(()) if me.ends >= TRIES => me.give_up(&shell).await,
                    served => served,
                }
            }
            Err(e) => {
                tracing::info!(%e, "no shortcuts");
                me.wait_for_portal(&shell).await
            }
        };
        if ended.is_err() {
            return;
        }
    }
}

/// Never comes without a bus.
async fn next_change(watch: &mut Option<Watch>) -> Change {
    match watch {
        Some(watch) => watch.next().await,
        None => std::future::pending().await,
    }
}

fn refused(id: u16, what: &'static str, detail: &str) -> (u16, Event) {
    let error = ShellError::system(what, detail);
    (id, Event::HotkeyRefused { id, error })
}

fn works(entry: &Entry) -> (u16, Event) {
    let (id, keys) = (entry.id, accelerator(&entry.key));
    (id, Event::HotkeyWorks { id, keys })
}

fn press(shell: &ShellHandle, front: &Front, key: &Activated) {
    if front.path().as_deref() == Some(key.session_handle().as_str())
        && let Some(id) = Entry::id_of(key.shortcut_id())
    {
        let token = token_of(key.options());
        tell(shell, Event::Hotkey { id, token });
    }
}

/// A press for a session that an earlier front end left behind. GNOME names only one session with a key, so
/// this one has not heard of it.
fn press_left(shell: &ShellHandle, bound: &Option<Bound>, key: &Pressed) {
    let (name, about) = key;
    if let Some(id) = Entry::id_of(name)
        && bound.as_ref().is_some_and(|b| b.has_keys(id))
    {
        let token = token_of(about);
        tell(shell, Event::Hotkey { id, token });
    }
}

impl Shortcuts {
    async fn connect(&self) -> ashpd::Result<(Front, Signals)> {
        let (Some(link), Some(watch)) = (&self.link, &self.watch) else {
            return Err(zbus::Error::InterfaceNotFound.into());
        };
        // The first half is for the start of the portal, which gets a name then.
        let front = Front::connect(link, watch, &self.desk.gnome);
        let connected = timeout(2 * START_LIMIT, front).await;
        connected.unwrap_or(Err(ashpd::Error::NoResponse))
    }

    /// There is no portal now. Returns when it is worth another look: a portal has come, or the user
    /// has chosen other shortcuts. Says so unless the user knows. For those that the desktop had taken
    /// before, the portal is only late, and that is worth words only when it stays away.
    async fn wait_for_portal(&mut self, shell: &ShellHandle) -> Result<(), Ended> {
        let refuse = |id| {
            let what = "this desktop has no shortcuts for programs";
            tell(shell, refused(id, what, by_hand(id)).1);
        };
        // Not noted as told: a portal that comes after all says that they can be chosen.
        let chosen = std::mem::take(&mut self.wish.chosen);
        chosen.iter().for_each(|id| refuse(*id));
        let mut rest = self.wish.keys.clone();
        rest.retain(|(id, _)| !chosen.contains(id));
        let had = taken(&self.desk.known, &rest);
        let (late, missing) = (rest.iter()).partition(|(id, _)| had.iter().any(|e| e.id == *id));
        let refuse_all = |desk: &Desk, keys: Keys| {
            let untold = desk.untold(keys.clone());
            for key in keys {
                match untold.contains(&key) {
                    true => refuse(key.0),
                    false => tell(shell, Event::HotkeyOff(key.0)),
                }
            }
        };
        refuse_all(&self.desk, missing);
        let mut late = Some(late);
        let tell_at = Instant::now() + LATE;
        loop {
            tokio::select! {
                () = sleep_until(tell_at), if late.is_some() => {
                    refuse_all(&self.desk, late.take().unwrap_or_default());
                }
                change = next_change(&mut self.watch) => {
                    if let Change::Front(Some(_)) = change {
                        return Ok(());
                    }
                }
                newer = self.wanted.recv() => {
                    self.desk.hear(&mut self.wish, newer.ok_or(Ended)?);
                    return Ok(());
                }
            }
        }
    }

    /// The portal ends whenever it is asked. Each time it would start again and end, and other programs may
    /// need it. Returns when the user has chosen something.
    async fn give_up(&mut self, shell: &ShellHandle) -> Result<(), Ended> {
        let chosen = std::mem::take(&mut self.wish.chosen);
        let had = taken(&self.desk.known, &self.wish.keys);
        let mut keys = self.wish.keys.clone();
        keys.retain(|(id, _)| chosen.contains(id) || had.iter().any(|e| e.id == *id));
        let untold = self.desk.untold(keys.clone());
        for key in keys {
            let (id, _) = key;
            if !chosen.contains(&id) && !untold.contains(&key) {
                tell(shell, Event::HotkeyOff(id));
                continue;
            }
            let what = "the desktop's part for shortcuts keeps ending";
            let detail = "choose it once more in Settings to try again";
            tell(shell, refused(id, what, detail).1);
        }
        while self.wish.chosen.is_empty() {
            tokio::select! {
                newer = self.wanted.recv() => self.desk.hear(&mut self.wish, newer.ok_or(Ended)?),
                _ = next_change(&mut self.watch) => {}
            }
        }
        Ok(())
    }

    /// Returns when the front end is another one than this, which knows nothing of the shortcuts, or when
    /// it is no use to go on.
    async fn serve(
        &mut self,
        shell: &ShellHandle,
        front: Front,
        mut signals: Signals,
    ) -> Result<(), Ended> {
        let mut bound: Option<Bound> = None;
        loop {
            let change = match self.ask(shell, &front, &mut signals, &bound).await? {
                Ok((now, is_old)) => {
                    bound = now;
                    if is_old {
                        continue;
                    }
                    let since = Instant::now();
                    let change = self.listen(shell, &front, &mut signals, &mut bound).await?;
                    if since.elapsed() > SETTLE {
                        self.ends = 0;
                    }
                    match change {
                        Some(change) => change,
                        None => continue,
                    }
                }
                Err(change) => change,
            };
            // The dialog can still be open, and an answer to it would find no session.
            let (left, asks) = (front.path(), front.asks(false));
            let mut is_front = matches!(change, Change::Front(_));
            // It takes the keys from the next one only in GNOME.
            let stays = is_front && asks && front.kind() == Kind::Gnome;
            if let (true, Some(watch), Some(left)) = (stays, &mut self.watch, left.clone())
                && let Err(e) = watch.leave(left).await
            {
                tracing::debug!(%e, "the bus does not tell when the dialog is answered");
            }
            self.ends = (self.ends + 1).min(TRIES);
            let gives_up = self.ends == TRIES;
            if !gives_up {
                let gone = matches!(change, Change::Front(None));
                let pause = SETTLE * (1 << (self.ends - 1));
                is_front |= self.settle(shell, &bound, gone, pause).await?;
            }
            if let (true, false, Some(watch), Some(left)) = (is_front, asks, &self.watch, left) {
                watch.end_session(&left).await;
            }
            if is_front || gives_up {
                return Ok(());
            }
            // The next request starts the next back end.
            bound = None;
        }
    }

    /// Lets what has ended come again by itself for the time of `pause`, and longer if the front end has `gone`.
    /// Returns whether the front end is another one now, or none.
    async fn settle(
        &mut self,
        shell: &ShellHandle,
        bound: &Option<Bound>,
        mut gone: bool,
        pause: Duration,
    ) -> Result<bool, Ended> {
        let mut is_other = gone;
        for (limit, is_away) in [(pause, false), (AWAY, true)] {
            let end = Instant::now() + limit;
            while !is_away || gone {
                tokio::select! {
                    () = sleep_until(end) => break,
                    change = next_change(&mut self.watch) => match change {
                        Change::Front(owner) => {
                            gone = owner.is_none();
                            is_other = true;
                        }
                        Change::Left(key) => press_left(shell, bound, &key),
                        Change::BackEnded | Change::BackCame => {}
                    },
                    // Whoever chooses something is there, and so is the desktop.
                    newer = self.wanted.recv(), if is_away => {
                        self.desk.hear(&mut self.wish, newer.ok_or(Ended)?);
                        return Ok(true);
                    }
                }
            }
        }
        Ok(is_other)
    }

    /// Asks the desktop for what is wished, and goes on serving meanwhile, as the answer may take for
    /// ever. Returns the answer and whether something else is wished by now, or what has ended.
    async fn ask(
        &mut self,
        shell: &ShellHandle,
        front: &Front,
        signals: &mut Signals,
        before: &Option<Bound>,
    ) -> Result<Result<(Option<Bound>, bool), Change>, Ended> {
        let Self {
            desk,
            watch,
            wanted,
            wish,
            ..
        } = self;
        let asked = wish.clone();
        wish.chosen.clear();
        let mut is_old = false;
        let mut answer = pin!(desk.bind(front, &asked, before.as_ref()));
        let (bound, news) = loop {
            tokio::select! {
                // The answer knows of every change before it, so it goes first.
                biased;
                answer = &mut answer => break answer,
                newer = wanted.recv() => {
                    let newer = newer.ok_or(Ended)?;
                    if front.asks(true) {
                        let held = newer.chosen.iter().filter(|id| newer.key(**id).is_some());
                        for id in held {
                            let what = "the desktop still asks about a shortcut";
                            tell(shell, refused(*id, what, "answer its dialog first").1);
                        }
                    }
                    desk.hear(wish, newer);
                    is_old = true;
                }
                change = next_change(watch) => {
                    let ended = match &change {
                        Change::Front(owner) => *owner != front.owner,
                        Change::BackEnded => true,
                        Change::BackCame => false,
                        Change::Left(key) => {
                            press_left(shell, before, key);
                            false
                        }
                    };
                    if !ended {
                        continue;
                    }
                    wish.choose(asked.chosen.clone());
                    if front.asks(false) {
                        let mut stopped = std::mem::take(&mut wish.chosen);
                        // One can have come up without a choice, for what the desktop did not know any
                        // more. An end without a dialog is as fast as an answer.
                        let about = front.asked();
                        if front.asks(true) && !about.iter().any(|e| asked.chosen.contains(&e.id)) {
                            note_gone(&desk.known, &about);
                            stopped.extend(about.iter().map(|e| e.id));
                        }
                        let mut keys = wish.keys.clone();
                        keys.retain(|(id, _)| stopped.contains(id));
                        note_told(&desk.known, &keys);
                        for (id, _) in keys {
                            tell(shell, refused(id, STOPPED, ASK_AGAIN).1);
                        }
                    }
                    return Ok(Err(change));
                }
                Some(key) = signals.pressed.next() => press(shell, front, &key),
                Some(_) = signals.changed.next() => {}
            }
        };
        // The answer is news only for what is wished in the same way still.
        let same: Vec<u16> = (wish.keys.iter())
            .filter(|(id, key)| asked.key(*id) == Some(*key))
            .map(|(id, _)| *id)
            .collect();
        // The same choice twice has one answer.
        (wish.chosen).retain(|id| !(asked.chosen.contains(id) && same.contains(id)));
        for (_, event) in news.into_iter().filter(|(id, _)| same.contains(id)) {
            tell(shell, event);
        }
        let kind = front.kind();
        let is_off = |id| bound.as_ref().is_none_or(|b| b.is_off(id, kind));
        for id in same.iter().filter(|id| is_off(**id)) {
            tell(shell, Event::HotkeyOff(*id));
        }
        let entries = bound.iter().flat_map(|b| &b.entries);
        for entry in entries.filter(|e| same.contains(&e.id)) {
            wish.follow(entry);
        }
        Ok(Ok((bound, is_old)))
    }

    /// Passes on what happens to the shortcuts of the session. Returns when something has ended, and
    /// with `None` when the desktop is to be asked.
    async fn listen(
        &mut self,
        shell: &ShellHandle,
        front: &Front,
        signals: &mut Signals,
        bound: &mut Option<Bound>,
    ) -> Result<Option<Change>, Ended> {
        loop {
            tokio::select! {
                newer = self.wanted.recv() => {
                    self.desk.hear(&mut self.wish, newer.ok_or(Ended)?);
                    return Ok(None);
                }
                Some(key) = signals.pressed.next() => press(shell, front, &key),
                Some((path, shown)) = signals.changed.next() => {
                    if let Some(bound) = bound.as_mut().filter(|b| b.path == path) {
                        let shown = front.readable(shown).await;
                        for (_, event) in self.desk.changed(bound, &shown, front.kind()) {
                            tell(shell, event);
                        }
                        bound.entries.iter().for_each(|entry| self.wish.follow(entry));
                    }
                }
                change = next_change(&mut self.watch) => match change {
                    Change::Front(owner) if owner == front.owner => {}
                    // What did not work without it may work now.
                    Change::BackCame if bound.is_none() => return Ok(None),
                    Change::BackCame => {}
                    Change::Left(key) => {
                        press_left(shell, bound, &key);
                        // The session that is gone now had taken the keys from this one.
                        *bound = None;
                        return Ok(None);
                    }
                    ended => {
                        tracing::info!("the portal for shortcuts has ended");
                        return Ok(Some(ended));
                    }
                },
            }
        }
    }
}

impl Desk {
    /// The settings are saved a moment later, and the program can end at any time after that. So the notes
    /// are first.
    fn hear(&self, wish: &mut Wish, newer: Wish) {
        self.note_choice(&newer);
        wish.take(newer);
    }

    fn note_choice(&self, wish: &Wish) {
        let mut chosen = wish.keys.clone();
        chosen.retain(|(id, _)| wish.chosen.contains(id));
        note_chosen(&self.known, &chosen);
        // What was said about these keys before is no news of those that work until now.
        for (id, key) in chosen {
            let before = noted_entry(&self.known, id);
            if before.is_some_and(|(_, keys)| keys != portal_trigger(&key)) {
                note_works(&self.known, id);
            }
        }
    }

    /// Makes the shortcuts of the desktop those of the wish, as far as it lets us. It is asked for what
    /// it has taken already, which needs no question, and for the chosen ones. The others wait.
    async fn bind(
        &self,
        front: &Front,
        wish: &Wish,
        before: Option<&Bound>,
    ) -> (Option<Bound>, News) {
        let mut news = News::new();
        let bound = self.try_bind(front, wish, before, &mut news).await;
        if bound.is_none() {
            front.close().await;
        }
        (bound, news)
    }

    async fn try_bind(
        &self,
        front: &Front,
        wish: &Wish,
        before: Option<&Bound>,
        news: &mut News,
    ) -> Option<Bound> {
        let Wish { keys, chosen, .. } = wish;
        // Without a session the notes tell what the desktop took.
        if before.is_none() {
            note_followed(&self.known, keys);
        }
        let before = before.cloned().unwrap_or_else(|| Bound {
            entries: taken(&self.known, keys),
            ..Bound::default()
        });
        // One that does not work is asked for again when it is chosen again.
        let stays = |id: &u16| before.working.contains(id) || !chosen.contains(id);
        let stays = |e: &&Entry| {
            stays(&e.id) && keys.contains(&(e.id, e.key)) && !wish.is_second(e.id, e.key)
        };
        let had: Vec<Entry> = before.entries.iter().filter(stays).cloned().collect();
        let mut missing = keys.clone();
        missing.retain(|(id, _)| !had.iter().any(|e| e.id == *id));
        let (asked, waiting): (Keys, Keys) =
            (missing.iter()).partition(|(id, _)| chosen.contains(id));
        let (second, waiting): (Keys, Keys) =
            (waiting.iter()).partition(|(id, key)| wish.is_second(*id, *key));
        for (id, _) in self.untold(second) {
            news.push(refused(id, SAME_KEYS, OTHER_KEYS));
        }
        // Those of a dialog that was answered after the last run.
        let gnome = (!waiting.is_empty()).then(|| (self.gnome)()).flatten();
        let (late, waiting) = found_in(&gnome, waiting);
        // The program or the portal ended before the answer about them.
        let (mut cut, waiting): (Keys, Keys) =
            (waiting.iter()).partition(|key| asked_name(&self.known, key).is_some());
        self.wait(waiting, news);
        if asked.is_empty()
            && late.is_empty()
            && cut.is_empty()
            && had.len() == before.entries.len()
            && !before.path.is_empty()
        {
            // As it is already.
            let entries = before.entries.iter();
            news.extend(entries.filter(|e| chosen.contains(&e.id)).map(works));
            return Some(before);
        }
        if asked.is_empty() && had.is_empty() && late.is_empty() && cut.is_empty() {
            return None;
        }
        let started = front.start().await;
        let (memory, kind) = match started {
            Ok(()) => (self.memory(front).await, front.kind()),
            Err(_) => (None, front.kind()),
        };
        // The same keys as before were chosen once more, under a new name. Others that the desktop has for
        // that name count only where these do not work any more.
        let has_keys = |e: &Entry| {
            let mut known = memory.iter().flatten();
            known.any(|(name, shown)| *name == e.name && !shown.is_empty())
        };
        let given = |e: Entry| match self.given(&(e.id, e.key), &memory) {
            Some(given) if given.key == e.key => Some(given),
            Some(_) if !has_keys(&e) => {
                cut.push((e.id, e.key));
                None
            }
            _ => Some(e),
        };
        let had = had.into_iter().filter_map(given).collect();
        let mut had = self.still_there(had, &memory, news);
        // It is another desktop when its settings do not have them now.
        let (late, waiting) = found_in(&memory, late.iter().map(|e| (e.id, e.key)).collect());
        had.extend(late);
        self.wait(waiting, news);
        let (mut old, mut lost, mut waiting) = (Vec::new(), Vec::<Lost>::new(), Keys::new());
        for key in &cut {
            let (id, wished) = *key;
            let others = || keys.iter().filter(|key| !cut.contains(key));
            if let Some(entry) = self.given(key, &memory) {
                if entry.key != wished {
                    lost.push((id, OTHERS, FOLLOWED));
                }
                had.push(entry);
            } else if let Some(entry) = self.older(key, kind, &memory, others()) {
                lost.push((id, STOPPED, ASK_AGAIN));
                old.push(entry.clone());
                had.push(entry);
            } else {
                waiting.push(*key);
            }
        }
        self.wait(waiting, news);
        if asked.is_empty() && lost.is_empty() {
            return self.bind_known(front, started, had, &memory, news).await;
        }

        // They worked until now, and go on when the new ones are refused.
        let is_changed = |e: &&Entry| {
            let is_changed = asked.iter().any(|(id, _)| *id == e.id);
            is_changed && before.has_keys(e.id)
        };
        let changed: Vec<Entry> = before.entries.iter().filter(is_changed).cloned().collect();
        let is_there = |e: &&Entry| memory.iter().flatten().any(|(name, _)| *name == e.name);
        let kept: Vec<Entry> = changed.iter().filter(is_there).cloned().collect();
        old.extend(changed);
        let (dead, asked): (Keys, Keys) =
            (asked.iter()).partition(|key| wish.is_no_use(kind, key).is_some());
        let why = |key: &(u16, Hotkey)| Some((key.0, wish.is_no_use(kind, key)?, OTHER_KEYS));
        lost.extend(dead.iter().filter_map(why));
        note_told(&self.known, &dead);
        let mut started = started;
        if !asked.is_empty() {
            let mut entries = had.clone();
            // Plasma forgets at the answer what it is not asked for, also when that is no.
            if kind == Kind::Plasma {
                entries.extend(kept.iter().cloned());
            }
            let first = entries.len();
            entries.extend((asked.iter()).map(|(id, key)| self.name(*id, *key, &memory)));
            let answer = match started {
                Ok(()) => self.ask(front, entries, first).await,
                Err(refusal) => Err(refusal),
            };
            let refusal = match answer {
                Ok((entries, answer)) if first == had.len() && lost.is_empty() => {
                    return Some(self.accept(entries, &answer, chosen, kind, news));
                }
                Ok((entries, answer)) => {
                    // The old name goes now, or the new one that has got no keys.
                    let new = entries.into_iter().zip(answer.shown).skip(first);
                    let has_keys = |shown: &Option<String>| shown.iter().any(|s| !s.is_empty());
                    had.extend(new.filter(|(_, shown)| has_keys(shown)).map(|(e, _)| e));
                    Refusal::Declined
                }
                Err(refusal) => refusal,
            };
            let lose = asked
                .iter()
                .filter(|(id, _)| !had.iter().any(|e| e.id == *id));
            let lose: Keys = lose.copied().collect();
            note_told(&self.known, &lose);
            if refusal == Refusal::Declined {
                note_refused(&self.known, &lose);
            }
            lost.extend(lose.iter().map(|(id, _)| match refusal {
                Refusal::Declined => (*id, DECLINED, ASK_AGAIN),
                Refusal::Failed => (*id, "the desktop refused it", by_hand(*id)),
            }));
            started = front.start().await;
        }
        let is_lost = |e: &Entry| lost.iter().any(|(id, ..)| *id == e.id);
        // The other shortcut may have got these keys in the same dialog.
        let is_free = |e: &Entry| !had.iter().any(|h| h.key == e.key);
        let kept: Vec<Entry> = (kept.into_iter())
            .filter(|e| is_lost(e) && is_free(e))
            .collect();
        had.extend(kept);
        if !had.is_empty() {
            note_taken(&self.known, &had);
        }
        let mut rest = News::new();
        let bound = (self.bind_known(front, started, had, &memory, &mut rest)).await;
        news.extend(lost_news(&lost, &old, bound.as_ref(), rest));
        bound
    }

    /// What the desktop has given for these keys while nobody listened, which can be other ones.
    fn given(&self, wished: &(u16, Hotkey), memory: &Option<Known>) -> Option<Entry> {
        let (id, key) = *wished;
        let name = asked_name(&self.known, wished)?;
        let mut memory = memory.iter().flatten();
        let (_, shown) = memory.find(|(known, shown)| *known == name && !shown.is_empty())?;
        let key = read_trigger(shown).unwrap_or(key);
        // It was not asked for a name from before.
        let is_new = noted_entry(&self.known, id).is_none_or(|(before, _)| before != name);
        (is_new || key == wished.1).then_some(Entry { id, name, key })
    }

    /// The shortcut as the desktop still has it from before a change that nobody has allowed. Not when the
    /// keys are those of one of the `others`.
    fn older<'a>(
        &self,
        wished: &(u16, Hotkey),
        kind: Kind,
        memory: &Option<Known>,
        mut others: impl Iterator<Item = &'a (u16, Hotkey)>,
    ) -> Option<Entry> {
        let (id, _) = *wished;
        let (name, _) = noted_entry(&self.known, id)?;
        // GNOME's dialog is still there, and its answer counts at a later start.
        if kind == Kind::Gnome && asked_name(&self.known, wished).as_ref() != Some(&name) {
            return None;
        }
        let (_, shown) = memory.iter().flatten().find(|(known, _)| *known == name)?;
        let key = read_trigger(shown)?;
        let is_free = !others.any(|(_, other)| *other == key);
        is_free.then_some(Entry { id, name, key })
    }

    /// Gives the session what the desktop knows already.
    async fn bind_known(
        &self,
        front: &Front,
        started: Result<(), Refusal>,
        had: Vec<Entry>,
        memory: &Option<Known>,
        news: &mut News,
    ) -> Option<Bound> {
        if had.is_empty() {
            return None;
        }
        let answer = match started {
            Ok(()) => front.bind(&had, memory.is_none()).await,
            Err(refusal) => Err(refusal),
        };
        let refusal = match answer {
            Ok(answer) => return Some(self.accept(had, &answer, &[], front.kind(), news)),
            Err(refusal) => refusal,
        };
        let keys = had.iter().map(|e| (e.id, e.key)).collect();
        // The desktop did not know them and asked after all. It must not do so at every start.
        let asked = refusal == Refusal::Declined && memory.is_none();
        if asked {
            note_gone(&self.known, &had);
        }
        for (id, _) in self.untold(keys) {
            let what = match asked {
                true => DECLINED,
                false => "the desktop refused it",
            };
            news.push(refused(id, what, ASK_AGAIN));
        }
        None
    }

    /// The desktop was not asked for these, as only the user may start that.
    fn wait(&self, keys: Keys, news: &mut News) {
        let untold = self.untold(keys).into_iter();
        news.extend(untold.map(|(id, _)| (id, Event::HotkeyWaits(id))));
    }

    /// The names that the desktop knows, or `None` where it does not say.
    async fn memory(&self, front: &Front) -> Option<Known> {
        match front.kind() {
            Kind::Plasma => front.known().await,
            // Under another name than ours nothing would be found.
            Kind::Gnome if front.named => (self.gnome)(),
            _ => None,
        }
    }

    /// Those that the desktop still knows. It would open a dialog for the others.
    fn still_there(&self, had: Vec<Entry>, memory: &Option<Known>, news: &mut News) -> Vec<Entry> {
        if memory.is_none() {
            return had;
        }
        let is_there = |e: &Entry| memory.iter().flatten().any(|(name, _)| *name == e.name);
        let (mut there, gone): (Vec<_>, Vec<_>) = had.into_iter().partition(is_there);
        // Of two dialogs GNOME takes the name in the one that was answered last.
        let (renamed, gone): (Vec<_>, Vec<_>) = (gone.into_iter())
            .map(|e| (Entry::found(memory, e.id, e.key), e))
            .partition(|(found, _)| found.is_some());
        there.extend(renamed.into_iter().filter_map(|(found, _)| found));
        let gone: Vec<Entry> = gone.into_iter().map(|(_, e)| e).collect();
        note_gone(&self.known, &gone);
        for (id, _) in self.untold(gone.iter().map(|e| (e.id, e.key)).collect()) {
            let what = "it was removed in the settings of the desktop";
            news.push(refused(id, what, ASK_AGAIN));
        }
        there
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
    fn name(&self, id: u16, key: Hotkey, memory: &Option<Known>) -> Entry {
        let entry = match noted_entry(&self.known, id) {
            Some((name, trigger)) if trigger == portal_trigger(&key) => Entry { id, name, key },
            Some(_) => return Entry::fresh(id, key),
            None => Entry::plain(id, key),
        };
        let is_used =
            |(name, shown): &(String, String)| *name == entry.name && entry.differs(shown);
        match memory.iter().flatten().any(is_used) {
            true => Entry::fresh(id, key),
            false => entry,
        }
    }

    /// Asks the desktop. The first `had` of the entries it has taken already.
    async fn ask(
        &self,
        front: &Front,
        entries: Vec<Entry>,
        had: usize,
    ) -> Result<(Vec<Entry>, Answer), Refusal> {
        note_asked(&self.known, &entries[had..]);
        let answer = front.bind(&entries, true).await?;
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
        front.start().await?;
        note_asked(&self.known, &renewed[had..]);
        let second = front.bind(&renewed, true).await?;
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
        front.start().await?;
        note_asked(&self.known, &entries[had..]);
        let answer = front.bind(&entries, true).await?;
        Ok((entries, answer))
    }

    /// Notes what the desktop did, and tells what the user does not know: about the chosen ones, and
    /// about others the first time.
    fn accept(
        &self,
        entries: Vec<Entry>,
        answer: &Answer,
        chosen: &[u16],
        kind: Kind,
        news: &mut News,
    ) -> Bound {
        let mut bound = Bound {
            path: answer.path.clone(),
            ..Bound::default()
        };
        let mut others = Vec::new();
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
                    news.push(refused(id, "the desktop did not take it", by_hand(id)));
                }
                None => {}
                Some("") => {
                    if is_news() {
                        let is_chosen = chosen.contains(&id);
                        // Plasma says yes for the others, and that this one has no keys.
                        let what = match kind == Kind::Plasma && is_chosen && !answer.at_once {
                            true => DECLINED,
                            false => "the desktop shows no keys for it",
                        };
                        let detail = match answer.at_once && is_chosen {
                            true => "give it keys in the shortcut settings of the desktop",
                            false => ASK_AGAIN,
                        };
                        news.push(refused(id, what, detail));
                    }
                    bound.entries.push(entry);
                }
                Some(shown) => {
                    match read_shown(kind, shown, &others) {
                        Ok(key) => {
                            others.push(key);
                            entry.key = key;
                            bound.working.push(id);
                        }
                        Err((what, detail)) => {
                            if read_trigger(shown).is_none() {
                                bound.unread.push(id);
                            }
                            if is_news() {
                                news.push(refused(id, what, &detail));
                            }
                        }
                    }
                    bound.entries.push(entry);
                }
            }
        }
        note_taken(&self.known, &bound.entries);
        note_given(&self.known, &bound.entries);
        for entry in &bound.entries {
            if bound.working.contains(&entry.id) {
                note_works(&self.known, entry.id);
                news.push(works(entry));
            }
        }
        bound
    }

    /// The user has changed something in the settings of the desktop, which now has these for the
    /// session, or on some desktops only what is new. GNOME leaves out one without keys.
    fn changed(&self, bound: &mut Bound, shown: &Known, kind: Kind) -> News {
        let mut news = News::new();
        let is_all = kind != Kind::Other;
        let mut others = Vec::new();
        for entry in &mut bound.entries {
            let shown = shown.iter().find(|(name, _)| *name == entry.name);
            if shown.is_none() && !is_all {
                others.push(entry.key);
                continue;
            }
            let shown = shown.map_or("", |(_, shown)| shown.as_str());
            let (id, worked) = (entry.id, bound.working.contains(&entry.id));
            let had_keys = worked || bound.unread.contains(&id);
            bound.working.retain(|w| *w != id);
            bound.unread.retain(|w| *w != id);
            if shown.is_empty() {
                if had_keys {
                    let what = "its keys were taken away in the desktop";
                    news.push(refused(id, what, ASK_AGAIN));
                    note_told(&self.known, &vec![(id, entry.key)]);
                }
                continue;
            }
            let key = match read_shown(kind, shown, &others) {
                Ok(key) => key,
                Err((what, detail)) => {
                    if read_trigger(shown).is_none() {
                        bound.unread.push(id);
                    }
                    let keys = vec![(id, entry.key)];
                    if worked || !is_told(&self.known, &keys) {
                        news.push(refused(id, what, &detail));
                        note_told(&self.known, &keys);
                    }
                    continue;
                }
            };
            others.push(key);
            bound.working.push(id);
            if key != entry.key || !worked {
                entry.key = key;
                note_works(&self.known, id);
                news.push(works(entry));
            }
        }
        note_taken(&self.known, &bound.entries);
        news
    }
}

/// A chosen shortcut that the desktop did not give, why, and what helps.
type Lost = (u16, &'static str, &'static str);

/// Tells about them. The settings go back to the `old` keys that `bound` still has.
fn lost_news(lost: &[Lost], old: &[Entry], bound: Option<&Bound>, rest: News) -> News {
    let refused = lost.iter().map(|(id, what, detail)| {
        let works = bound.is_some_and(|b| b.has_keys(*id));
        let detail = match old.iter().any(|e| e.id == *id) {
            true if works => "the shortcut from before goes on working",
            true => "the shortcut from before is gone too. Choose one in Settings again",
            false => detail,
        };
        refused(*id, what, detail)
    });
    let mut news: News = refused.collect();
    let is_lost = |id: u16| lost.iter().any(|(lost, ..)| *lost == id);
    news.extend(rest.into_iter().filter(|(id, _)| !is_lost(*id)));
    let kept = bound.iter().flat_map(|b| &b.entries);
    news.extend(kept.filter(|e| is_lost(e.id)).map(|e| {
        let (id, keys) = (e.id, accelerator(&e.key));
        (id, Event::HotkeyKept { id, keys })
    }));
    news
}

/// Those of the keys that the desktop remembers, and the others.
fn found_in(memory: &Option<Known>, keys: Keys) -> (Vec<Entry>, Keys) {
    let mut found = Vec::new();
    let mut others = keys;
    others.retain(|(id, key)| {
        let entry = Entry::found(memory, *id, *key);
        let is_other = entry.is_none();
        found.extend(entry);
        is_other
    });
    (found, others)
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

#[cfg(test)]
mod tests;
