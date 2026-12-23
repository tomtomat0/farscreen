//! The thread of a reader: asks the source for what its users need, and puts it in order.

use std::fs::File;
use std::io::{self, BufReader, Read as _};
use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender, unbounded};

use super::aiff::{self, Aiff};
#[cfg(windows)]
use super::mp4;
use super::shared::{Item, Job, Lane, Shared};
use super::sound::{Timeline, cut};
#[cfg(windows)]
use super::source_reader::{self, Answered, Hints};
use super::{FileInfo, Picture, PictureFormat, Sound, SoundFormat, Track, Wanted};
use crate::error::{CodecError, Result};

/// Files that start later than this are moved to zero. In transport streams all times begin
/// somewhere in the middle.
const LATE_START: Duration = Duration::from_millis(200);

/// When the first picture after a seek is later than this, the source went too far.
const TOO_FAR: Duration = Duration::from_millis(100);

/// How much earlier to seek then. It doubles every time.
const GO_BACK: Duration = Duration::from_secs(3);
const GO_BACK_MOST: Duration = Duration::from_secs(24);

pub(super) enum Message {
    /// Something in `Shared` changed.
    Wake,
    #[cfg(windows)]
    Answered(Answered),
    /// The source with this number dropped everything it was asked for.
    #[cfg(windows)]
    Flushed(u32),
}

/// One way to read a file.
pub(super) trait Source {
    fn duration(&self) -> Option<Duration>;
    /// What comes after this may still begin before `to`.
    fn seek(&mut self, to: Duration) -> Result<()>;
    /// Asks for the next piece. `None`: it comes as a message.
    fn request(&mut self, lane: Lane) -> Result<Option<Answer>>;
    /// `None` for a message that belongs to another source.
    #[cfg(windows)]
    fn answer(&mut self, message: Answered) -> Option<(Lane, Result<Answer>)>;
}

#[derive(Debug)]
pub(super) enum Answer {
    Sound(Sound),
    #[cfg_attr(
        all(target_os = "linux", not(test)),
        expect(dead_code, reason = "AIFF files have no pictures")
    )]
    Picture(Picture),
    /// Ask again.
    #[cfg(windows)]
    Nothing,
    End,
}

/// A source with what is known about its tracks. `None`: the track is read, and its beginning
/// decides.
pub(super) struct OpenSource {
    pub source: Box<dyn Source>,
    pub sound: Option<Track<SoundFormat>>,
    pub picture: Option<Track<PictureFormat>>,
}

pub(super) fn start(path: &Path, wanted: Wanted, shared: Arc<Shared>) -> Result<()> {
    let path = path.to_owned();
    run(shared, move |shared, inbox, outbox| {
        read_file(&path, wanted, shared, &inbox, &outbox)
    })
}

/// Runs `work` on a thread of its own and tells the users when it fails.
pub(super) fn run(
    shared: Arc<Shared>,
    work: impl FnOnce(&Shared, Receiver<Message>, Sender<Message>) -> Result<()> + Send + 'static,
) -> Result<()> {
    let (outbox, inbox) = unbounded();
    let wake = outbox.clone();
    shared.on_change(move || {
        let _ = wake.send(Message::Wake);
    });
    shared.calling();
    let worker = move || {
        let guard = CrashGuard(shared);
        if let Err(err) = work(&guard.0, inbox, outbox) {
            tracing::debug!(%err, "a file could not be read");
            guard.0.fail(err);
        }
    };
    let thread = thread::Builder::new().name("farscreen-file".into());
    match thread.spawn(worker) {
        Ok(_detached) => Ok(()),
        Err(err) => Err(CodecError::Thread(err.to_string())),
    }
}

struct CrashGuard(Arc<Shared>);

impl Drop for CrashGuard {
    fn drop(&mut self) {
        if thread::panicking() {
            self.0.fail(CodecError::Crashed);
        }
    }
}

fn read_file(
    path: &Path,
    wanted: Wanted,
    shared: &Shared,
    inbox: &Receiver<Message>,
    outbox: &Sender<Message>,
) -> Result<()> {
    let unreadable = |err: io::Error| CodecError::File(err.to_string());
    // Also keeps web addresses out, which Media Foundation would fetch.
    let mut file = File::open(path).map_err(unreadable)?;
    let mut begin = [0; 12];
    let has_begin = file.read_exact(&mut begin).is_ok();
    if has_begin && aiff::is_aiff(&begin) {
        let open = OpenSource {
            source: Box::new(Aiff::open(BufReader::new(file))?),
            sound: (!wanted.sound).then_some(Track::Missing),
            picture: Some(Track::Missing),
        };
        return Reading::new(shared, inbox, open).run().map(drop);
    }
    read_other(path, wanted, &begin, file, shared, inbox, outbox)
}

/// ffmpeg plays everything else.
#[cfg(target_os = "linux")]
fn read_other(
    _path: &Path,
    _wanted: Wanted,
    begin: &[u8; 12],
    _file: File,
    _shared: &Shared,
    _inbox: &Receiver<Message>,
    _outbox: &Sender<Message>,
) -> Result<()> {
    let text = format!("not an AIFF file: {:02x?}", &begin[..8]);
    Err(CodecError::Unsupported(text))
}

#[cfg(windows)]
fn read_other(
    path: &Path,
    mut wanted: Wanted,
    begin: &[u8; 12],
    file: File,
    shared: &Shared,
    inbox: &Receiver<Message>,
    outbox: &Sender<Message>,
) -> Result<()> {
    let mut hints = Hints {
        seek_from_start: begin.starts_with(b"fLaC"),
        ..Hints::default()
    };
    if mp4::is_mp4(begin) {
        shared.calling();
        hints.shifts = mp4::shifts(&mut BufReader::new(file));
    }

    let (mut sound, mut picture) = (None, None);
    for number in 0.. {
        let mut open = source_reader::open(path, wanted, hints, number, shared, inbox, outbox)?;
        open.sound = sound.or(open.sound);
        open.picture = picture.or(open.picture);
        match Reading::new(shared, inbox, open).run()? {
            Outcome::Stopped => break,
            // An error ends the whole source, so the other track needs a new one.
            Outcome::Lost(Lane::Sound) => {
                (sound, wanted.sound) = (Some(Track::Unreadable), false);
            }
            Outcome::Lost(Lane::Picture) => {
                (picture, wanted.picture) = (Some(Track::Unreadable), false);
            }
        }
    }
    Ok(())
}

#[derive(Debug, PartialEq)]
pub(super) enum Outcome {
    Stopped,
    /// This track failed before it returned anything.
    Lost(Lane),
}

pub(super) struct Reading<'a> {
    shared: &'a Shared,
    inbox: &'a Receiver<Message>,
    open: OpenSource,
    /// The first piece of each track, until it is known what the file has.
    first: Vec<Item>,
    published: bool,
    /// The time in the source where the file begins.
    origin: Duration,
    timeline: Timeline,
    /// Where the last seek went, until each track got there.
    sound_from: Option<Duration>,
    picture_from: Option<Duration>,
    /// The last picture before that place, which is the one to show there.
    held: Option<Picture>,
    /// Sound after a seek, until it is sure that the source landed where it should.
    waiting: Vec<Item>,
    /// How far before `picture_from` the source was sent.
    back: Duration,
}

impl<'a> Reading<'a> {
    pub fn new(shared: &'a Shared, inbox: &'a Receiver<Message>, open: OpenSource) -> Self {
        Self {
            shared,
            inbox,
            open,
            first: Vec::new(),
            published: false,
            origin: Duration::ZERO,
            timeline: Timeline::default(),
            sound_from: None,
            picture_from: None,
            held: None,
            waiting: Vec::new(),
            back: Duration::ZERO,
        }
    }

    pub fn run(mut self) -> Result<Outcome> {
        let (sound, picture) = (self.open.sound.is_none(), self.open.picture.is_none());
        self.shared.begin(sound, picture);
        self.publish()?;
        loop {
            let (sound, picture) = match self.shared.job() {
                Job::Stop => return Ok(Outcome::Stopped),
                Job::Seek(to) => {
                    self.seek(to)?;
                    continue;
                }
                Job::Read { sound, picture } => (sound, picture),
            };
            let mut at_once = false;
            for (lane, asked) in [(Lane::Sound, sound), (Lane::Picture, picture)] {
                if !asked {
                    continue;
                }
                if let Some(answer) = self.open.source.request(lane).transpose() {
                    at_once = true;
                    if let Some(lost) = self.take(lane, answer)? {
                        return Ok(lost);
                    }
                }
            }
            if at_once {
                continue;
            }
            match self.inbox.recv() {
                #[cfg(windows)]
                Ok(Message::Answered(message)) => {
                    if let Some((lane, answer)) = self.open.source.answer(message)
                        && let Some(lost) = self.take(lane, answer)?
                    {
                        return Ok(lost);
                    }
                }
                Ok(Message::Wake) => {}
                #[cfg(windows)]
                Ok(Message::Flushed(_)) => {}
                Err(_) => return Ok(Outcome::Stopped),
            }
        }
    }

    fn seek(&mut self, to: Duration) -> Result<()> {
        // Past the end a source may fail instead of saying that nothing is left.
        let to = self.open.source.duration().map_or(to, |end| to.min(end));
        self.open.source.seek(to + self.origin)?;
        self.timeline.restart();
        (self.sound_from, self.picture_from) = (Some(to), Some(to));
        (self.held, self.back) = (None, Duration::ZERO);
        self.waiting.clear();
        Ok(())
    }

    /// In transport streams, Media Foundation lands after the key picture that is needed. Seeks
    /// again, further back. False when there is nothing to gain.
    fn go_back(&mut self) -> Result<bool> {
        let Some(from) = self.picture_from else {
            return Ok(false);
        };
        if self.held.is_some() || self.back >= GO_BACK_MOST || self.back >= from {
            return Ok(false);
        }
        self.back = (self.back * 2).max(GO_BACK);
        self.shared.calling();
        let to = from.saturating_sub(self.back) + self.origin;
        self.open.source.seek(to)?;
        self.shared.answered(Lane::Sound);
        self.shared.answered(Lane::Picture);
        self.shared.hold(Lane::Sound, false);
        self.timeline.restart();
        self.sound_from = Some(from);
        self.waiting.clear();
        Ok(true)
    }

    /// Sound waits after a seek, because the source may have to seek again for the pictures.
    fn awaits_pictures(&self) -> bool {
        let pictures = matches!(self.open.picture, Some(Track::Ready(_)));
        pictures && self.picture_from.is_some()
    }

    /// The pictures are where they should be after a seek.
    fn landed(&mut self) {
        self.picture_from = None;
        self.shared.hold(Lane::Sound, false);
        for item in std::mem::take(&mut self.waiting) {
            self.shared.deliver(item);
        }
    }

    fn take(&mut self, lane: Lane, answer: Result<Answer>) -> Result<Option<Outcome>> {
        self.shared.answered(lane);
        let unknown = match lane {
            Lane::Sound => self.open.sound.is_none(),
            Lane::Picture => self.open.picture.is_none(),
        };
        match answer {
            #[cfg(windows)]
            Ok(Answer::Nothing) => return Ok(None),
            Ok(Answer::Sound(sound)) => {
                let sample_rate = sound.sample_rate;
                self.open.sound = Some(Track::Ready(SoundFormat { sample_rate }));
                self.add(Item::Sound(sound))?;
            }
            Ok(Answer::Picture(picture)) => {
                self.open.picture = Some(Track::Ready(picture.format));
                self.add(Item::Picture(picture))?;
            }
            Ok(Answer::End) => {
                match lane {
                    Lane::Sound if unknown => self.open.sound = Some(Track::Unreadable),
                    Lane::Picture if unknown => self.open.picture = Some(Track::Unreadable),
                    _ => {}
                }
                self.add(Item::End(lane))?;
            }
            Err(err) if unknown => {
                tracing::debug!(%err, ?lane, "a track cannot be decoded");
                return Ok(Some(Outcome::Lost(lane)));
            }
            Err(err) => return Err(err),
        }
        self.publish()?;
        Ok(None)
    }

    /// Tells what the file has, once every track has shown it.
    fn publish(&mut self) -> Result<()> {
        let (Some(sound), Some(picture), false) =
            (self.open.sound, self.open.picture, self.published)
        else {
            return Ok(());
        };
        if sound.ready().is_none() && picture.ready().is_none() {
            let text = format!("sound {sound:?}, pictures {picture:?}");
            return Err(CodecError::Unsupported(text));
        }
        self.shared.publish(FileInfo {
            duration: self.open.source.duration(),
            sound,
            picture,
        });
        self.published = true;
        let first = std::mem::take(&mut self.first);
        let begins = first.iter().filter_map(|item| match item {
            Item::Sound(sound) => Some(sound.time),
            Item::Picture(picture) => Some(picture.time),
            Item::End(_) => None,
        });
        let begin = begins.min().unwrap_or_default();
        if begin > LATE_START {
            self.origin = begin;
        }
        first.into_iter().try_for_each(|item| self.add(item))
    }

    fn add(&mut self, item: Item) -> Result<()> {
        if !self.published {
            let lane = match item {
                Item::Sound(_) | Item::End(Lane::Sound) => Lane::Sound,
                Item::Picture(_) | Item::End(Lane::Picture) => Lane::Picture,
            };
            self.shared.hold(lane, true);
            self.first.push(item);
            return Ok(());
        }
        match item {
            Item::Sound(mut sound) => {
                sound.time = sound.time.saturating_sub(self.origin);
                self.sound(sound);
            }
            Item::Picture(mut picture) => {
                picture.time = picture.time.saturating_sub(self.origin);
                self.picture(picture)?;
            }
            Item::End(Lane::Picture) => {
                if self.go_back()? {
                    return Ok(());
                }
                if let Some(last) = self.held.take() {
                    self.shared.deliver(Item::Picture(last));
                }
                self.landed();
                self.shared.deliver(item);
            }
            Item::End(Lane::Sound) if self.awaits_pictures() => {
                self.waiting.push(item);
            }
            Item::End(Lane::Sound) => self.shared.deliver(item),
        }
        Ok(())
    }

    fn sound(&mut self, mut sound: Sound) {
        self.timeline.place(&mut sound);
        let from = self.sound_from.unwrap_or_default();
        if let Some(sound) = cut(sound, from) {
            self.sound_from = None;
            if self.awaits_pictures() {
                // Enough to begin with, and the pictures need not wait for the rest.
                self.waiting.push(Item::Sound(sound));
                self.shared.hold(Lane::Sound, true);
            } else {
                self.shared.deliver(Item::Sound(sound));
            }
        }
    }

    fn picture(&mut self, picture: Picture) -> Result<()> {
        if let Some(from) = self.picture_from {
            if picture.time < from {
                self.held = Some(picture);
                return Ok(());
            }
            if picture.time > from + TOO_FAR && self.go_back()? {
                return Ok(());
            }
            let held = self.held.take().filter(|_| picture.time > from);
            if let Some(held) = held {
                self.shared.deliver(Item::Picture(held));
            }
            self.landed();
        }
        self.shared.deliver(Item::Picture(picture));
        Ok(())
    }
}
