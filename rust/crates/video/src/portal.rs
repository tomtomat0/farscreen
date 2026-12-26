//! What the desktop's portal can share, and what was chosen in its dialog.
//!
//! Where Wayland shows the windows, a program does not get to know them. It asks the portal, the
//! desktop opens a dialog of its own, and the person in front of the screen picks. For that choice
//! the portal hands out a token, with which the same thing can be shared again without a dialog.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ashpd::zbus::fdo::DBusProxy;
use ashpd::zbus::zvariant::OwnedValue;
use ashpd::zbus::{self, Connection, Proxy, connection};
use parking_lot::{Condvar, Mutex};

pub use crate::capture::{Share, ShareId};
use crate::error::{Context, Result, VideoError, catch};

pub(crate) const PORTAL: &str = "org.freedesktop.portal.Desktop";
pub(crate) const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
pub(crate) const SCREEN_CAST: &str = "org.freedesktop.portal.ScreenCast";

/// For one call. The first one starts the portal, which may need a while.
const CALL_LIMIT: Duration = Duration::from_secs(20);
/// How long the list of sources waits for the first answer of the portal.
const LOOK_WAIT: Duration = Duration::from_millis(300);
/// How long an answer counts. After that it is still used until the next one is there.
const LOOK_AGAIN: Duration = Duration::from_secs(60);
/// The same for "there is no portal" and for one that offers nothing, which may only be starting.
const LOOK_AGAIN_SOON: Duration = Duration::from_secs(5);

/// Bits of `AvailableSourceTypes` and `AvailableCursorModes`.
const MONITOR: u32 = 1;
const WINDOW: u32 = 2;
const VIRTUAL: u32 = 4;
const EMBEDDED: u32 = 2;
/// The first version that has tokens.
const WITH_TOKENS: u32 = 4;

/// The ways to ask for a picture of the screen, each with a permission of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Choice {
    /// The screen or window that was chosen last time, without a dialog where the desktop allows
    /// it, else with one.
    Last,
    /// A screen or window that is chosen now, always in the dialog.
    New,
    /// A further monitor that the desktop makes for this.
    Virtual,
}

impl Choice {
    pub(crate) const ALL: [Self; 3] = [Self::Last, Self::New, Self::Virtual];
}

/// The file that keeps the permission to share the same thing again. It is read now, and written
/// with mode 0600 after every choice. Without a file the permission ends with the process.
pub fn set_token_file(path: impl Into<PathBuf>) {
    let path = path.into();
    let mut tokens = TOKENS.lock();
    match Tokens::load(&path) {
        Ok(loaded) => *tokens = loaded,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => tracing::warn!(%err, "cannot read the permission to share the screen"),
    }
    tokens.file = Some(path);
}

/// The user has just chosen to send this, so the desktop may open its dialog for the next start.
/// Every other start, as after [`VideoError::Interrupted`], only goes on with what was shared before: it
/// ends with
/// [`VideoError::NeedsDialog`] where the desktop would have to ask, and with
/// [`VideoError::SourceGone`] where the user has stopped sharing in the desktop meanwhile. Only the last
/// call counts, for one start.
pub fn may_ask(choice: Choice) {
    crate::capture::portal::may_ask(choice, false);
}

/// The same for what the user has chosen earlier and what now starts over by itself, as after the end of the
/// portal or of the connection to a receiver. A portal that has gone then gets some seconds to come by itself:
/// it mostly goes with the whole desktop, and must not begin anew in the middle of that.
pub fn may_ask_again(choice: Choice) {
    crate::capture::portal::may_ask(choice, true);
}

/// The user has chosen something else, or given up what [`may_ask`] was called for.
pub fn nothing_chosen() {
    crate::capture::portal::nothing_chosen();
}

/// After [`may_ask`], makes the next start of [`Choice::New`] open the dialog also within the seconds that
/// a session is kept for a pipeline that starts over, and also while another pipeline shows what was chosen
/// before. For when somebody wants to choose something else. What a pipeline shows is left alone;
/// [`Pipeline::set_source`](crate::Pipeline::set_source) with the same source makes it ask too.
pub fn ask_again() {
    crate::capture::portal::let_go(Choice::New);
}

static TOKENS: Mutex<Tokens> = Mutex::new(Tokens {
    file: None,
    screen: None,
    extra: None,
});

#[derive(Debug, Default)]
struct Tokens {
    file: Option<PathBuf>,
    /// Of the screen or window that was chosen last.
    screen: Option<String>,
    /// Of the monitor that the desktop makes.
    extra: Option<String>,
}

impl Tokens {
    /// One line for each: its name, a space and the token.
    fn load(path: &Path) -> io::Result<Self> {
        let text = fs::read_to_string(path)?;
        let mode = fs::metadata(path)?.permissions().mode();
        if mode & 0o077 != 0 {
            fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        }
        let find = |name: &str| {
            let mut lines = text.lines().filter_map(|line| line.split_once(' '));
            let found = lines.find(|(known, _)| *known == name);
            found.map(|(_, token)| token.trim().to_owned())
        };
        Ok(Self {
            file: None,
            screen: find("screen").filter(|token| !token.is_empty()),
            extra: find("extra").filter(|token| !token.is_empty()),
        })
    }

    fn save(&self) -> io::Result<()> {
        let Some(path) = &self.file else {
            return Ok(());
        };
        let line = |name: &str, token: &Option<String>| match token {
            Some(token) => format!("{name} {token}\n"),
            None => String::new(),
        };
        let text = line("screen", &self.screen) + &line("extra", &self.extra);
        let remove = |path: &Path| match fs::remove_file(path) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
            _ => Ok(()),
        };
        if text.is_empty() {
            return remove(path);
        }
        // A new file, so that the mode counts and nobody sees half of it.
        let mut new = path.clone().into_os_string();
        new.push(".new");
        let new = PathBuf::from(new);
        remove(&new)?;
        let mut options = OpenOptions::new();
        let mut file = options
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&new)?;
        file.write_all(text.as_bytes())?;
        fs::rename(&new, path)
    }

    fn of(&mut self, choice: Choice) -> &mut Option<String> {
        match choice {
            Choice::Last | Choice::New => &mut self.screen,
            Choice::Virtual => &mut self.extra,
        }
    }
}

/// What to show the portal so that it need not ask.
pub(crate) fn token(choice: Choice) -> Option<String> {
    match choice {
        Choice::New => None,
        _ => TOKENS.lock().of(choice).clone(),
    }
}

/// Every token is good for one time only, so the old one goes in any case.
pub(crate) fn keep_token(choice: Choice, token: Option<&str>) {
    // The portal makes them; a line break would end up in the file.
    let token = token.filter(|token| !token.is_empty() && !token.contains(char::is_control));
    let mut tokens = TOKENS.lock();
    let kept = tokens.of(choice);
    if kept.as_deref() == token {
        return;
    }
    *kept = token.map(ToOwned::to_owned);
    if let Err(err) = tokens.save() {
        tracing::warn!(%err, "cannot keep the permission to share the screen");
    }
}

/// Something was chosen before and can be shared again without a dialog.
pub(crate) fn has_last() -> bool {
    TOKENS.lock().screen.is_some()
}

/// What the portal says about itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Offer {
    version: u32,
    sources: u32,
    cursors: u32,
}

impl Offer {
    pub fn has_screens(self) -> bool {
        self.sources & (MONITOR | WINDOW) != 0
    }

    /// The desktop's part of the portal says nothing.
    pub fn is_empty(self) -> bool {
        self.sources == 0
    }

    pub fn has_virtual(self) -> bool {
        self.sources & VIRTUAL != 0
    }

    pub fn draws_pointer(self) -> bool {
        self.cursors & EMBEDDED != 0
    }

    pub fn has_tokens(self) -> bool {
        self.version >= WITH_TOKENS
    }

    pub fn has_monitors(self) -> bool {
        self.sources & MONITOR != 0
    }

    pub fn has_windows(self) -> bool {
        self.sources & WINDOW != 0
    }

    pub fn has(self, choice: Choice) -> bool {
        match choice {
            Choice::Last | Choice::New => self.has_screens(),
            Choice::Virtual => self.has_virtual(),
        }
    }
}

/// A connection of its own: the portal ends everything that belongs to it when it is dropped.
/// Belongs to the tokio runtime of the caller.
pub(crate) async fn connect() -> zbus::Result<Connection> {
    let builder = connection::Builder::session()?;
    #[cfg(test)]
    let builder = match tests::BUS.lock().clone() {
        Some(address) => connection::Builder::address(address.as_str())?,
        None => builder,
    };
    let connecting = builder.method_timeout(CALL_LIMIT).build();
    match tokio::time::timeout(CALL_LIMIT, connecting).await {
        Ok(result) => result,
        Err(_) => Err(io::Error::from(io::ErrorKind::TimedOut).into()),
    }
}

/// Asks the portal what it offers. Opens no dialog.
pub(crate) async fn look(bus: &Connection) -> zbus::Result<Offer> {
    // Asked directly: a proxy for the portal itself would go on watching it.
    let proxy = Proxy::new(bus, PORTAL, PORTAL_PATH, "org.freedesktop.DBus.Properties").await?;
    let all: HashMap<String, OwnedValue> = proxy.call("GetAll", &(SCREEN_CAST,)).await?;
    let number = |name: &str| {
        let value = all.get(name).and_then(|value| u32::try_from(value).ok());
        value.unwrap_or(0)
    };
    Ok(Offer {
        version: number("version"),
        sources: number("AvailableSourceTypes"),
        cursors: number("AvailableCursorModes"),
    })
}

/// Whether a portal that is there did not answer in time, or not at all.
pub(crate) fn is_slow(err: &zbus::Error) -> bool {
    use zbus::fdo::Error::{NoReply, TimedOut, Timeout};
    match err {
        zbus::Error::InputOutput(err) => err.kind() == io::ErrorKind::TimedOut,
        zbus::Error::FDO(err) => matches!(**err, NoReply(_) | TimedOut(_) | Timeout(_)),
        zbus::Error::MethodError(name, ..) => ["NoReply", "TimedOut", "Timeout"]
            .iter()
            .any(|end| name.as_str().strip_prefix("org.freedesktop.DBus.Error.") == Some(end)),
        _ => false,
    }
}

/// The last answer of the portal.
struct Known {
    /// None when there was no answer or no such portal.
    offer: Option<Offer>,
    at: Instant,
}

#[derive(Default)]
struct Look {
    known: Option<Known>,
    /// Since when a thread waits for the portal.
    asking: Option<Instant>,
}

static LOOK: Mutex<Look> = Mutex::new(Look {
    known: None,
    asking: None,
});
static LOOKED: Condvar = Condvar::new();

/// What the portal offers: None while it has not answered yet, Some(None) when there is none.
///
/// The portal can take seconds, or for ever, so a thread asks it. Only the callers during the first
/// moments wait for that; all others get the last answer.
pub(crate) fn offer() -> Option<Option<Offer>> {
    let mut look = LOOK.lock();
    let now = Instant::now();
    let fresh = look.known.as_ref().is_some_and(|known| {
        let limit = match known.offer {
            Some(offer) if !offer.is_empty() => LOOK_AGAIN,
            _ => LOOK_AGAIN_SOON,
        };
        now.duration_since(known.at) < limit
    });
    if !fresh && look.asking.is_none() {
        let thread = std::thread::Builder::new().name("farscreen-portal".into());
        match thread.spawn(look_now) {
            Ok(_) => look.asking = Some(now),
            Err(err) => tracing::warn!(%err, "cannot ask the portal"),
        }
    }
    while look.known.is_none()
        && let Some(since) = look.asking
    {
        if LOOKED.wait_until(&mut look, since + LOOK_WAIT).timed_out() {
            break;
        }
    }
    look.known.as_ref().map(|known| known.offer)
}

/// The body of the thread.
fn look_now() {
    let before = {
        let look = LOOK.lock();
        let offer = look.known.as_ref().and_then(|known| known.offer);
        offer.filter(|offer| !offer.is_empty())
    };
    let ask = || -> Result<Offer> {
        const WHAT: &str = "ask the portal what it offers";
        let runtime = runtime()?;
        let offer = runtime.block_on(async {
            let bus = connect().await?;
            // One that has gone may do so with the whole desktop, and must not start again for this. Whoever
            // wants to share starts it.
            if let Some(before) = before
                && !DBusProxy::new(&bus)
                    .await?
                    .name_has_owner(PORTAL.try_into()?)
                    .await?
            {
                return Ok(before);
            }
            look(&bus).await
        });
        match offer {
            Err(err) if is_slow(&err) => Err(VideoError::NoAnswer(err.to_string())),
            offer => offer.context(WHAT),
        }
    };
    let offer = catch("the look at the portal", ask).and_then(|offer| offer);
    if let Err(err) = &offer {
        tracing::info!(%err, "this desktop does not share the screen");
    }
    let mut look = LOOK.lock();
    look.asking = None;
    if let Err(VideoError::NoAnswer(_)) = offer {
        // One that stands still is not missing. What it offers is as unknown as before.
        look.known.take_if(|known| known.offer.is_none());
    } else {
        look.known = Some(Known {
            offer: offer.ok(),
            at: Instant::now(),
        });
    }
    drop(look);
    LOOKED.notify_all();
}

/// For one thread that talks to the portal.
pub(crate) fn runtime() -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| VideoError::Thread(err.to_string()))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The address of the bus with the portal of a test, in place of the session's.
    pub(crate) static BUS: Mutex<Option<String>> = Mutex::new(None);

    /// As if the last answer was too old, and waits for the next one.
    pub(crate) fn look_again() {
        look_now();
    }

    /// Of a portal that shares these kinds of sources.
    pub(crate) fn offer_of(sources: u32) -> Offer {
        Offer {
            sources,
            ..Offer::default()
        }
    }

    /// Forgets what was learned from another portal, and everything that was chosen.
    pub(crate) fn begin_with(bus: Option<String>) {
        *BUS.lock() = bus;
        let mut look = LOOK.lock();
        look.known = None;
        // A thread that still asks tells about the portal before.
        while look.asking.is_some() {
            LOOKED.wait_for(&mut look, Duration::from_secs(1));
        }
        look.known = None;
        drop(look);
        *TOKENS.lock() = Tokens::default();
        crate::capture::portal::forget_wishes();
    }

    #[test]
    fn tokens_are_kept_in_a_file_that_only_the_user_can_read() {
        let folder = std::env::temp_dir().join(format!("farscreen-tokens-{}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        let path = folder.join("portal");
        let mode = || fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        let mut tokens = Tokens {
            file: Some(path.clone()),
            screen: Some("one".into()),
            extra: None,
        };
        tokens.save().unwrap();
        assert_eq!(mode(), 0o600);
        let loaded = Tokens::load(&path).unwrap();
        assert_eq!(
            (loaded.screen.as_deref(), loaded.extra),
            (Some("one"), None)
        );

        // One that others could read is closed to them.
        fs::write(&path, "nonsense\nextra two\nscreen \n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let loaded = Tokens::load(&path).unwrap();
        assert_eq!(
            (loaded.screen, loaded.extra.as_deref()),
            (None, Some("two"))
        );
        assert_eq!(mode(), 0o600);

        // What a crash left behind is no obstacle.
        fs::write(folder.join("portal.new"), "half").unwrap();
        *tokens.of(Choice::Virtual) = Some("three".into());
        tokens.save().unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "screen one\nextra three\n"
        );
        (tokens.screen, tokens.extra) = (None, None);
        tokens.save().unwrap();
        tokens.save().unwrap();
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 0);
        fs::remove_dir(&folder).unwrap();
    }

    #[test]
    fn a_new_choice_becomes_the_last_one() {
        let mut tokens = Tokens::default();
        *tokens.of(Choice::New) = Some("new".into());
        assert_eq!(tokens.of(Choice::Last).as_deref(), Some("new"));
        assert_eq!(tokens.of(Choice::Virtual).as_deref(), None);
    }
}
