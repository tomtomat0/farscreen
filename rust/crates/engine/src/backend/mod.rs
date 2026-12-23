//! The real backend of the control thread: video, rtc and codec.

pub(crate) mod sound;
pub(crate) mod unit;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use farscreen_codec::{CodecError, Wanted};
use farscreen_core::{
    ANSWER_LIMIT, AudioParams, DecoderFactory, EngineInput, FileInput, MediaPacket, PipelineChange,
    PipelineOutput, PipelineSpec, VideoParams, VideoWriter,
};
use farscreen_model::{ErrorCode, FarscreenError, PortalSource, SessionStats};
use farscreen_rtc::audio::{LocalMute, PcmSource, SoundSource, SystemAudio};
use farscreen_rtc::rtc::{MediaKinds, RtcEvent, RtcOptions, RtcPeer};
use farscreen_rtc::sound::SoundTrack;
use farscreen_rtc::{AudioError, RtcError};
use farscreen_video::{PipelineSource, VideoEngine, VideoError};
use parking_lot::Mutex;
use tokio::sync::mpsc;

use crate::EngineOptions;
use crate::control::{Backend, Command, Id, Note, Notes, Post};
use crate::convert::{self, EncoderSpec};
use crate::player::{OpenedFile, Player, PlayerEvent};
use sound::{PcmOut, SoundPart};
use unit::{Target, TargetOut, Unit, UnitId};

/// A pipeline that does not deliver within this time has failed. Below the 62 s that sessions
/// wait, so that this message wins.
pub(crate) const START_LIMIT: Duration = Duration::from_secs(30);

/// How long a start may take altogether. Where the desktop asks what to share, the user gets time
/// to answer first, and sessions wait as much longer.
pub(crate) fn start_limit(input: &EngineInput) -> Duration {
    START_LIMIT
        + if asks(input) {
            ANSWER_LIMIT
        } else {
            Duration::ZERO
        }
}

/// Whether the desktop's own dialog picks what this shows.
fn asks(input: &EngineInput) -> bool {
    matches!(input, EngineInput::Desktop { source_id, .. } if PortalSource::of(source_id).is_some())
}

/// How often statistics are sent.
const STATS_EVERY: Duration = Duration::from_secs(2);
/// Part of the estimated bandwidth that a WebRTC picture may take.
const BANDWIDTH_SHARE: f64 = 0.9;
const MIN_RTC_KBPS: u32 = 300;

/// What failed while opening a part.
#[derive(Debug, thiserror::Error)]
pub(crate) enum OpenError {
    #[error(transparent)]
    Video(#[from] VideoError),
    #[error(transparent)]
    Rtc(#[from] RtcError),
    #[error(transparent)]
    Audio(#[from] AudioError),
    #[error(transparent)]
    Codec(#[from] CodecError),
    #[error("{}", .0.message)]
    Farscreen(FarscreenError),
}

impl From<OpenError> for FarscreenError {
    fn from(error: OpenError) -> Self {
        match error {
            OpenError::Video(error) => convert::video_error(error),
            OpenError::Rtc(error) => convert::rtc_error(error),
            OpenError::Audio(error) => convert::audio_error(error),
            OpenError::Codec(error) => convert::codec_error(error),
            OpenError::Farscreen(error) => error,
        }
    }
}

/// `Packets` outputs that may share a unit: same screen or window, same encoder settings.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ShareKey {
    source: String,
    encoder: EncoderSpec,
}

enum Out {
    Rtc {
        peer: RtcPeer,
        media: MediaKinds,
        video_kbps: u32,
    },
    Packets {
        to: mpsc::Sender<MediaPacket>,
        dropped_sound: Arc<AtomicU64>,
    },
    Pcm(Arc<PcmOut>),
    Mirror {
        /// Shared with the unit of the moment; it outlives a unit that ends when the input
        /// changes, because a writer can be taken only once (3.2, rule 6).
        video: unit::MirrorWriter,
        sound: Option<Arc<PcmOut>>,
    },
}

impl Out {
    /// The writer of sound blocks, if this output has one.
    fn pcm(&self) -> Option<&Arc<PcmOut>> {
        match self {
            Self::Pcm(out) => Some(out),
            Self::Mirror { sound, .. } => sound.as_ref(),
            _ => None,
        }
    }
}

struct FileState {
    player: Player,
    generation: u64,
    opened: Option<OpenedFile>,
}

struct Runner {
    notes: Notes,
    input: EngineInput,
    video: Option<VideoParams>,
    audio: Option<AudioParams>,
    out: Out,
    key_frame_every: Duration,
    file: Option<FileState>,
    unit: Option<UnitId>,
    sound: Option<SoundPart>,
    /// Sound was wanted and runs.
    sound_ok: bool,
    paused: bool,
    running: bool,
    told: Option<(u32, u32, bool)>,
    /// The limit for the start counts from here.
    opened_at: Instant,
    /// Since when the desktop waits for the user to choose.
    asking: Option<Instant>,
    /// What was shown before that, for a user who does not choose anything else after all.
    #[cfg(target_os = "linux")]
    before: Option<PortalSource>,
    /// That is what is shown again, although `input` still names the other choice.
    #[cfg(target_os = "linux")]
    back: Option<PortalSource>,
    stats: (Instant, farscreen_video::Stats),
}

impl Runner {
    fn shows(&self, source: &str) -> bool {
        matches!(&self.input, EngineInput::Desktop { source_id, .. } if source_id == source)
    }

    /// The desktop may be about to ask for something else than what is shown now.
    #[cfg(target_os = "linux")]
    fn remember(&mut self) {
        let shown = match &self.input {
            EngineInput::Desktop { source_id, .. } => PortalSource::of(source_id),
            _ => None,
        };
        self.before = (self.back.take().or(shown))
            .filter(|_| self.running)
            // What is new now is what was chosen last then.
            .map(|shown| match shown {
                PortalSource::New => PortalSource::Chosen,
                other => other,
            });
    }

    fn wants_video(&self) -> bool {
        self.video.is_some()
            && !matches!(self.out, Out::Pcm(_))
            && match &self.input {
                EngineInput::Desktop { .. } => true,
                EngineInput::Audio => false,
                EngineInput::File(file) => file.has_video,
            }
    }

    fn wants_sound(&self) -> bool {
        let input = match &self.input {
            EngineInput::Desktop { audio, .. } => *audio,
            EngineInput::Audio | EngineInput::File(_) => true,
        };
        input
            && match &self.out {
                Out::Pcm(_) => true,
                Out::Mirror { sound, .. } => sound.is_some() && self.audio.is_some(),
                Out::Rtc { .. } | Out::Packets { .. } => self.audio.is_some(),
            }
    }

    fn uses_system_sound(&self) -> bool {
        self.sound.is_some() && !matches!(self.input, EngineInput::File(_))
    }

    /// What to decode of a file.
    fn wanted(&self, input: &FileInput) -> Wanted {
        Wanted {
            sound: self.wants_sound(),
            picture: self.video.is_some() && input.has_video && !matches!(self.out, Out::Pcm(_)),
        }
    }

    fn encoder(&self) -> Option<EncoderSpec> {
        let video = self.video.as_ref()?;
        let shape = match &self.out {
            Out::Rtc { .. } => PipelineOutput::Rtc,
            Out::Packets { to, .. } => PipelineOutput::Packets {
                to: to.clone(),
                key_frame_every: self.key_frame_every,
            },
            Out::Mirror { .. } => PipelineOutput::Mirror {
                video: Box::new(Nowhere),
                sound: None,
                key_frame_every: self.key_frame_every,
            },
            Out::Pcm(_) => return None,
        };
        EncoderSpec::of(&shape, video)
    }
}

/// Stands in for a writer where only the kind of output matters.
struct Nowhere;

impl VideoWriter for Nowhere {
    fn write(&mut self, _: farscreen_core::EncodedPicture) {}
}

pub(crate) struct RealBackend {
    post: Post<Self>,
    options: Arc<EngineOptions>,
    /// media's ffmpeg decoder, for files that codec cannot decode.
    decoder: Option<DecoderFactory>,
    video: VideoEngine,
    system: Option<Arc<SystemAudio>>,
    runners: HashMap<Id, Runner>,
    units: HashMap<UnitId, Unit>,
    next_unit: UnitId,
    next_generation: u64,
}

impl RealBackend {
    pub(crate) fn new(
        post: Post<Self>,
        options: Arc<EngineOptions>,
        decoder: Option<DecoderFactory>,
    ) -> Self {
        Self {
            post,
            options,
            decoder,
            video: VideoEngine::new(),
            system: None,
            runners: HashMap::new(),
            units: HashMap::new(),
            next_unit: 1,
            next_generation: 1,
        }
    }

    /// Video pipelines that run now, with the pipelines each one feeds. For tests.
    #[cfg(test)]
    pub(crate) fn units(&self) -> Vec<(UnitId, Vec<Id>, farscreen_video::Stats, bool)> {
        let mut list: Vec<_> = (self.units.iter())
            .map(|(id, unit)| {
                (
                    *id,
                    unit.members.clone(),
                    unit.pipeline.stats(),
                    unit.paused,
                )
            })
            .collect();
        list.sort_by_key(|(id, ..)| *id);
        list
    }

    fn system(&mut self) -> Result<Arc<SystemAudio>, OpenError> {
        if let Some(system) = &self.system {
            return Ok(system.clone());
        }
        let mute = self.options.mute_marker.clone().map(LocalMute::new);
        let system = Arc::new(SystemAudio::new(SoundSource::Programs, mute)?);
        self.system = Some(system.clone());
        Ok(system)
    }

    fn open_runner(&mut self, id: Id, spec: PipelineSpec, notes: Notes) -> Result<(), OpenError> {
        let PipelineSpec {
            input,
            video,
            audio,
            output,
        } = spec;
        if let EngineInput::Desktop { source_id, .. } = &input
            && farscreen_video::sources::resolve(source_id).is_none()
        {
            return Err(OpenError::Farscreen(convert::not_there(source_id)));
        }
        let (out, key_frame_every) = match output {
            PipelineOutput::Rtc => {
                let media = MediaKinds {
                    video: video.is_some() && !matches!(input, EngineInput::Audio),
                    audio: audio.is_some(),
                };
                let video_kbps = video.map_or(0, |v| v.bitrate_kbps);
                let options = RtcOptions {
                    media,
                    video_kbps: video_kbps.max(MIN_RTC_KBPS),
                    audio_kbps: audio.map_or(128, |a| a.bitrate_kbps),
                    network: self.options.rtc_network,
                    ports: self.options.rtc_ports.clone(),
                    ..RtcOptions::default()
                };
                let peer = RtcPeer::start(options, self.rtc_events(id, notes.clone()))?;
                let out = Out::Rtc {
                    peer,
                    media,
                    video_kbps,
                };
                (out, Duration::ZERO)
            }
            PipelineOutput::Packets {
                to,
                key_frame_every,
            } => {
                let out = Out::Packets {
                    to,
                    dropped_sound: Arc::default(),
                };
                (out, key_frame_every)
            }
            PipelineOutput::Pcm(target) => {
                let out = PcmOut::new(target.writer, target.sample_rate, target.block_frames);
                (Out::Pcm(Arc::new(out)), Duration::ZERO)
            }
            PipelineOutput::Mirror {
                video: writer,
                sound,
                key_frame_every,
            } => {
                if video.is_none() {
                    let text = "Screen mirroring needs a picture.";
                    return Err(OpenError::Farscreen(convert::internal(text)));
                }
                let sound = sound.map(|target| {
                    let out = PcmOut::new(target.writer, target.sample_rate, target.block_frames);
                    Arc::new(out)
                });
                let out = Out::Mirror {
                    video: Arc::new(Mutex::new(writer)),
                    sound,
                };
                (out, key_frame_every)
            }
        };
        let now = Instant::now();
        let mut runner = Runner {
            notes,
            input: input.clone(),
            video,
            audio,
            out,
            key_frame_every,
            file: None,
            unit: None,
            sound: None,
            sound_ok: false,
            paused: false,
            running: false,
            told: None,
            opened_at: now,
            asking: None,
            #[cfg(target_os = "linux")]
            before: None,
            #[cfg(target_os = "linux")]
            back: None,
            stats: (now, farscreen_video::Stats::default()),
        };
        if let EngineInput::File(file) = &input {
            let wanted = runner.wanted(file);
            runner.file = Some(self.play(id, file.clone(), wanted)?);
        }
        self.runners.insert(id, runner);
        self.build(id)
    }

    fn rtc_events(&self, id: Id, notes: Notes) -> impl FnMut(RtcEvent) + Send + 'static {
        let post = self.post.clone();
        move |event| match event {
            RtcEvent::Signal(signal) => notes.send(Note::Signal(convert::from_peer(signal))),
            RtcEvent::State(state) => notes.send(Note::Link(convert::link(state))),
            RtcEvent::KeyFrame(_) => post.job(move |backend| backend.key_frame(id)),
            RtcEvent::Backlog(held) => post.job(move |backend| backend.held(id, held)),
            RtcEvent::Bandwidth { kbps } => post.job(move |backend| backend.bandwidth(id, kbps)),
            RtcEvent::Stats(_) => {}
        }
    }

    /// Opens a file on a player thread of its own; its parts follow when it is open.
    fn play(&mut self, id: Id, input: FileInput, wanted: Wanted) -> Result<FileState, OpenError> {
        if input.ffmpeg.is_some() && self.decoder.is_none() {
            // app did not hand over media's decoder (5.2).
            let text = "This file needs ffmpeg, which this version cannot use for playing yet.";
            let error = FarscreenError::new(ErrorCode::Unsupported, text);
            return Err(OpenError::Farscreen(error));
        }
        if !wanted.sound && !wanted.picture {
            let text = "There is nothing in this file to send.";
            return Err(OpenError::Farscreen(convert::internal(text)));
        }
        let generation = self.next_generation;
        self.next_generation += 1;
        let post = self.post.clone();
        let decoder = self.decoder.clone();
        let player = Player::start(input, wanted, decoder, move |event| {
            post.job(move |backend| backend.file_event(id, generation, event));
        })
        .map_err(OpenError::Farscreen)?;
        Ok(FileState {
            player,
            generation,
            opened: None,
        })
    }

    /// Makes the parts that are wanted and missing, then tells whether the pipeline runs.
    fn build(&mut self, id: Id) -> Result<(), OpenError> {
        let Some(runner) = self.runners.get(&id) else {
            return Ok(());
        };
        if runner
            .file
            .as_ref()
            .is_some_and(|file| file.opened.is_none())
        {
            return Ok(());
        }
        if runner.wants_video() && runner.unit.is_none() {
            let source = match &runner.input {
                EngineInput::Desktop { source_id, .. } => {
                    let target = farscreen_video::sources::resolve(source_id)
                        .ok_or_else(|| OpenError::Farscreen(convert::not_there(source_id)))?;
                    Some(PipelineSource::Capture(target))
                }
                EngineInput::File(_) => (runner.file.as_ref())
                    .and_then(|file| file.opened.as_ref()?.frames.clone())
                    .map(PipelineSource::Frames),
                EngineInput::Audio => None,
            };
            if let Some(source) = source {
                self.attach(id, source)?;
            }
        }
        let missing = (self.runners.get(&id)).is_some_and(|r| r.wants_sound() && r.sound.is_none());
        if missing {
            let part = self.start_sound(id);
            let Some(runner) = self.runners.get_mut(&id) else {
                return Ok(());
            };
            match part {
                Ok(part) => runner.sound = part,
                Err(err) if !runner.wants_video() => return Err(err),
                Err(err) => {
                    tracing::warn!(%err, "a pipeline goes on without sound");
                    runner.sound = None;
                }
            }
            if let Some(part) = &runner.sound {
                part.set_paused(runner.paused);
            }
            runner.sound_ok = runner.sound.is_some();
        }
        self.add_rtc_media(id);
        self.announce(id);
        Ok(())
    }

    /// Gives the pipeline its picture: a unit of its own, or a share of an equal one.
    fn attach(&mut self, id: Id, source: PipelineSource) -> Result<(), OpenError> {
        let Some(runner) = self.runners.get_mut(&id) else {
            return Ok(());
        };
        let Some(encoder) = runner.encoder() else {
            return Ok(());
        };
        let share = match (&runner.out, &runner.input) {
            (Out::Packets { .. }, EngineInput::Desktop { source_id, .. }) => Some(ShareKey {
                source: source_id.clone(),
                encoder,
            }),
            _ => None,
        };
        let out = match &mut runner.out {
            Out::Rtc { peer, .. } => TargetOut::Rtc(peer.media()),
            Out::Packets { to, .. } => TargetOut::Packets(to.clone()),
            Out::Mirror { video, .. } => TargetOut::Mirror(video.clone()),
            Out::Pcm(_) => return Ok(()),
        };
        let paused = runner.paused;
        let target = Target::new(id, out);
        target.paused.store(paused, Ordering::Relaxed);
        if let Some(key) = &share {
            let equal = (self.units.iter_mut()).find(|(_, unit)| unit.share.as_ref() == Some(key));
            if let Some((unit_id, unit)) = equal {
                unit.add(target);
                unit.follow_pauses();
                unit.pipeline.request_key_frame();
                runner.unit = Some(*unit_id);
                return Ok(());
            }
        }
        let unit_id = self.next_unit;
        self.next_unit += 1;
        let targets: unit::Targets = Arc::new(Mutex::new(Arc::new(vec![target])));
        let sink = unit::sink(unit_id, targets.clone(), self.post.clone());
        let pipeline = self.video.start(encoder.spec(Some(source)), sink)?;
        let mut unit = Unit {
            pipeline,
            targets,
            members: vec![id],
            share,
            size: None,
            delivered: false,
            paused: false,
        };
        unit.follow_pauses();
        self.units.insert(unit_id, unit);
        runner.unit = Some(unit_id);
        Ok(())
    }

    /// Takes the pipeline out of its unit, and ends the unit when nobody else uses it.
    fn detach(&mut self, id: Id) {
        let Some(unit_id) = self.runners.get_mut(&id).and_then(|r| r.unit.take()) else {
            return;
        };
        let Some(unit) = self.units.get_mut(&unit_id) else {
            return;
        };
        unit.remove(id);
        if unit.members.is_empty() {
            // Waits for video's thread, here on the control thread.
            self.units.remove(&unit_id);
        } else {
            unit.follow_pauses();
        }
    }

    fn start_sound(&mut self, id: Id) -> Result<Option<SoundPart>, OpenError> {
        let Some(runner) = self.runners.get(&id) else {
            return Ok(None);
        };
        let file = matches!(runner.input, EngineInput::File(_));
        let feed = (runner.file.as_ref()).and_then(|file| file.opened.as_ref()?.sound.clone());
        let system = if file { None } else { Some(self.system()?) };
        let Some(runner) = self.runners.get(&id) else {
            return Ok(None);
        };
        let source: &dyn PcmSource = match (&system, &feed) {
            (Some(system), _) => &**system,
            (None, Some(feed)) => &**feed,
            // A file without sound.
            (None, None) => return Ok(None),
        };
        let mute = !file && runner.audio.is_some_and(|a| a.mute_local);
        let kbps = runner.audio.map_or(128, |a| a.bitrate_kbps);
        let part = match &runner.out {
            Out::Rtc { peer, .. } => {
                SoundPart::Track(SoundTrack::start(source, peer.media(), kbps, mute)?)
            }
            Out::Packets { to, dropped_sound } => {
                let dropped = dropped_sound.clone();
                SoundPart::Blocks(sound::aac(source, to.clone(), kbps, mute, dropped)?)
            }
            Out::Pcm(out) => SoundPart::Blocks(out.subscribe(source, mute)?),
            Out::Mirror { sound, .. } => match sound {
                Some(out) => SoundPart::Blocks(out.subscribe(source, mute)?),
                None => return Ok(None),
            },
        };
        Ok(Some(part))
    }

    /// Sends `Running` once every part delivers, and again when its size or sound changed.
    fn announce(&mut self, id: Id) {
        let Some(runner) = self.runners.get_mut(&id) else {
            return;
        };
        if runner
            .file
            .as_ref()
            .is_some_and(|file| file.opened.is_none())
        {
            return;
        }
        let unit = runner.unit.and_then(|unit| self.units.get(&unit));
        if runner.wants_video() && unit.is_none_or(|unit| !unit.delivered) {
            return;
        }
        let (width, height) = unit.and_then(|unit| unit.size).unwrap_or((0, 0));
        let now = (width, height, runner.sound_ok);
        if runner.told != Some(now) {
            runner.told = Some(now);
            runner.running = true;
            runner.notes.send(Note::Running {
                width,
                height,
                sound: runner.sound_ok,
            });
        }
    }

    fn fail(&mut self, id: Id, error: FarscreenError) {
        let Some(runner) = self.runners.get(&id) else {
            return;
        };
        let notes = runner.notes.clone();
        tracing::warn!("a pipeline failed: {}", error.message);
        // The connection says that it is closed. A session that hears this before the reason takes it
        // for a lost receiver and starts again, which would share anew what the user has just
        // stopped in the desktop.
        if cfg!(target_os = "linux") {
            notes.send(Note::Stopped(Some(error)));
            self.close(id);
        } else {
            self.close(id);
            notes.send(Note::Stopped(Some(error)));
        }
    }

    fn update(&mut self, id: Id, change: PipelineChange) -> Result<(), OpenError> {
        let PipelineChange {
            input,
            video,
            audio,
        } = change;
        let Some(runner) = self.runners.get_mut(&id) else {
            return Ok(());
        };
        let shared = (runner.unit)
            .and_then(|unit| self.units.get(&unit))
            .is_some_and(|unit| unit.share.is_some());
        let mut regroup = false;
        let mut drop_sound = false;
        let mut new_source = None;
        let had_system = runner.uses_system_sound();
        if let Some(audio) = audio {
            let mute = |a: Option<AudioParams>| a.is_some_and(|a| a.mute_local);
            let kbps = |a: Option<AudioParams>| a.map(|a| a.bitrate_kbps);
            if audio.is_some() != runner.audio.is_some() || mute(audio) != mute(runner.audio) {
                drop_sound = true;
            } else if kbps(audio) != kbps(runner.audio) {
                match &runner.sound {
                    Some(SoundPart::Track(track)) => track.set_bitrate(kbps(audio).unwrap_or(128)),
                    // AAC takes its bitrate when it is made.
                    _ => drop_sound = matches!(runner.out, Out::Packets { .. }),
                }
            }
            runner.audio = audio;
        }
        if let Some(video) = video
            && video != runner.video
        {
            runner.video = video;
            match (video, runner.unit.and_then(|unit| self.units.get(&unit))) {
                (Some(params), Some(unit)) if !shared => {
                    if let Some(encoder) = runner.encoder() {
                        unit.pipeline.configure(encoder.video);
                    }
                    if let Out::Rtc { video_kbps, .. } = &mut runner.out {
                        *video_kbps = params.bitrate_kbps;
                    }
                }
                _ => regroup = true,
            }
        }
        if let Some(input) = input
            && input != runner.input
        {
            match &input {
                EngineInput::Desktop { source_id, .. } => {
                    // Going on with the old source would show what the user switched away from.
                    let target = farscreen_video::sources::resolve(source_id)
                        .ok_or_else(|| OpenError::Farscreen(convert::not_there(source_id)))?;
                    new_source = Some(PipelineSource::Capture(target));
                    regroup |= shared;
                }
                EngineInput::Audio => regroup = true,
                EngineInput::File(_) => {
                    regroup |= shared;
                    drop_sound = true;
                }
            }
            #[cfg(target_os = "linux")]
            runner.remember();
            runner.input = input;
            // A player of the file before stops here.
            runner.file = None;
            drop_sound |= !had_system;
        }
        let start_file = match &runner.input {
            EngineInput::File(file) if runner.file.is_none() => {
                Some((file.clone(), runner.wanted(file)))
            }
            _ => None,
        };
        if drop_sound || !runner.wants_sound() {
            if runner.sound.take().is_some()
                && let Some(out) = runner.out.pcm()
            {
                out.flush_next();
            }
            runner.sound_ok = false;
        }
        let unit = runner.unit.and_then(|unit| self.units.get(&unit));
        if let (Some(source), Some(unit), false) = (new_source, unit, regroup) {
            unit.pipeline.set_source(Some(source));
        }
        if regroup || !runner.wants_video() {
            self.detach(id);
        }
        if let Some((file, wanted)) = start_file {
            let state = self.play(id, file, wanted)?;
            if let Some(runner) = self.runners.get_mut(&id) {
                runner.file = Some(state);
            }
        }
        self.build(id)
    }

    /// Lets a running connection carry what the pipeline now wants. Nothing is taken away.
    fn add_rtc_media(&mut self, id: Id) {
        let Some(runner) = self.runners.get_mut(&id) else {
            return;
        };
        let wants = MediaKinds {
            video: runner.wants_video(),
            audio: runner.wants_sound(),
        };
        if let Out::Rtc { peer, media, .. } = &mut runner.out {
            let next = MediaKinds {
                video: media.video || wants.video,
                audio: media.audio || wants.audio,
            };
            if next != *media {
                *media = next;
                peer.add_media(next);
            }
        }
    }

    fn set_paused(&mut self, id: Id, paused: bool) {
        let Some(runner) = self.runners.get_mut(&id) else {
            return;
        };
        if runner.paused == paused {
            return;
        }
        runner.paused = paused;
        if let Some(part) = &runner.sound {
            part.set_paused(paused);
        }
        if paused && let Some(out) = runner.out.pcm() {
            out.flush_next();
        }
        let Some(unit) = runner.unit.and_then(|unit| self.units.get_mut(&unit)) else {
            return;
        };
        if let Some(target) = unit.target(id) {
            target.paused.store(paused, Ordering::Relaxed);
            if !paused && unit.share.is_some() {
                target.need_key.store(true, Ordering::Relaxed);
                unit.pipeline.request_key_frame();
            }
        }
        unit.follow_pauses();
    }

    /// The user chose "something new" once more: the desktop asks again, now for the pipelines that
    /// show it, else for the next one.
    #[cfg(target_os = "linux")]
    pub(crate) fn ask_again(&mut self) {
        farscreen_video::portal::ask_again();
        let new = PortalSource::New.id();
        let Some(target) = farscreen_video::sources::resolve(new) else {
            return;
        };
        for runner in self.runners.values_mut().filter(|r| r.shows(new)) {
            runner.remember();
        }
        let shows = |id: &Id| self.runners.get(id).is_some_and(|r| r.shows(new));
        for unit in self.units.values() {
            if unit.members.iter().any(shows) {
                let source = PipelineSource::Capture(target);
                unit.pipeline.set_source(Some(source));
            }
        }
    }

    /// Sessions call a source by the name under which the user chose it, but after a failure they
    /// take up "something new" as what was chosen last.
    fn shown_as<'a>(&self, source: &'a str) -> &'a str {
        let new = PortalSource::of(source) == Some(PortalSource::New);
        #[cfg(target_os = "linux")]
        if let Some(back) = (self.runners.values().filter(|r| r.shows(source))).find_map(|r| r.back)
        {
            return back.id();
        }
        if new && !self.runners.values().any(|r| r.shows(source)) {
            return PortalSource::Chosen.id();
        }
        source
    }

    fn unit_of(&self, id: Id) -> Option<&Unit> {
        self.units.get(&self.runners.get(&id)?.unit?)
    }

    pub(crate) fn key_frame(&mut self, id: Id) {
        if let Some(unit) = self.unit_of(id) {
            unit.pipeline.request_key_frame();
        }
    }

    pub(crate) fn held(&mut self, id: Id, held: bool) {
        if let Some(unit) = self.unit_of(id) {
            unit.pipeline.set_held(held);
        }
    }

    /// Follows the estimate of rtc with the bitrate of the picture.
    pub(crate) fn bandwidth(&mut self, id: Id, kbps: u32) {
        let Some(runner) = self.runners.get_mut(&id) else {
            return;
        };
        let (Some(params), Some(unit)) = (runner.video, runner.unit) else {
            return;
        };
        let encoder = runner.encoder();
        let audio = runner.audio.map_or(0, |a| a.bitrate_kbps);
        let Out::Rtc {
            peer, video_kbps, ..
        } = &mut runner.out
        else {
            return;
        };
        let max = params.bitrate_kbps.max(MIN_RTC_KBPS);
        let fits = (f64::from(kbps) * BANDWIDTH_SHARE) as u32;
        let target = fits.saturating_sub(audio).clamp(MIN_RTC_KBPS, max);
        let current = (*video_kbps).max(1);
        if target.abs_diff(current) * 10 < current {
            return;
        }
        *video_kbps = target;
        peer.set_rates(target, audio);
        if let (Some(unit), Some(mut encoder)) = (self.units.get(&unit), encoder) {
            encoder.video.bitrate_kbps = target;
            unit.pipeline.configure(encoder.video);
        }
    }

    pub(crate) fn unit_started(&mut self, unit_id: UnitId, width: u32, height: u32) {
        let Some(unit) = self.units.get_mut(&unit_id) else {
            return;
        };
        unit.size = Some((width, height));
        for id in unit.members.clone() {
            self.announce(id);
        }
    }

    pub(crate) fn unit_delivered(&mut self, unit_id: UnitId) {
        let Some(unit) = self.units.get_mut(&unit_id) else {
            return;
        };
        unit.delivered = true;
        for id in unit.members.clone() {
            self.announce(id);
        }
    }

    pub(crate) fn unit_ended(&mut self, unit_id: UnitId, error: Option<FarscreenError>) {
        let Some(unit) = self.units.get(&unit_id) else {
            return;
        };
        let refused = unit.pipeline.capture_failure();
        let members = unit.members.clone();
        #[cfg(target_os = "linux")]
        if matches!(refused, Some(farscreen_video::VideoError::Refused)) && self.go_back(unit_id) {
            return;
        }
        if let Some(err) = &refused {
            tracing::warn!(%err, "the system refused the capture");
        }
        for id in members {
            let copy = match &error {
                Some(error) => FarscreenError::new(error.code, error.message.clone()),
                None => self.source_closed(id, refused.as_ref()),
            };
            self.fail(id, copy);
        }
    }

    /// Nobody chose anything else, so the pipeline shows again what it did before. For that the
    /// desktop does not ask. False for one that only started.
    #[cfg(target_os = "linux")]
    fn go_back(&mut self, unit_id: UnitId) -> bool {
        let Some(unit) = self.units.get(&unit_id) else {
            return false;
        };
        let mut before = None;
        for id in &unit.members {
            if let Some(runner) = self.runners.get_mut(id) {
                before = runner.before.take().or(before);
                runner.back = before;
                runner.asking = None;
            }
        }
        let Some(target) = before.and_then(|b| farscreen_video::sources::resolve(b.id())) else {
            return false;
        };
        tracing::info!("nothing else was chosen: the pipeline shows what it did before");
        let source = PipelineSource::Capture(target);
        unit.pipeline.set_source(Some(source));
        true
    }

    fn source_closed(
        &self,
        id: Id,
        refused: Option<&farscreen_video::VideoError>,
    ) -> FarscreenError {
        #[cfg(target_os = "linux")]
        if self.runners.get(&id).is_some_and(|r| asks(&r.input)) {
            return convert::share_ended(refused);
        }
        let listed = match self.runners.get(&id).map(|runner| &runner.input) {
            Some(EngineInput::Desktop { source_id, .. }) => {
                farscreen_video::sources::resolve(source_id).is_some()
            }
            _ => false,
        };
        convert::source_closed(refused, listed)
    }

    pub(crate) fn file_event(&mut self, id: Id, generation: u64, event: PlayerEvent) {
        let Some(runner) = self.runners.get_mut(&id) else {
            return;
        };
        let Some(file) = runner.file.as_mut().filter(|f| f.generation == generation) else {
            return;
        };
        match event {
            PlayerEvent::Status(status) => runner.notes.send(Note::Player(status)),
            PlayerEvent::Opened(Err(error)) => self.fail(id, error),
            PlayerEvent::Opened(Ok(opened)) => {
                let frames = opened.frames.clone();
                file.opened = Some(opened);
                // A unit that showed the file before takes the new one without a break.
                let unit = runner.unit.and_then(|unit| self.units.get(&unit));
                if let (Some(frames), Some(unit)) = (frames, unit) {
                    unit.pipeline
                        .set_source(Some(PipelineSource::Frames(frames)));
                }
                if let Err(err) = self.build(id) {
                    self.fail(id, err.into());
                }
            }
        }
    }

    fn stats(&mut self, id: Id, now: Instant) {
        let Some(runner) = self.runners.get_mut(&id) else {
            return;
        };
        if !runner.running || now < runner.stats.0 + STATS_EVERY {
            return;
        }
        let unit = runner.unit.and_then(|unit| self.units.get(&unit));
        let size = unit.and_then(|unit| unit.size);
        let mut stats = SessionStats {
            width: size.map(|s| s.0),
            height: size.map(|s| s.1),
            ..SessionStats::default()
        };
        if let Out::Rtc { peer, .. } = &runner.out {
            if let Some(rtc) = peer.stats() {
                stats.fps = Some(f64::from(rtc.fps));
                stats.bitrate_kbps = Some(f64::from(rtc.bitrate_kbps));
                stats.rtt_ms = rtc.rtt_ms.map(f64::from);
            }
            runner.stats.0 = now;
        } else if let Some(unit) = unit {
            let (then, last) = runner.stats;
            let counters = unit.pipeline.stats();
            let seconds = now.duration_since(then).as_secs_f64().max(0.001);
            // The first report after joining counts from zero; leave it out.
            if last.frames > 0 && counters.frames >= last.frames {
                stats.fps = Some((counters.frames - last.frames) as f64 / seconds);
                let bytes = counters.bytes.saturating_sub(last.bytes);
                stats.bitrate_kbps = Some(bytes as f64 * 8.0 / 1000.0 / seconds);
            }
            runner.stats = (now, counters);
        } else {
            runner.stats.0 = now;
        }
        runner.notes.send(Note::Stats(stats));
    }
}

impl Backend for RealBackend {
    fn open(&mut self, id: Id, spec: PipelineSpec, notes: Notes) {
        let reply = notes.clone();
        if let Err(err) = self.open_runner(id, spec, notes) {
            self.close(id);
            reply.send(Note::Stopped(Some(err.into())));
        }
    }

    fn command(&mut self, id: Id, command: Command) {
        match command {
            Command::Update(change) => {
                if let Err(err) = self.update(id, change) {
                    self.fail(id, err.into());
                }
            }
            Command::Paused(paused) => self.set_paused(id, paused),
            Command::KeyFrame => self.key_frame(id),
            Command::Signal(signal, _slot) => {
                if let Some(Out::Rtc { peer, .. }) = self.runners.get(&id).map(|r| &r.out) {
                    peer.signal(convert::to_peer(signal));
                }
            }
            Command::Player(action) => {
                if let Some(file) = self.runners.get(&id).and_then(|r| r.file.as_ref()) {
                    file.player.act(action);
                }
            }
        }
    }

    fn close(&mut self, id: Id) -> Option<Notes> {
        // Sound first: it writes into the connection and the writers.
        let sound = self
            .runners
            .get_mut(&id)
            .and_then(|runner| runner.sound.take());
        drop(sound);
        self.detach(id);
        let runner = self.runners.remove(&id)?;
        let notes = runner.notes.clone();
        drop(runner);
        if !self.runners.values().any(Runner::uses_system_sound) {
            self.system = None;
        }
        Some(notes)
    }

    fn ids(&self) -> Vec<Id> {
        self.runners.keys().copied().collect()
    }

    fn suspend(&mut self, wait: Duration) {
        let deadline = Instant::now() + wait;
        for unit in self.units.values() {
            unit.pipeline
                .suspend(deadline.saturating_duration_since(Instant::now()));
        }
    }

    fn release(&mut self, wait: Duration) {
        if !self.video.release_idle(wait) {
            tracing::warn!("the encoders did not close in time for standby");
        }
        if self.runners.is_empty() {
            self.system = None;
        }
    }

    fn tick(&mut self, now: Instant) {
        for id in self.ids() {
            let asking = self
                .unit_of(id)
                .is_some_and(|unit| unit.pipeline.is_asking());
            let Some(runner) = self.runners.get_mut(&id) else {
                continue;
            };
            match runner.asking {
                None if asking => runner.asking = Some(now),
                Some(_) if !asking => {
                    runner.asking = None;
                    runner.opened_at = now;
                }
                _ => {}
            }
            let unanswered =
                (runner.asking).is_some_and(|since| now.duration_since(since) > ANSWER_LIMIT);
            let late =
                !asking && !runner.running && now.duration_since(runner.opened_at) > START_LIMIT;
            #[cfg(target_os = "linux")]
            let unit_id = runner.unit;
            #[cfg(target_os = "linux")]
            if unanswered && unit_id.is_some_and(|unit| self.go_back(unit)) {
                continue;
            }
            if unanswered {
                self.fail(id, convert::unanswered());
            } else if late {
                self.fail(id, crate::control::start_timed_out());
            } else {
                self.stats(id, now);
            }
        }
    }

    fn snapshot(
        &mut self,
        source: &str,
        max_width: u32,
        known: Option<u64>,
    ) -> Option<(Bytes, u64)> {
        let source = self.shown_as(source);
        let target = farscreen_video::sources::resolve(source)?;
        match self.video.snapshot(target, max_width, known) {
            Ok(shot) => shot.map(|shot| (shot.jpeg, shot.picture)),
            Err(err) => {
                tracing::debug!(%err, "no preview");
                None
            }
        }
    }
}
