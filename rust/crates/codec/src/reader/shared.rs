//! What the reader's thread and its users share.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

use super::sound::duration;
use super::{FileInfo, Next, Picture, Sound};
use crate::error::{CodecError, Result};

/// Longest wait for one answer of Windows.
pub(super) const LIMIT: Duration = Duration::from_secs(5);
const SOUND_AHEAD: Duration = Duration::from_secs(1);
/// A picture in 1080p takes 3 MB.
const PICTURES_AHEAD: usize = 3;

pub(super) struct Shared {
    state: Mutex<State>,
    /// Something arrived for the users.
    arrived: Condvar,
    limit: Duration,
}

#[derive(Default)]
pub(super) struct State {
    info: Option<FileInfo>,
    pub sound: Queue<Sound>,
    pub picture: Queue<Picture>,
    seek: Option<Duration>,
    stop: bool,
    error: Option<CodecError>,
    /// Since when the thread is inside a call that can hang.
    calling: Option<Instant>,
    wake: Option<Box<dyn Fn() + Send>>,
}

pub(super) struct Queue<T> {
    items: VecDeque<T>,
    /// The track is read at all.
    used: bool,
    ended: bool,
    /// Its beginning is there, that of the other track is not.
    held: bool,
    /// Since when an answer is awaited.
    asked: Option<Instant>,
}

impl<T> Default for Queue<T> {
    fn default() -> Self {
        Self {
            items: VecDeque::new(),
            used: false,
            ended: false,
            held: false,
            asked: None,
        }
    }
}

impl<T> Queue<T> {
    /// Marks the track as asked when it needs more.
    fn ask(&mut self, has_room: bool, now: Instant) -> bool {
        let ask = self.used && !self.ended && !self.held && self.asked.is_none() && has_room;
        if ask {
            self.asked = Some(now);
        }
        ask
    }

    fn clear(&mut self) {
        self.items.clear();
        self.ended = false;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Lane {
    Sound,
    Picture,
}

/// What the thread has to do now.
#[derive(Debug, PartialEq)]
pub(super) enum Job {
    Stop,
    Seek(Duration),
    Read { sound: bool, picture: bool },
}

pub(super) enum Item {
    Sound(Sound),
    Picture(Picture),
    /// Nothing more comes on this track.
    End(Lane),
}

impl Shared {
    pub fn new(limit: Duration) -> Self {
        Self {
            state: Mutex::default(),
            arrived: Condvar::new(),
            limit,
        }
    }

    // ---- for the users -------------------------------------------------------------------------

    pub fn wait_for_info(&self) -> Result<FileInfo> {
        let mut state = self.state.lock();
        loop {
            if let Some(err) = &state.error {
                return Err(err.clone());
            }
            if let Some(info) = state.info {
                return Ok(info);
            }
            let asked = [state.calling, state.sound.asked, state.picture.asked];
            let limit = self.check(&mut state, &asked)?;
            self.arrived.wait_until(&mut state, limit);
        }
    }

    pub fn next<T>(
        &self,
        wait: Duration,
        queue: impl Fn(&mut State) -> &mut Queue<T>,
    ) -> Result<Next<T>> {
        let until = Instant::now() + wait.min(Duration::from_secs(3600));
        let mut state = self.state.lock();
        loop {
            let seeking = state.seek.is_some();
            let track = queue(&mut state);
            let asked = track.asked;
            if let Some(item) = track.items.pop_front() {
                if asked.is_none() && !track.ended {
                    state.wake();
                }
                return Ok(Next::Ready(item));
            }
            if !track.used || (track.ended && !seeking) {
                return Ok(Next::End);
            }
            if let Some(err) = &state.error {
                return Err(err.clone());
            }
            let calling = state.calling;
            let limit = self.check(&mut state, &[calling, asked])?;
            if Instant::now() >= until {
                return Ok(Next::NotYet);
            }
            self.arrived.wait_until(&mut state, limit.min(until));
        }
    }

    /// Returns until when an answer may still take. Too late means that the reader is given up,
    /// because its thread may never come back.
    fn check(&self, state: &mut State, asked: &[Option<Instant>]) -> Result<Instant> {
        let now = Instant::now();
        let limit = asked.iter().flatten().min().map_or(now, |at| *at) + self.limit;
        if limit > now {
            return Ok(limit);
        }
        state.error = Some(CodecError::NoAnswer);
        state.stop = true;
        state.wake();
        Err(CodecError::NoAnswer)
    }

    pub fn seek(&self, to: Duration) {
        let mut state = self.state.lock();
        state.sound.clear();
        state.picture.clear();
        state.seek = Some(to);
        state.wake();
    }

    pub fn stop(&self) {
        let mut state = self.state.lock();
        state.stop = true;
        state.sound.clear();
        state.picture.clear();
        state.wake();
    }

    // ---- for the thread ------------------------------------------------------------------------

    /// `wake` is called when [`job`](Self::job) may have a new answer.
    pub fn on_change(&self, wake: impl Fn() + Send + 'static) {
        self.state.lock().wake = Some(Box::new(wake));
    }

    /// From here until the next [`job`](Self::job) or `calling`, the limit counts for the thread.
    pub fn calling(&self) {
        self.state.lock().calling = Some(Instant::now());
        self.arrived.notify_all();
    }

    /// Which tracks are read, before the first one is asked for.
    pub fn begin(&self, sound: bool, picture: bool) {
        let mut state = self.state.lock();
        state.sound = Queue {
            used: sound,
            ..Queue::default()
        };
        state.picture = Queue {
            used: picture,
            ..Queue::default()
        };
    }

    pub fn publish(&self, info: FileInfo) {
        let mut state = self.state.lock();
        (state.sound.held, state.picture.held) = (false, false);
        state.info = Some(info);
        self.arrived.notify_all();
    }

    /// Asks no more for this track until [`publish`](Self::publish) or `hold(lane, false)`.
    pub fn hold(&self, lane: Lane, held: bool) {
        let mut state = self.state.lock();
        match lane {
            Lane::Sound => state.sound.held = held,
            Lane::Picture => state.picture.held = held,
        }
    }

    pub fn job(&self) -> Job {
        let mut state = self.state.lock();
        state.calling = None;
        if state.stop {
            return Job::Stop;
        }
        let now = Instant::now();
        if let Some(to) = state.seek.take() {
            state.calling = Some(now);
            (state.sound.asked, state.picture.asked) = (None, None);
            return Job::Seek(to);
        }
        let waiting = (state.sound.items.iter())
            .map(|sound| duration(sound.samples.len() / 2, sound.sample_rate))
            .sum::<Duration>();
        let sound = state.sound.ask(waiting < SOUND_AHEAD, now);
        let room = state.picture.items.len() < PICTURES_AHEAD;
        let picture = state.picture.ask(room, now);
        Job::Read { sound, picture }
    }

    /// The thread got an answer for this track, whatever it was.
    pub fn answered(&self, lane: Lane) {
        let mut state = self.state.lock();
        match lane {
            Lane::Sound => state.sound.asked = None,
            Lane::Picture => state.picture.asked = None,
        }
    }

    pub fn deliver(&self, item: Item) {
        let mut state = self.state.lock();
        if state.seek.is_some() || state.stop {
            return; // It belongs to where the reader was before.
        }
        match item {
            Item::Sound(sound) => state.sound.items.push_back(sound),
            Item::Picture(picture) => state.picture.items.push_back(picture),
            Item::End(Lane::Sound) => state.sound.ended = true,
            Item::End(Lane::Picture) => state.picture.ended = true,
        }
        self.arrived.notify_all();
    }

    pub fn fail(&self, error: CodecError) {
        let mut state = self.state.lock();
        state.error.get_or_insert(error);
        self.arrived.notify_all();
    }
}

impl State {
    fn wake(&self) {
        if let Some(wake) = &self.wake {
            wake();
        }
    }
}
