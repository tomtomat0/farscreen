use crate::{DecodeRequest, DecoderFactory, FileDecoder, Nv12Frame, PcmChunk};
use parking_lot::Mutex;
use std::io;
use std::sync::Arc;

/// Width and height of the pictures of [`FakeDecoders`].
pub const FAKE_PICTURE_SIZE: (u32, u32) = (16, 8);
/// The value of every sample of [`FakeDecoders`]: quiet, but not silence.
pub const FAKE_SAMPLE: i16 = 30;

/// A file decoded without ffmpeg: `seconds` long, sound at 48 kHz and, when `fps` is above 0,
/// pictures of [`FAKE_PICTURE_SIZE`]. Every decoder it opens shares the log.
#[derive(Clone)]
pub struct FakeDecoders {
    /// Length of the file.
    pub seconds: f64,
    /// Pictures per second; 0 for a file without pictures.
    pub fps: f64,
    /// `open <start>`, `seek <at>` and `drop`, in order.
    pub log: Arc<Mutex<Vec<String>>>,
    /// When set, opening fails with this text.
    pub fail_open: Arc<Mutex<Option<String>>>,
    /// When set, the next seek fails with this text.
    pub fail_seek: Arc<Mutex<Option<String>>>,
}

impl FakeDecoders {
    /// A file of this length.
    pub fn new(seconds: f64, fps: f64) -> Self {
        Self {
            seconds,
            fps,
            log: Arc::default(),
            fail_open: Arc::default(),
            fail_seek: Arc::default(),
        }
    }

    /// The factory that the engine gets.
    pub fn factory(&self) -> DecoderFactory {
        let file = self.clone();
        Arc::new(move |request: &DecodeRequest| {
            let decoder = FakeDecoder::open(file.clone(), request)?;
            Ok(Box::new(decoder) as Box<dyn FileDecoder>)
        })
    }

    /// A copy of the log.
    pub fn log(&self) -> Vec<String> {
        self.log.lock().clone()
    }
}

struct FakeDecoder {
    file: FakeDecoders,
    request: DecodeRequest,
    at: f64,
    frames: u64,
    pictures: u64,
}

impl FakeDecoder {
    fn open(file: FakeDecoders, request: &DecodeRequest) -> io::Result<Self> {
        file.log.lock().push(format!("open {}", request.start_sec));
        if let Some(text) = file.fail_open.lock().clone() {
            return Err(io::Error::other(text));
        }
        if request.picture && file.fps <= 0.0 {
            return Err(io::Error::other("the file has no picture"));
        }
        let at = request.start_sec.clamp(0.0, file.seconds);
        Ok(Self {
            file,
            request: request.clone(),
            at,
            frames: 0,
            pictures: 0,
        })
    }
}

impl FileDecoder for FakeDecoder {
    fn read_pcm(&mut self, max_frames: usize) -> io::Result<Option<PcmChunk>> {
        if !self.request.sound {
            return Ok(None);
        }
        let rate = f64::from(PcmChunk::RATE);
        let at_sec = self.at + self.frames as f64 / rate;
        let left = ((self.file.seconds - at_sec) * rate).round().max(0.0) as usize;
        let count = left.min(max_frames.max(1));
        if count == 0 {
            return Ok(None);
        }
        self.frames += count as u64;
        let samples = vec![FAKE_SAMPLE; count * 2];
        Ok(Some(PcmChunk { at_sec, samples }))
    }

    fn read_picture(&mut self) -> io::Result<Option<Nv12Frame>> {
        if !self.request.picture {
            return Ok(None);
        }
        let at_sec = self.at + self.pictures as f64 / self.file.fps;
        if at_sec >= self.file.seconds {
            return Ok(None);
        }
        self.pictures += 1;
        let (width, height) = FAKE_PICTURE_SIZE;
        let luma = (width * height) as usize;
        let mut data = vec![16; luma];
        data.resize(luma * 3 / 2, 128);
        Ok(Some(Nv12Frame {
            at_sec,
            width,
            height,
            data,
        }))
    }

    fn seek(&mut self, at_sec: f64) -> io::Result<()> {
        self.file.log.lock().push(format!("seek {at_sec}"));
        if let Some(text) = self.file.fail_seek.lock().take() {
            return Err(io::Error::other(text));
        }
        self.at = at_sec.clamp(0.0, self.file.seconds);
        self.frames = 0;
        self.pictures = 0;
        Ok(())
    }

    fn picture_format(&self) -> Option<(u32, u32, f64)> {
        let (width, height) = FAKE_PICTURE_SIZE;
        self.request
            .picture
            .then_some((width, height, self.file.fps))
    }
}

impl Drop for FakeDecoder {
    fn drop(&mut self) {
        self.file.log.lock().push("drop".into());
    }
}
