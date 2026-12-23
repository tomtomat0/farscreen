//! Files that codec cannot decode, on Linux nearly all, decoded by media's ffmpeg through core's
//! [`FileDecoder`] (section 5.2, item 4), shown to the player as the [`Media`] it already plays.
//!
//! A decoder's reads block until ffmpeg delivers, and a seek starts ffmpeg again. So one reader
//! thread per file owns the decoder and reads ahead into two small queues; the player only waits
//! on those queues, as it does on codec's reader. Every message carries the generation of the
//! last seek, and the player drops what an earlier one left behind.

use std::cell::Cell;
use std::time::{Duration, Instant};

use bytes::Bytes;
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TryRecvError};
use farscreen_codec::{CodecError, ColorMatrix, Next, Picture, PictureFormat, Sound};
use farscreen_core::{DecodeRequest, DecoderFactory, FileDecoder, Nv12Frame, PcmChunk};

use crate::player::Media;

/// Sample pairs per read: about 21 ms, so a seek or a pause never waits for much.
const PCM_READ: usize = 1024;
/// About one second of sound read ahead.
const SOUND_AHEAD: usize = 48;
/// Pictures read ahead. A 1080p NV12 picture has 3 MB.
const PICTURES_AHEAD: usize = 3;
/// How long the reader sleeps when both queues are full or both tracks are over.
const IDLE: Duration = Duration::from_millis(10);

type Read<T> = (u64, Result<Option<T>, String>);

enum Order {
    Seek(u64, f64),
}

/// The decoder behind the player's [`Media`]. Dropping it ends the reader thread after its
/// current read, and with it ffmpeg. A read that never returns keeps that thread (and ffmpeg)
/// until ffmpeg ends; it never holds the player.
pub(crate) struct FfmpegMedia {
    generation: Cell<u64>,
    /// Where ffmpeg was opened, until something is read: a seek there needs no new start.
    fresh: Cell<Option<Duration>>,
    orders: Sender<Order>,
    sound: Receiver<Read<PcmChunk>>,
    pictures: Receiver<Read<Nv12Frame>>,
    format: Option<(u32, u32, f64)>,
}

impl FfmpegMedia {
    /// Opens the file on the calling thread, which may take seconds, then starts reading ahead.
    pub(crate) fn open(factory: &DecoderFactory, request: &DecodeRequest) -> Result<Self, String> {
        let decoder = factory(request).map_err(|err| err.to_string())?;
        // Without a picture nothing has told yet whether ffmpeg can read this. Where it reads every
        // file, silence would look like a very short song.
        let must_sound = cfg!(target_os = "linux")
            && request.sound
            && !request.picture
            && request.start_sec <= 0.0;
        let format = decoder.picture_format();
        let (orders, inbox) = crossbeam_channel::unbounded();
        let (sound_to, sound) = crossbeam_channel::bounded(SOUND_AHEAD);
        let (pictures_to, pictures) = crossbeam_channel::bounded(PICTURES_AHEAD);
        std::thread::Builder::new()
            .name("farscreen-ffmpeg-reader".into())
            .spawn(move || read_ahead(decoder, must_sound, &inbox, &sound_to, &pictures_to))
            .map_err(|err| err.to_string())?;
        Ok(Self {
            generation: Cell::new(0),
            fresh: Cell::new(Some(seconds(request.start_sec))),
            orders,
            sound,
            pictures,
            format,
        })
    }

    /// Width, height and rate of the pictures, when there are any.
    pub(crate) fn picture_format(&self) -> Option<(u32, u32, f64)> {
        self.format
    }

    /// The next answer of the current generation, waiting up to `wait`.
    fn next<T>(&self, queue: &Receiver<Read<T>>, wait: Duration) -> Result<Next<T>, CodecError> {
        self.fresh.set(None);
        let until = Instant::now() + wait;
        loop {
            let read = match queue.recv_deadline(until) {
                Ok(read) => read,
                Err(RecvTimeoutError::Timeout) => return Ok(Next::NotYet),
                // The reader thread is gone, which only a panic does.
                Err(RecvTimeoutError::Disconnected) => return Err(CodecError::Crashed),
            };
            match read {
                (generation, _) if generation != self.generation.get() => continue,
                (_, Ok(Some(item))) => return Ok(Next::Ready(item)),
                (_, Ok(None)) => return Ok(Next::End),
                (_, Err(text)) => return Err(CodecError::Unsupported(format!("ffmpeg: {text}"))),
            }
        }
    }
}

impl Media for FfmpegMedia {
    fn sound(&self, wait: Duration) -> Result<Next<Sound>, CodecError> {
        Ok(match self.next(&self.sound, wait)? {
            Next::Ready(chunk) => Next::Ready(sound(chunk)),
            Next::NotYet => Next::NotYet,
            Next::End => Next::End,
        })
    }

    fn picture(&self, wait: Duration) -> Result<Next<Picture>, CodecError> {
        Ok(match self.next(&self.pictures, wait)? {
            Next::Ready(frame) => Next::Ready(picture(frame, self.format)),
            Next::NotYet => Next::NotYet,
            Next::End => Next::End,
        })
    }

    fn seek(&self, to: Duration) {
        let at = self.fresh.take();
        if at.is_some_and(|at| at.abs_diff(to) < Duration::from_millis(1)) {
            return;
        }
        let generation = self.generation.get() + 1;
        self.generation.set(generation);
        // What is queued is of the old position; the reader may still add some, which `next`
        // skips by its generation.
        while self.sound.try_recv().is_ok() {}
        while self.pictures.try_recv().is_ok() {}
        let _ = self.orders.send(Order::Seek(generation, to.as_secs_f64()));
    }
}

/// The 48 kHz stereo of the decoder, as codec's reader gives it.
fn sound(chunk: PcmChunk) -> Sound {
    let scale = 1.0 / f32::from(i16::MAX);
    Sound {
        time: seconds(chunk.at_sec),
        sample_rate: PcmChunk::RATE,
        samples: chunk
            .samples
            .iter()
            .map(|s| f32::from(*s) * scale)
            .collect(),
    }
}

fn picture(frame: Nv12Frame, format: Option<(u32, u32, f64)>) -> Picture {
    Picture {
        time: seconds(frame.at_sec),
        format: PictureFormat {
            width: frame.width,
            height: frame.height,
            // The decoder scales to square pixels.
            pixel_shape: (1, 1),
            // ffmpeg converts the layout of the colours, not the matrix, and the pipe does not
            // tell it: the usual one for the size, in video range.
            matrix: if frame.height >= 720 {
                ColorMatrix::Bt709
            } else {
                ColorMatrix::Bt601
            },
            full_range: false,
            frames_per_second: format.map(|(_, _, fps)| fps),
        },
        data: Bytes::from(frame.data),
    }
}

fn seconds(at: f64) -> Duration {
    Duration::try_from_secs_f64(at).unwrap_or_default()
}

/// The reader thread: reads both tracks ahead until the player is gone. With `must_sound`, no sound
/// at all is an error.
fn read_ahead(
    mut decoder: Box<dyn FileDecoder>,
    mut must_sound: bool,
    orders: &Receiver<Order>,
    sound: &Sender<Read<PcmChunk>>,
    pictures: &Sender<Read<Nv12Frame>>,
) {
    let mut generation = 0;
    let (mut sound_over, mut pictures_over) = (false, false);
    // A failed seek, told once on each track in place of its next read.
    let mut failed: Option<String> = None;
    let mut waited: Option<Order> = None;
    loop {
        // Only the newest seek counts: each one starts ffmpeg again.
        let mut newest = waited.take();
        loop {
            match orders.try_recv() {
                Ok(order) => newest = Some(order),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return,
            }
        }
        if let Some(Order::Seek(next, at)) = newest {
            generation = next;
            (sound_over, pictures_over) = (false, false);
            must_sound = false;
            failed = decoder.seek(at).err().map(|err| {
                tracing::warn!(%err, "ffmpeg could not seek");
                err.to_string()
            });
        }
        let mut busy = false;
        // A single producer: a queue that is not full takes the answer without waiting.
        if !sound_over && !sound.is_full() {
            let read = match &failed {
                Some(text) => Err(text.clone()),
                None => match decoder.read_pcm(PCM_READ) {
                    Ok(None) if must_sound => Err("no sound that it can decode".into()),
                    read => read.map_err(|err| err.to_string()),
                },
            };
            must_sound = false;
            sound_over = !matches!(read, Ok(Some(_)));
            busy = true;
            if sound.send((generation, read)).is_err() {
                return;
            }
        }
        if !pictures_over && !pictures.is_full() {
            let read = match &failed {
                Some(text) => Err(text.clone()),
                None => decoder.read_picture().map_err(|err| err.to_string()),
            };
            pictures_over = !matches!(read, Ok(Some(_)));
            busy = true;
            if pictures.send((generation, read)).is_err() {
                return;
            }
        }
        if !busy {
            match orders.recv_timeout(IDLE) {
                Ok(order) => waited = Some(order),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }
}
