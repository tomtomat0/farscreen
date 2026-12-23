//! Whether the screen is locked, as logind has it. GNOME, KDE and most desktops tell logind; some
//! lockers of their own, such as i3lock, do not, and then nobody knows.

use super::bus::Bus;
use std::time::{Duration, Instant};
use tokio::runtime::Runtime;
use zbus::zvariant::OwnedValue;
use zbus::{Connection, Proxy};

/// What the user reads when input from a remote is not taken for that reason.
pub(crate) const LOCKED: &str =
    "The screen of this computer is locked. Unlock it to control it from here.";

/// An answer counts for this long.
const FRESH: Duration = Duration::from_secs(1);
/// The same where logind has none.
const WITHOUT: Duration = Duration::from_secs(60);
/// Input waits at most this long for an answer.
const LIMIT: Duration = Duration::from_millis(500);

/// The question to logind, which is about the session this program belongs to.
async fn ask(bus: &Connection) -> zbus::Result<bool> {
    let session = Proxy::new(
        bus,
        "org.freedesktop.login1",
        "/org/freedesktop/login1/session/auto",
        "org.freedesktop.DBus.Properties",
    )
    .await?;
    let property = ("org.freedesktop.login1.Session", "LockedHint");
    let value: OwnedValue = session.call("Get", &property).await?;
    Ok(bool::try_from(value)?)
}

/// Whether the screen is locked, now or within `wait`.
pub(crate) async fn is_locked(system: &Bus, wait: Duration) -> bool {
    let look = async {
        let deadline = Instant::now() + wait;
        let bus = system.connect().await?;
        loop {
            let locked = ask(&bus).await?;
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

/// The same for a thread that has to know before everything it does, and does a lot.
pub(crate) struct LockWatch {
    system: Bus,
    open: Option<(Runtime, Connection)>,
    /// The last answer, and until when it counts.
    known: Option<(bool, Instant)>,
}

impl LockWatch {
    pub fn new(system: Bus) -> Self {
        Self {
            system,
            open: None,
            known: None,
        }
    }

    pub fn is_locked(&mut self) -> bool {
        if let Some((locked, until)) = self.known
            && Instant::now() < until
        {
            return locked;
        }
        let (locked, fresh) = match self.look() {
            Ok(locked) => (locked, FRESH),
            Err(e) => {
                tracing::debug!("logind does not say whether the screen is locked: {e}");
                self.open = None;
                (false, WITHOUT)
            }
        };
        self.known = Some((locked, Instant::now() + fresh));
        locked
    }

    fn look(&mut self) -> Result<bool, Box<dyn std::error::Error>> {
        let (runtime, bus) = match &mut self.open {
            Some(open) => open,
            closed => {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?;
                let connecting = async { tokio::time::timeout(LIMIT, self.system.connect()).await };
                let bus = runtime.block_on(connecting)??;
                closed.insert((runtime, bus))
            }
        };
        Ok(runtime.block_on(async { tokio::time::timeout(LIMIT, ask(bus)).await })??)
    }
}

impl Drop for LockWatch {
    fn drop(&mut self) {
        // The last owner may be the core thread, on which a runtime must not be waited for.
        if let Some((runtime, bus)) = self.open.take() {
            drop(bus);
            runtime.shutdown_background();
        }
    }
}
