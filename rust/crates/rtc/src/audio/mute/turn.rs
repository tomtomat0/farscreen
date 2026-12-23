//! Unmuting that takes longer than anybody can wait, as with a sound server that does not answer: a
//! thread goes on with it, while the next capture has to keep its hands off the marker file.

use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

use super::LocalMute;

const RETRY_FIRST: Duration = Duration::from_secs(1);
const RETRY_LAST: Duration = Duration::from_secs(30);

struct Held {
    marker: PathBuf,
    /// Somebody else asked for it.
    wanted: bool,
}

static HELD: Mutex<Vec<Held>> = Mutex::new(Vec::new());
static CHANGED: Condvar = Condvar::new();

/// The right to use the marker file, for one at a time in this process. Two would overwrite each
/// other's lines, and unmute what the other one has just muted.
pub(in crate::audio) struct Turn(PathBuf);

impl Turn {
    /// None while somebody else has it, who then knows that it is wanted.
    pub fn take(marker: &Path) -> Option<Self> {
        Self::take_from(&mut HELD.lock(), marker)
    }

    fn take_from(held: &mut Vec<Held>, marker: &Path) -> Option<Self> {
        if let Some(other) = held.iter_mut().find(|held| held.marker == marker) {
            other.wanted = true;
            CHANGED.notify_all();
            return None;
        }
        held.push(Held {
            marker: marker.to_owned(),
            wanted: false,
        });
        Some(Self(marker.to_owned()))
    }

    fn wait(marker: &Path) -> Self {
        let mut held = HELD.lock();
        loop {
            if let Some(turn) = Self::take_from(&mut held, marker) {
                return turn;
            }
            CHANGED.wait(&mut held);
        }
    }

    /// Waits for `pause`, or until somebody else wants the turn. True when somebody does.
    fn is_wanted_within(&self, pause: Duration) -> bool {
        let until = Instant::now() + pause;
        let mut held = HELD.lock();
        loop {
            if held.iter().any(|held| held.marker == self.0 && held.wanted) {
                return true;
            }
            if CHANGED.wait_until(&mut held, until).timed_out() {
                return false;
            }
        }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        HELD.lock().retain(|held| held.marker != self.0);
        CHANGED.notify_all();
    }
}

impl LocalMute {
    /// Like [`restore`](Self::restore), but on a thread of its own, which goes on until everything is
    /// unmuted. A sound server that does not answer holds nobody up.
    pub fn restore_in_background(self) {
        if self.ours.is_empty() {
            return;
        }
        let turn = Turn::take(&self.marker);
        let spawned = thread::Builder::new()
            .name("farscreen-unmute".into())
            .spawn(move || self.restore_for_good(turn, || {}));
        if let Err(err) = spawned {
            tracing::warn!(%err, "no thread to unmute the loudspeakers");
        }
    }

    /// Unmutes everything. What could not be unmuted is tried again until it worked or somebody else
    /// takes over. `tried` is called after the first time.
    pub(in crate::audio) fn restore_for_good(mut self, turn: Option<Turn>, tried: impl FnOnce()) {
        let turn = turn.unwrap_or_else(|| {
            let turn = Turn::wait(&self.marker);
            self.read_again();
            turn
        });
        self.restore();
        tried();
        let mut pause = RETRY_FIRST;
        while !self.ours.is_empty() {
            if turn.is_wanted_within(pause) {
                // The other one finds the lines in the file. They are not ours any more.
                self.ours.clear();
                return;
            }
            self.restore();
            pause = (pause * 2).min(RETRY_LAST);
        }
    }

    pub(in crate::audio) fn marker(&self) -> &Path {
        &self.marker
    }

    /// Somebody else had the turn until now.
    pub(in crate::audio) fn read_again(&mut self) {
        self.ours = Self::lines(&self.marker);
        self.look_again = true;
    }

    /// Whether something is still muted that should not be.
    pub(in crate::audio) fn is_behind(&self) -> bool {
        let mut ours = self.ours.iter();
        ours.any(|device| self.target.as_ref() != Some(device))
    }
}
