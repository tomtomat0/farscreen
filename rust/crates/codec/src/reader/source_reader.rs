//! Files read by Media Foundation's Source Reader, in asynchronous mode only: in synchronous mode
//! some containers never report their end.

use std::path::Path;
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender};
use windows::Win32::Foundation::E_FAIL;
use windows::Win32::Media::MediaFoundation::{
    IMFAttributes, IMFMediaEvent, IMFMediaType, IMFSample, IMFSourceReader,
    IMFSourceReaderCallback, IMFSourceReaderCallback_Impl, MF_E_INVALIDSTREAMNUMBER,
    MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT,
    MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MF_MT_VIDEO_ROTATION, MF_PD_DURATION, MF_SOURCE_READER_ALL_STREAMS,
    MF_SOURCE_READER_ASYNC_CALLBACK, MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING,
    MF_SOURCE_READER_MEDIASOURCE, MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED,
    MF_SOURCE_READERF_ENDOFSTREAM, MF_SOURCE_READERF_ERROR, MFAudioFormat_Float, MFMediaType_Audio,
    MFMediaType_Video, MFVideoFormat_NV12,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::core::{GUID, HRESULT, HSTRING, Ref, implement};

use super::layout::Layout;
use super::mp4::Shifts;
use super::shared::{LIMIT, Lane, Shared};
use super::sound::cut;
use super::worker::{Answer, Message, OpenSource, Source};
use super::{Picture, Sound, Track, Wanted};
use crate::error::{CodecError, Context, Result};
use crate::mf::{Runtime, media_type, number, with_bytes};
use crate::mfapi::{self, MFCreateAttributes, MFCreateSourceReaderFromURL};

const READ: &str = "read the file";
const ALL_STREAMS: u32 = MF_SOURCE_READER_ALL_STREAMS.0 as u32;

/// What Media Foundation does not handle well by itself.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Hints {
    pub shifts: Shifts,
    /// A seek opens the file again and decodes from the start. For FLAC, where Media Foundation
    /// guesses the place and then gives wrong times: wrong by a second in a file of 6 s. Going
    /// back to the start returns a second of old sound first. Decoding 5 minutes takes less
    /// than half a second.
    pub seek_from_start: bool,
}

/// What the callback was told.
pub(super) struct Answered {
    source: u32,
    stream: u32,
    status: HRESULT,
    flags: u32,
    time: i64,
    sample: Option<IMFSample>,
}

// Samples of Media Foundation may be used from every thread.
unsafe impl Send for Answered {}

#[implement(IMFSourceReaderCallback)]
struct Callback {
    source: u32,
    outbox: Sender<Message>,
}

impl IMFSourceReaderCallback_Impl for Callback_Impl {
    fn OnReadSample(
        &self,
        status: HRESULT,
        stream: u32,
        flags: u32,
        time: i64,
        sample: Ref<IMFSample>,
    ) -> windows::core::Result<()> {
        let _ = self.outbox.send(Message::Answered(Answered {
            source: self.source,
            stream,
            status,
            flags,
            time,
            sample: sample.cloned(),
        }));
        Ok(())
    }

    fn OnFlush(&self, _stream: u32) -> windows::core::Result<()> {
        let _ = self.outbox.send(Message::Flushed(self.source));
        Ok(())
    }

    fn OnEvent(&self, _stream: u32, _event: Ref<IMFMediaEvent>) -> windows::core::Result<()> {
        Ok(())
    }
}

struct MediaSource {
    number: u32,
    hints: Hints,
    url: HSTRING,
    attributes: IMFAttributes,
    reader: IMFSourceReader,
    inbox: Receiver<Message>,
    duration: Option<Duration>,
    sound: Option<SoundTrack>,
    picture: Option<PictureTrack>,
    /// Requests without an answer.
    waiting: u32,
    /// Last, so that Media Foundation outlives the reader.
    runtime: Option<Runtime>,
}

struct SoundTrack {
    stream: u32,
    sample_rate: u32,
}

struct PictureTrack {
    stream: u32,
    rotation: u32,
    layout: Layout,
}

/// `number` tells its messages from those of an earlier source.
pub(super) fn open(
    path: &Path,
    wanted: Wanted,
    hints: Hints,
    number: u32,
    shared: &Shared,
    inbox: &Receiver<Message>,
    outbox: &Sender<Message>,
) -> Result<OpenSource> {
    const WHAT: &str = "open the file";
    let runtime = Runtime::enter()?;
    mfapi::read_write_available().map_err(CodecError::NoMediaFoundation)?;
    let callback: IMFSourceReaderCallback = Callback {
        source: number,
        outbox: outbox.clone(),
    }
    .into();
    let mut attributes = None;
    unsafe { MFCreateAttributes(&mut attributes, 2) }.context(WHAT)?;
    let attributes: IMFAttributes = attributes.context(WHAT)?;
    // MF_LOW_LATENCY would halve the memory of a 1080p decoder (78 to 24-38 MB, measured), but
    // then 2 of 120 pictures of a film with B pictures were missing.
    unsafe {
        attributes
            .SetUnknown(&MF_SOURCE_READER_ASYNC_CALLBACK, &callback)
            .context(WHAT)?;
        // Lets the reader convert into NV12 where a decoder cannot.
        attributes
            .SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)
            .context(WHAT)?;
    }
    shared.calling();
    let url = HSTRING::from(path.as_os_str());
    let reader = unsafe { MFCreateSourceReaderFromURL(&url, &attributes) }
        .map_err(|err| CodecError::Unsupported(format!("{WHAT}: {err}")))?;
    let mut source = MediaSource {
        number,
        hints,
        url,
        attributes,
        reader,
        inbox: inbox.clone(),
        duration: None,
        sound: None,
        picture: None,
        waiting: 0,
        runtime: Some(runtime),
    };
    source.duration = source.read_duration();
    let (has_sound, has_picture) = source.select(wanted, Some(shared)).context(WHAT)?;
    Ok(OpenSource {
        sound: known(has_sound),
        picture: known(has_picture),
        source: Box::new(source),
    })
}

#[derive(Clone, Copy)]
enum Has {
    Nothing,
    NoDecoder,
    Decoder,
}

fn known<T>(has: Has) -> Option<Track<T>> {
    match has {
        Has::Nothing => Some(Track::Missing),
        Has::NoDecoder => Some(Track::Unreadable),
        Has::Decoder => None,
    }
}

impl MediaSource {
    /// Switches on the first track of each kind that is wanted and has a decoder.
    fn select(
        &mut self,
        wanted: Wanted,
        shared: Option<&Shared>,
    ) -> windows::core::Result<(Has, Has)> {
        unsafe { self.reader.SetStreamSelection(ALL_STREAMS, false) }?;
        let (mut sound, mut picture) = (Has::Nothing, Has::Nothing);
        for stream in 0.. {
            let native = match unsafe { self.reader.GetNativeMediaType(stream, 0) } {
                Ok(native) => native,
                Err(err) if err.code() == MF_E_INVALIDSTREAMNUMBER => break,
                // A stream that cannot even be described may stand before the real ones.
                Err(_) if stream < 64 => continue,
                Err(err) => return Err(err),
            };
            if let Some(shared) = shared {
                shared.calling();
            }
            let major = unsafe { native.GetGUID(&MF_MT_MAJOR_TYPE) }?;
            let has = if major == MFMediaType_Audio && wanted.sound {
                &mut sound
            } else if major == MFMediaType_Video && wanted.picture {
                &mut picture
            } else {
                continue;
            };
            if !matches!(has, Has::Nothing) {
                continue;
            }
            let selected = if major == MFMediaType_Audio {
                self.select_sound(stream)
            } else {
                self.select_picture(stream, &native)
            };
            *has = match selected {
                Ok(()) => Has::Decoder,
                Err(err) => {
                    let format = unsafe { native.GetGUID(&MF_MT_SUBTYPE) }.unwrap_or_default();
                    tracing::debug!(?format, %err, "no decoder for a track");
                    Has::NoDecoder
                }
            };
        }
        Ok((sound, picture))
    }

    fn select_sound(&mut self, stream: u32) -> windows::core::Result<()> {
        let kind = [(MF_MT_AUDIO_NUM_CHANNELS, 2)];
        let open = media_type(&MFMediaType_Audio, &MFAudioFormat_Float, &kind)?;
        unsafe { self.reader.SetCurrentMediaType(stream, None, &open) }?;
        let current = unsafe { self.reader.GetCurrentMediaType(stream) }?;
        let sample_rate = number(&current, &MF_MT_AUDIO_SAMPLES_PER_SECOND).ok_or(E_FAIL)?;
        // Said in full, it stays the same when the file changes in the middle.
        let full = [
            (MF_MT_AUDIO_NUM_CHANNELS, 2),
            (MF_MT_AUDIO_BITS_PER_SAMPLE, 32),
            (MF_MT_AUDIO_SAMPLES_PER_SECOND, sample_rate),
            (MF_MT_AUDIO_BLOCK_ALIGNMENT, 8),
            (MF_MT_AUDIO_AVG_BYTES_PER_SECOND, sample_rate * 8),
        ];
        let full = media_type(&MFMediaType_Audio, &MFAudioFormat_Float, &full)?;
        unsafe {
            self.reader.SetCurrentMediaType(stream, None, &full)?;
            self.reader.SetStreamSelection(stream, true)?;
        }
        self.sound = Some(SoundTrack {
            stream,
            sample_rate,
        });
        Ok(())
    }

    fn select_picture(&mut self, stream: u32, native: &IMFMediaType) -> windows::core::Result<()> {
        let open = media_type(&MFMediaType_Video, &MFVideoFormat_NV12, &[])?;
        unsafe { self.reader.SetCurrentMediaType(stream, None, &open) }?;
        let current = unsafe { self.reader.GetCurrentMediaType(stream) }?;
        let rotation = number(native, &MF_MT_VIDEO_ROTATION).unwrap_or(0);
        let layout = Layout::read(&current, rotation).ok_or(E_FAIL)?;
        unsafe { self.reader.SetStreamSelection(stream, true) }?;
        self.picture = Some(PictureTrack {
            stream,
            rotation,
            layout,
        });
        Ok(())
    }

    /// The same tracks, from the start.
    fn reopen(&mut self) -> Result<()> {
        const WHAT: &str = "open the file again";
        let reader = unsafe { MFCreateSourceReaderFromURL(&self.url, &self.attributes) };
        // The old reader has no requests left.
        self.reader = reader.context(WHAT)?;
        let wanted = Wanted {
            sound: self.sound.take().is_some(),
            picture: self.picture.take().is_some(),
        };
        self.select(wanted, None).context(WHAT)?;
        if self.sound.is_some() != wanted.sound || self.picture.is_some() != wanted.picture {
            return Err(CodecError::Unsupported(format!("{WHAT}: a track is gone")));
        }
        Ok(())
    }

    fn read_duration(&self) -> Option<Duration> {
        let source = MF_SOURCE_READER_MEDIASOURCE.0 as u32;
        let value = unsafe {
            self.reader
                .GetPresentationAttribute(source, &MF_PD_DURATION)
        };
        let ticks = u64::try_from(&value.ok()?).ok()?;
        (ticks > 0).then(|| from_ticks(ticks as i64))
    }

    /// Forgets all requests. Answers that were on their way come before the reply.
    fn flush(&mut self) -> Result<()> {
        unsafe { self.reader.Flush(ALL_STREAMS) }.context(READ)?;
        loop {
            // Nothing is lost with a `Wake`: the job is looked up again after this.
            match self.inbox.recv_timeout(LIMIT) {
                Ok(Message::Flushed(number)) if number == self.number => break,
                Ok(_) => {}
                Err(_) => return Err(CodecError::NoAnswer),
            }
        }
        self.waiting = 0;
        Ok(())
    }

    fn stream(&self, lane: Lane) -> Option<u32> {
        match lane {
            Lane::Sound => self.sound.as_ref().map(|track| track.stream),
            Lane::Picture => self.picture.as_ref().map(|track| track.stream),
        }
    }

    fn convert(&mut self, message: Answered, lane: Lane) -> Result<Answer> {
        let has = |flag: i32| message.flags & flag as u32 != 0;
        message.status.ok().context(READ)?;
        if has(MF_SOURCE_READERF_ERROR.0) {
            return Err(E_FAIL.into()).context(READ);
        }
        if has(MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0)
            && let (Lane::Picture, Some(track)) = (lane, &mut self.picture)
        {
            let current = unsafe { self.reader.GetCurrentMediaType(track.stream) };
            track.layout = Layout::read(&current.context(READ)?, track.rotation).context(READ)?;
        }
        let Some(sample) = message.sample else {
            let ended = has(MF_SOURCE_READERF_ENDOFSTREAM.0);
            return Ok(if ended { Answer::End } else { Answer::Nothing });
        };
        match (lane, &self.sound, &self.picture) {
            (Lane::Sound, Some(track), _) => {
                let samples = with_bytes(&sample, |bytes| {
                    let samples = bytes.as_chunks::<4>().0.iter();
                    samples.map(|s| f32::from_le_bytes(*s)).collect()
                });
                let samples = samples.context(READ)?;
                let time = message.time.saturating_add(self.hints.shifts.sound);
                Ok(sound_at(time, track.sample_rate, samples))
            }
            (Lane::Picture, _, Some(track)) => {
                const WHAT: &str = "read a picture";
                let time = message.time.saturating_add(self.hints.shifts.picture);
                let length = unsafe { sample.GetSampleDuration() }.unwrap_or(0);
                if time < 0 && time.saturating_add(length) <= 0 {
                    return Ok(Answer::Nothing);
                }
                Ok(Answer::Picture(Picture {
                    time: from_ticks(time),
                    format: track.layout.format,
                    data: track.layout.copy(&sample).context(WHAT)?.context(WHAT)?,
                }))
            }
            _ => Ok(Answer::Nothing),
        }
    }
}

/// Sound before the start, like the first frames of some encoders, is not to be heard.
fn sound_at(time: i64, sample_rate: u32, samples: Vec<f32>) -> Answer {
    let early = from_ticks(time.saturating_neg());
    let sound = Sound {
        time: Duration::ZERO,
        sample_rate,
        samples,
    };
    match cut(sound, early) {
        Some(sound) if !sound.samples.is_empty() => Answer::Sound(Sound {
            time: from_ticks(time),
            ..sound
        }),
        _ => Answer::Nothing,
    }
}

/// Steps of 100 ns. Zero when negative.
fn from_ticks(ticks: i64) -> Duration {
    let ticks = u64::try_from(ticks).unwrap_or(0);
    Duration::from_micros(ticks / 10) + Duration::from_nanos(ticks % 10 * 100)
}

impl Source for MediaSource {
    fn duration(&self) -> Option<Duration> {
        self.duration
    }

    fn seek(&mut self, to: Duration) -> Result<()> {
        self.flush()?;
        if self.hints.seek_from_start {
            return self.reopen();
        }
        let Shifts { sound, picture } = self.hints.shifts;
        let ticks = i64::try_from(to.as_nanos() / 100).unwrap_or(i64::MAX);
        let ticks = ticks.saturating_sub(sound.max(picture)).max(0);
        // At the very end or past it, Media Foundation refuses.
        let end = self
            .duration
            .map_or(i64::MAX, |end| (end.as_nanos() / 100) as i64);
        let ticks = ticks.min(end - 10_000).max(0);
        let to = PROPVARIANT::from(ticks);
        unsafe { self.reader.SetCurrentPosition(&GUID::zeroed(), &to) }.context("seek in the file")
    }

    fn request(&mut self, lane: Lane) -> Result<Option<Answer>> {
        let Some(stream) = self.stream(lane) else {
            return Ok(Some(Answer::End));
        };
        unsafe { self.reader.ReadSample(stream, 0, None, None, None, None) }.context(READ)?;
        self.waiting += 1;
        Ok(None)
    }

    fn answer(&mut self, message: Answered) -> Option<(Lane, Result<Answer>)> {
        if message.source != self.number {
            return None;
        }
        self.waiting = self.waiting.saturating_sub(1);
        let lane = [Lane::Sound, Lane::Picture]
            .into_iter()
            .find(|lane| self.stream(*lane) == Some(message.stream))?;
        Some((lane, self.convert(message, lane)))
    }
}

impl Drop for MediaSource {
    fn drop(&mut self) {
        // With a request under way, Media Foundation would still work on the file while it is shut
        // down. If it never answers, it is left alone for good.
        if self.waiting > 0 && self.flush().is_err() {
            std::mem::forget(self.reader.clone());
            std::mem::forget(self.runtime.take());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sound_before_the_start_is_cut_off() {
        let samples: Vec<f32> = (0..20).map(|n| n as f32).collect();
        let at = |time| match sound_at(time, 1000, samples.clone()) {
            Answer::Sound(sound) => Some((sound.time.as_millis(), sound.samples[0])),
            _ => None,
        };
        assert_eq!(at(-40_000), Some((0, 8.0)));
        assert_eq!(at(-100_000), None);
        assert_eq!(at(50_000), Some((5, 0.0)));
    }
}
