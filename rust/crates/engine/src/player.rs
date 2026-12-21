//! Plays a file into the pipelines: pictures into a `FrameFeed`, sound into a `PcmFeed`, each at
//! its time. One thread per file pipeline, which also opens the file, because that blocks.
//!
//! A new player waits paused on its first picture at `start_sec` until it is told to play: the
//! session sends that once the receiver is ready. It only seeks when told to seek, also from the
//! end. Positions count from the start of the file.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use farscreen_codec::{CodecError, ColorMatrix, FileReader, Next, Picture, Sound, Wanted};
use farscreen_core::{
    DecodeRequest, DecoderFactory, FileInput, PcmChunk, PlayerAction, PlayerStatus,
};
use farscreen_model::{FarscreenError, PlaybackState};
use farscreen_rtc::audio::PcmFeed;
use farscreen_video::{Colors, FeedPicture, FrameFeed, Matrix, Nv12};

use crate::clock;
use crate::ffmpeg::FfmpegMedia;

/// How often the position is told while playing.
const REPORT: Duration = Duration::from_millis(500);
/// Time from `Play` to the first sound, so that the first block is not late.
const LEAD: Duration = Duration::from_millis(100);
/// Sound is pushed this far ahead of its time. `PcmFeed` drops what comes 50 ms late.
const SOUND_AHEAD: Duration = Duration::from_millis(300);
/// The first picture of a paused file, and the one after a seek.
const STILL_WAIT: Duration = Duration::from_secs(2);
/// The longest sleep while playing, so that sound keeps flowing.
const STEP: Duration = Duration::from_millis(10);

/// The decoder, as the player sees it.
pub(crate) trait Media: Send {
    fn sound(&self, wait: Duration) -> Result<Next<Sound>, CodecError>;
    fn picture(&self, wait: Duration) -> Result<Next<Picture>, CodecError>;
    fn seek(&self, to: Duration);
}

impl Media for FileReader {
    fn sound(&self, wait: Duration) -> Result<Next<Sound>, CodecError> {
        FileReader::sound(self, wait)
    }

    fn picture(&self, wait: Duration) -> Result<Next<Picture>, CodecError> {
        FileReader::picture(self, wait)
    }

    fn seek(&self, to: Duration) {
        FileReader::seek(self, to);
    }
}

/// Where the player puts what is due.
pub(crate) trait Output: Send {
    fn picture(&mut self, picture: &Picture, at: Instant);
    /// False when the sound cannot be taken yet.
    fn sound(&mut self, sound: &Sound, due: Instant) -> bool;
    fn flush(&mut self);
}

/// The feeds of the pipelines.
pub(crate) struct Feeds {
    pub frames: Option<FrameFeed>,
    pub sound: Option<Arc<PcmFeed>>,
}

impl Output for Feeds {
    fn picture(&mut self, picture: &Picture, at: Instant) {
        let Some(frames) = &self.frames else { return };
        let format = &picture.format;
        let nv12 = Nv12 {
            data: picture.data.clone(),
            stride: format.width,
            rows: format.height,
            width: format.width,
            height: format.height,
            colors: Colors {
                matrix: match format.matrix {
                    ColorMatrix::Bt601 => Matrix::Bt601,
                    // BT.2020 pictures are rare in NV12; BT.709 is the nearest.
                    ColorMatrix::Bt709 | ColorMatrix::Bt2020 => Matrix::Bt709,
                },
                full_range: format.full_range,
            },
        };
        match FeedPicture::nv12(clock::timestamp(at), nv12) {
            Ok(fed) => frames.push(fed),
            Err(err) => tracing::warn!(%err, "a picture of the file was not shown"),
        }
    }

    fn sound(&mut self, sound: &Sound, due: Instant) -> bool {
        let Some(feed) = &self.sound else { return true };
        feed.push(&sound.samples, due)
    }

    fn flush(&mut self) {
        if let Some(feed) = &self.sound {
            feed.flush();
        }
    }
}

/// The player without its thread. Every method gets the current time.
pub(crate) struct Playback<M: Media, O: Output> {
    media: M,
    out: O,
    has_sound: bool,
    has_picture: bool,
    duration: Option<Duration>,
    state: PlaybackState,
    error: Option<String>,
    /// While not playing.
    position: Duration,
    /// While playing: the moment at which the file is at this position.
    anchor: Option<(Instant, Duration)>,
    picture: Option<Picture>,
    pictures_done: bool,
    sound: Option<Sound>,
    sound_done: bool,
    /// Where the media that was handed out ends.
    end: Duration,
    told: Option<PlayerStatus>,
    told_at: Option<Instant>,
}

impl<M: Media, O: Output> Playback<M, O> {
    pub(crate) fn new(
        media: M,
        out: O,
        has_sound: bool,
        has_picture: bool,
        duration: Option<Duration>,
    ) -> Self {
        Self {
            media,
            out,
            has_sound,
            has_picture,
            duration,
            state: PlaybackState::Paused,
            error: None,
            position: Duration::ZERO,
            anchor: None,
            picture: None,
            pictures_done: !has_picture,
            sound: None,
            sound_done: !has_sound,
            end: Duration::ZERO,
            told: None,
            told_at: None,
        }
    }

    /// Paused at `start`, with its picture shown.
    pub(crate) fn open_at(&mut self, start: Duration, now: Instant) -> Result<(), FarscreenError> {
        if !start.is_zero() {
            self.media.seek(self.clamp(start));
        }
        self.position = self.clamp(start);
        if self.has_picture && !self.show_still(now)? {
            return Err(crate::convert::internal(
                "The file did not show a picture in time.",
            ));
        }
        Ok(())
    }

    pub(crate) fn status(&self, now: Instant) -> PlayerStatus {
        PlayerStatus {
            state: self.state,
            position_sec: self.position_at(now).as_secs_f64(),
            duration_sec: self.duration.map(|d| d.as_secs_f64()),
            error: self.error.clone(),
        }
    }

    pub(crate) fn act(&mut self, action: PlayerAction, now: Instant) {
        match action {
            PlayerAction::Play => {
                if self.state == PlaybackState::Playing || self.state == PlaybackState::Error {
                    return;
                }
                // As a media element does: playing from the end begins again.
                if self.state == PlaybackState::Ended {
                    self.jump(Duration::ZERO);
                }
                self.state = PlaybackState::Playing;
                self.anchor = Some((now + LEAD, self.position));
            }
            PlayerAction::Pause => {
                if self.state != PlaybackState::Playing {
                    return;
                }
                let at = self.position_at(now);
                self.state = PlaybackState::Paused;
                // The sound that was handed out ahead is dropped, so it has to be read again.
                self.jump(at);
            }
            PlayerAction::Seek(seconds) => {
                let to = self.clamp(Duration::try_from_secs_f64(seconds).unwrap_or_default());
                self.jump(to);
                match self.state {
                    PlaybackState::Playing => self.anchor = Some((now + LEAD, to)),
                    // Seeking back from the end does not start it.
                    _ => {
                        if self.state == PlaybackState::Ended {
                            self.state = PlaybackState::Paused;
                        }
                        if let Err(error) = self.show_still(now) {
                            self.fail(error, now);
                        }
                    }
                }
            }
        }
        self.told_at = None;
    }

    /// Hands out what is due. Returns when to come back.
    pub(crate) fn step(&mut self, now: Instant) -> Instant {
        let mut wake = now + REPORT;
        if self.state != PlaybackState::Playing {
            return wake;
        }
        let Some((start, from)) = self.anchor else {
            return wake;
        };
        let due = |time: Duration| start + time.saturating_sub(from);
        if let Err(err) = self.feed_sound(now, due) {
            return self.fail(err, now);
        }
        match self.feed_pictures(now, due) {
            Ok(Some(next)) => wake = wake.min(next),
            Ok(None) => {}
            Err(err) => return self.fail(err, now),
        }
        if !self.sound_done
            || self.sound.is_some()
            || (!self.pictures_done && self.picture.is_none())
        {
            wake = wake.min(now + STEP);
        }
        if self.sound_done && self.pictures_done && self.sound.is_none() && self.picture.is_none() {
            let end = self.duration.unwrap_or(self.end).max(self.end);
            if now >= due(end) {
                self.state = PlaybackState::Ended;
                self.anchor = None;
                self.position = end;
                self.told_at = None;
            } else {
                wake = wake.min(due(end));
            }
        }
        wake
    }

    /// A report when the state changed or half a second passed while playing.
    pub(crate) fn report(&mut self, now: Instant) -> Option<PlayerStatus> {
        let status = self.status(now);
        let changed = self.told.as_ref().is_none_or(|told| {
            told.state != status.state
                || told.error != status.error
                || told.duration_sec != status.duration_sec
        });
        let due = self.told_at.is_none_or(|at| now >= at + REPORT);
        let moving = status.state == PlaybackState::Playing;
        if changed || (due && (moving || self.told_at.is_none())) {
            self.told = Some(status.clone());
            self.told_at = Some(now);
            return Some(status);
        }
        None
    }

    fn feed_sound(
        &mut self,
        now: Instant,
        due: impl Fn(Duration) -> Instant,
    ) -> Result<(), CodecError> {
        loop {
            if self.sound.is_none() && !self.sound_done {
                match self.media.sound(Duration::ZERO)? {
                    Next::Ready(sound) => self.sound = Some(sound),
                    Next::NotYet => return Ok(()),
                    Next::End => self.sound_done = true,
                }
            }
            let Some(sound) = &self.sound else {
                return Ok(());
            };
            let at = due(sound.time);
            if at > now + SOUND_AHEAD || !self.out.sound(sound, at) {
                return Ok(());
            }
            self.end = self.end.max(sound.time + sound.duration());
            self.sound = None;
        }
    }

    /// Shows the newest picture that is due. Returns when the next one is.
    fn feed_pictures(
        &mut self,
        now: Instant,
        due: impl Fn(Duration) -> Instant,
    ) -> Result<Option<Instant>, CodecError> {
        let mut shown = None;
        loop {
            if self.picture.is_none() && !self.pictures_done {
                match self.media.picture(Duration::ZERO)? {
                    Next::Ready(picture) => self.picture = Some(picture),
                    Next::NotYet => break,
                    Next::End => self.pictures_done = true,
                }
            }
            let Some(picture) = &self.picture else { break };
            let at = due(picture.time);
            if at > now {
                if let Some((picture, at)) = shown.take() {
                    self.out.picture(&picture, at);
                }
                return Ok(Some(at));
            }
            self.end = self.end.max(picture.time);
            shown = self.picture.take().map(|picture| (picture, at));
        }
        if let Some((picture, at)) = shown {
            self.out.picture(&picture, at);
        }
        Ok(None)
    }

    fn fail(&mut self, error: CodecError, now: Instant) -> Instant {
        tracing::warn!(%error, "the file stopped playing");
        let text = FarscreenError::from(error).message;
        self.position = self.position_at(now);
        self.state = PlaybackState::Error;
        self.error = Some(text);
        self.anchor = None;
        self.told_at = None;
        now + REPORT
    }

    /// Goes on from `to`; what was handed out ahead is dropped.
    fn jump(&mut self, to: Duration) {
        self.media.seek(to);
        self.out.flush();
        self.picture = None;
        self.sound = None;
        self.pictures_done = !self.has_picture;
        self.sound_done = !self.has_sound;
        self.end = to;
        self.position = to;
        self.anchor = None;
    }

    fn show_still(&mut self, now: Instant) -> Result<bool, CodecError> {
        if self.has_picture
            && let Next::Ready(picture) = self.media.picture(STILL_WAIT)?
        {
            self.out.picture(&picture, now);
            // It is shown; playing goes on after it.
            self.end = self.end.max(picture.time);
            return Ok(true);
        }
        Ok(false)
    }

    fn position_at(&self, now: Instant) -> Duration {
        let position = match self.anchor {
            Some((start, from)) if self.state == PlaybackState::Playing => {
                from + now.saturating_duration_since(start)
            }
            _ => self.position,
        };
        self.clamp(position)
    }

    fn clamp(&self, position: Duration) -> Duration {
        self.duration.map_or(position, |d| position.min(d))
    }
}

/// What the player thread reports.
pub(crate) enum PlayerEvent {
    /// The file is open and its first picture is in the feed.
    Opened(Result<OpenedFile, FarscreenError>),
    Status(PlayerStatus),
}

/// The feeds of an opened file.
pub(crate) struct OpenedFile {
    pub frames: Option<FrameFeed>,
    pub sound: Option<Arc<PcmFeed>>,
}

enum Order {
    Act(PlayerAction),
    Stop,
}

/// The thread of one file. Dropping it ends the thread without waiting for it.
pub(crate) struct Player {
    orders: Sender<Order>,
    stopped: Arc<AtomicBool>,
}

impl Player {
    /// Opens the file on a thread of its own. `report` runs on that thread. With `decoder`, a
    /// file whose input names ffmpeg is decoded by it (5.2); without, the caller refuses those.
    pub(crate) fn start(
        input: FileInput,
        wanted: Wanted,
        decoder: Option<DecoderFactory>,
        report: impl Fn(PlayerEvent) + Send + 'static,
    ) -> Result<Self, FarscreenError> {
        let (orders, inbox) = crossbeam_channel::unbounded();
        let stopped = Arc::new(AtomicBool::new(false));
        let worker_stopped = stopped.clone();
        std::thread::Builder::new()
            .name("farscreen-player".into())
            .spawn(move || run(input, wanted, decoder, &inbox, &worker_stopped, &report))
            .map_err(|err| {
                crate::convert::internal("The file could not be played.").with_source(err)
            })?;
        Ok(Self { orders, stopped })
    }

    /// Waits behind the opening of the file, so an action sent with a new file reaches it.
    pub(crate) fn act(&self, action: PlayerAction) {
        let _ = self.orders.send(Order::Act(action));
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        let _ = self.orders.send(Order::Stop);
    }
}

/// What an opened file has.
struct Tracks {
    duration: Option<Duration>,
    /// The rate of its sound, when it has sound.
    sound_rate: Option<u32>,
    picture: bool,
}

fn run(
    input: FileInput,
    wanted: Wanted,
    decoder: Option<DecoderFactory>,
    inbox: &Receiver<Order>,
    stopped: &AtomicBool,
    report: &dyn Fn(PlayerEvent),
) {
    if let (Some(ffmpeg), Some(factory)) = (&input.ffmpeg, &decoder) {
        let request = DecodeRequest {
            ffmpeg: ffmpeg.clone(),
            path: input.path.clone(),
            start_sec: start_of(&input).as_secs_f64(),
            sound: wanted.sound,
            picture: wanted.picture,
        };
        let media = match FfmpegMedia::open(factory, &request) {
            Ok(media) => media,
            Err(err) => {
                tracing::warn!(%err, "ffmpeg could not open a file");
                let error = CodecError::Unsupported(format!("ffmpeg: {err}"));
                report(PlayerEvent::Opened(Err(error.into())));
                return;
            }
        };
        // ffmpeg's pipe tells no length; the session knows it from probing.
        let tracks = Tracks {
            duration: None,
            sound_rate: wanted.sound.then_some(PcmChunk::RATE),
            picture: media.picture_format().is_some(),
        };
        return play(media, tracks, &input, wanted, inbox, stopped, report);
    }
    let reader = match FileReader::open(&input.path, wanted) {
        Ok(reader) => reader,
        Err(err) => {
            tracing::warn!(%err, "a file could not be opened");
            report(PlayerEvent::Opened(Err(err.into())));
            return;
        }
    };
    let info = *reader.info();
    let tracks = Tracks {
        duration: info.duration,
        sound_rate: info.sound.ready().map(|format| format.sample_rate),
        picture: info.picture.ready().is_some(),
    };
    play(reader, tracks, &input, wanted, inbox, stopped, report);
}

fn start_of(input: &FileInput) -> Duration {
    Duration::try_from_secs_f64(input.start_sec).unwrap_or_default()
}

fn play<M: Media>(
    media: M,
    tracks: Tracks,
    input: &FileInput,
    wanted: Wanted,
    inbox: &Receiver<Order>,
    stopped: &AtomicBool,
    report: &dyn Fn(PlayerEvent),
) {
    if stopped.load(Ordering::Acquire) {
        return;
    }
    let sound = match tracks.sound_rate {
        Some(rate) => match PcmFeed::new(rate) {
            Ok(feed) => Some(Arc::new(feed)),
            Err(err) => {
                report(PlayerEvent::Opened(Err(crate::convert::audio_error(err))));
                return;
            }
        },
        None => None,
    };
    let frames = tracks.picture.then(FrameFeed::new);
    if wanted.picture && frames.is_none() {
        let error = CodecError::Unsupported("the picture track could not be decoded".into());
        report(PlayerEvent::Opened(Err(error.into())));
        return;
    }
    let feeds = Feeds {
        frames: frames.clone(),
        sound: sound.clone(),
    };
    let mut playback = Playback::new(
        media,
        feeds,
        sound.is_some(),
        frames.is_some(),
        tracks.duration,
    );
    if let Err(error) = playback.open_at(start_of(input), Instant::now()) {
        report(PlayerEvent::Opened(Err(error)));
        return;
    }
    if stopped.load(Ordering::Acquire) {
        return;
    }
    report(PlayerEvent::Opened(Ok(OpenedFile { frames, sound })));
    while !stopped.load(Ordering::Acquire) {
        let now = Instant::now();
        if let Some(status) = playback.report(now) {
            report(PlayerEvent::Status(status));
        }
        let wake = playback.step(now);
        if let Some(status) = playback.report(Instant::now()) {
            report(PlayerEvent::Status(status));
        }
        match inbox.recv_deadline(wake) {
            Ok(Order::Act(action)) if !stopped.load(Ordering::Acquire) => {
                playback.act(action, Instant::now())
            }
            Ok(_) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}
