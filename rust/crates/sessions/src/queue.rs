//! Shared transport of the media queue: one item, played by any number of receivers.

use farscreen_core::MediaLibrary;
use farscreen_model::{MediaItem, MediaKind, PlaybackState, PlaybackStatus};
use std::rc::Rc;

/// Whose state speaks for all receivers when they differ.
const PRIORITY: [PlaybackState; 7] = [
    PlaybackState::Playing,
    PlaybackState::Buffering,
    PlaybackState::Loading,
    PlaybackState::Paused,
    PlaybackState::Ended,
    PlaybackState::Error,
    PlaybackState::Idle,
];

/// The queue item all media sessions are supposed to play.
#[derive(Debug, Clone, PartialEq)]
pub struct CurrentMedia {
    pub item: MediaItem,
    /// Changes with every (re)start of an item, so each start is acted upon exactly once.
    pub serial: u64,
    pub paused: bool,
}

/// How one receiver is doing with one item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Running,
    Finished,
    Failed,
    /// Somebody pressed stop on the receiver.
    Stopped,
}

/// What the queue needs to know of one receiver's progress.
#[derive(Debug, Clone, PartialEq)]
pub struct MediaSnapshot {
    pub serial: u64,
    pub outcome: Outcome,
    pub status: PlaybackStatus,
}

/// What the queue needs to know of one session that plays it.
#[derive(Debug, Clone, PartialEq)]
pub struct Member {
    pub media: Option<MediaSnapshot>,
    pub failed: bool,
    pub connected: bool,
}

/// Position now, extrapolated while playing.
pub fn current_position(status: &PlaybackStatus, now_ms: u64) -> f64 {
    if status.state != PlaybackState::Playing || status.at == 0 {
        return status.position_sec;
    }
    let position = status.position_sec + now_ms.saturating_sub(status.at) as f64 / 1000.0;
    status.duration_sec.map_or(position, |d| position.min(d))
}

/// The queue's own state: the item, its serial and whether it is paused.
pub struct QueuePlayer {
    media: Rc<dyn MediaLibrary>,
    item: Option<MediaItem>,
    serial: u64,
    paused: bool,
    /// Where receivers start that have nobody to follow.
    start_sec: f64,
    /// The item began because the one before ended.
    automatic: bool,
    failures: usize,
}

impl QueuePlayer {
    pub fn new(media: Rc<dyn MediaLibrary>) -> Self {
        Self {
            media,
            item: None,
            serial: 0,
            paused: false,
            start_sec: 0.0,
            automatic: false,
            failures: 0,
        }
    }

    pub fn current(&self) -> Option<CurrentMedia> {
        let item = self.item.clone()?;
        Some(CurrentMedia {
            item,
            serial: self.serial,
            paused: self.paused,
        })
    }

    /// Makes `item` the current one; members pick it up when they are told to show the queue.
    pub fn set(&mut self, item: Option<MediaItem>, automatic: bool) {
        let id = item.as_ref().map(|i| i.id.clone());
        self.item = item;
        self.serial += 1;
        self.paused = false;
        self.start_sec = 0.0;
        self.automatic = automatic;
        if !automatic {
            self.failures = 0;
        }
        self.media.set_current(id.as_deref());
    }

    pub fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
    }

    pub fn set_start(&mut self, position_sec: f64) {
        self.start_sec = position_sec;
    }

    fn active<'a>(&self, members: &'a [Member]) -> impl Iterator<Item = &'a MediaSnapshot> {
        let serial = self.serial;
        (members.iter())
            .filter_map(|m| m.media.as_ref())
            .filter(move |m| m.serial == serial)
    }

    pub fn position(&self, members: &[Member], now_ms: u64) -> f64 {
        if self
            .item
            .as_ref()
            .is_some_and(|i| i.kind == MediaKind::Image)
        {
            return 0.0;
        }
        let leader = self
            .active(members)
            .find(|m| m.outcome == Outcome::Running && m.status.state != PlaybackState::Loading);
        leader.map_or(self.start_sec, |m| current_position(&m.status, now_ms))
    }

    /// A receiver leaves: the next one to join continues where it was. True when the queue
    /// moved on and its members must be told.
    pub fn left(&mut self, media: Option<&MediaSnapshot>, members: &[Member], now_ms: u64) -> bool {
        if let Some(m) = media
            && m.serial == self.serial
            && m.outcome == Outcome::Running
        {
            self.start_sec = current_position(&m.status, now_ms);
        }
        self.progress(members)
    }

    pub fn status(&self, members: &[Member], now_ms: u64) -> PlaybackStatus {
        let Some(item) = &self.item else {
            return PlaybackStatus::IDLE;
        };
        let list: Vec<&MediaSnapshot> = self.active(members).collect();
        for state in PRIORITY {
            if let Some(found) = list.iter().find(|m| m.status.state == state) {
                return found.status.clone();
            }
        }
        let waiting = members.iter().any(|m| !m.failed);
        PlaybackStatus {
            state: if waiting {
                PlaybackState::Loading
            } else {
                PlaybackState::Idle
            },
            position_sec: self.start_sec,
            duration_sec: item.duration_sec,
            at: now_ms,
            error: None,
        }
    }

    /// Moves on once every receiver is through with the current item. True when the queue moved
    /// on and its members must be told.
    pub fn progress(&mut self, members: &[Member]) -> bool {
        // Receivers without a connection must not hold up the others.
        let members: Vec<&Member> = members.iter().filter(|m| m.connected).collect();
        if self.item.is_none() || members.is_empty() {
            return false;
        }
        let serial = self.serial;
        let mut outcomes = Vec::new();
        for member in &members {
            match &member.media {
                Some(m) if m.serial == serial && m.outcome != Outcome::Running => {
                    outcomes.push(m.outcome);
                }
                _ => return false,
            }
        }
        if outcomes.iter().all(|o| *o == Outcome::Stopped) {
            self.set(None, false);
            return true;
        }
        if outcomes.contains(&Outcome::Finished) {
            self.failures = 0;
        } else {
            // A file the user picked stays visible with its error; in a running queue it is
            // skipped, but not for ever when nothing in the queue can be played.
            if !self.automatic {
                return false;
            }
            self.failures += 1;
            if self.failures >= self.media.queue().items.len() {
                return false;
            }
        }
        self.start_sec = 0.0;
        let Some(next) = self.media.next_item(false) else {
            return false;
        };
        self.set(Some(next), true);
        true
    }
}
