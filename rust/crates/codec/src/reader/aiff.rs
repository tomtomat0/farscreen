//! AIFF, which Windows cannot read: uncompressed sound, usually big-endian.

use std::io::{self, Read, Seek, SeekFrom};
use std::time::Duration;

use super::Sound;
use super::shared::Lane;
use super::sound::{duration, pairs};
#[cfg(windows)]
use super::source_reader::Answered;
use super::worker::{Answer, Source};
use crate::error::{CodecError, Result};

/// Frames per piece.
const PIECE: u64 = 4096;

pub(super) fn is_aiff(begin: &[u8; 12]) -> bool {
    begin.starts_with(b"FORM") && matches!(&begin[8..], b"AIFF" | b"AIFC")
}

pub(super) struct Aiff<R> {
    file: R,
    common: Common,
    /// Where the sound begins in the file.
    data: u64,
    /// The next frame to read.
    at: u64,
}

/// The chunk of the same name.
struct Common {
    channels: usize,
    frames: u64,
    sample_rate: u32,
    coding: Coding,
    /// Bytes per sample.
    width: usize,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Coding {
    Big,
    Little,
    Float,
}

impl Coding {
    fn read(self, sample: &[u8]) -> f32 {
        match (self, sample) {
            (Self::Float, [a, b, c, d]) => f32::from_be_bytes([*a, *b, *c, *d]),
            (Self::Float, [a, b, c, d, e, f, g, h]) => {
                f64::from_be_bytes([*a, *b, *c, *d, *e, *f, *g, *h]) as f32
            }
            (Self::Float, _) => 0.0,
            (Self::Big, bytes) => whole(bytes.iter()),
            (Self::Little, bytes) => whole(bytes.iter().rev()),
        }
    }
}

/// The highest byte comes first, the missing ones are zero. So every width has the same scale.
fn whole<'a>(bytes: impl Iterator<Item = &'a u8>) -> f32 {
    let mut value = [0; 4];
    for (to, from) in value.iter_mut().zip(bytes) {
        *to = *from;
    }
    (f64::from(i32::from_be_bytes(value)) / 2_147_483_648.0) as f32
}

fn broken() -> CodecError {
    CodecError::Unsupported("a damaged AIFF file".into())
}

fn failed(err: io::Error) -> CodecError {
    match err.kind() {
        io::ErrorKind::UnexpectedEof => broken(),
        _ => CodecError::File(err.to_string()),
    }
}

impl<R: Read + Seek> Aiff<R> {
    pub fn open(mut file: R) -> Result<Self> {
        let length = file.seek(SeekFrom::End(0)).map_err(failed)?;
        let (mut common, mut data) = (None, None);
        let mut at = 12;
        while (common.is_none() || data.is_none()) && at + 8 <= length {
            file.seek(SeekFrom::Start(at)).map_err(failed)?;
            let mut head = [0; 8];
            file.read_exact(&mut head).map_err(failed)?;
            let [a, b, c, d, size @ ..] = head;
            let size = u64::from(u32::from_be_bytes(size));
            match &[a, b, c, d] {
                b"COMM" => {
                    // In a longer one, the name of the coding follows.
                    let mut body = vec![0; size.min(22) as usize];
                    file.read_exact(&mut body).map_err(failed)?;
                    common = Some(parse_common(&body)?);
                }
                b"SSND" => {
                    let mut offset = [0; 4];
                    file.read_exact(&mut offset).map_err(failed)?;
                    let begin = at + 16 + u64::from(u32::from_be_bytes(offset));
                    // The size is wrong when a recording was cut short.
                    let end = (at + 8 + size).min(length);
                    data = Some((begin, end.saturating_sub(begin)));
                }
                _ => {}
            }
            at += 8 + size + size % 2;
        }
        let (Some(mut common), Some((data, size))) = (common, data) else {
            return Err(broken());
        };
        common.frames = common.frames.min(size / common.frame_bytes());
        let mut reader = Self {
            file,
            common,
            data,
            at: 0,
        };
        reader.go_to(0)?;
        Ok(reader)
    }

    fn go_to(&mut self, frame: u64) -> Result<()> {
        self.at = frame.min(self.common.frames);
        let to = self.data + self.at * self.common.frame_bytes();
        self.file.seek(SeekFrom::Start(to)).map_err(failed)?;
        Ok(())
    }

    fn read(&mut self) -> Result<Option<Sound>> {
        let Common {
            frames,
            sample_rate,
            coding,
            width,
            ..
        } = self.common;
        let count = PIECE.min(frames - self.at);
        if count == 0 {
            return Ok(None);
        }
        let frame_bytes = self.common.frame_bytes();
        let mut bytes = vec![0; (count * frame_bytes) as usize];
        self.file.read_exact(&mut bytes).map_err(failed)?;
        let mut samples = Vec::with_capacity(count as usize * 2);
        for frame in bytes.chunks_exact(frame_bytes as usize) {
            let left = coding.read(&frame[..width]);
            // Of more than two channels, the first two are left and right.
            let right = (frame.get(width..width * 2)).map_or(left, |right| coding.read(right));
            samples.extend([left, right]);
        }
        let time = duration(self.at as usize, sample_rate);
        self.at += count;
        Ok(Some(Sound {
            time,
            sample_rate,
            samples,
        }))
    }
}

impl<R: Read + Seek> Source for Aiff<R> {
    fn duration(&self) -> Option<Duration> {
        let frames = self.common.frames as usize;
        Some(duration(frames, self.common.sample_rate))
    }

    fn seek(&mut self, to: Duration) -> Result<()> {
        // One frame early; the caller cuts at the exact place.
        self.go_to(pairs(to, self.common.sample_rate).saturating_sub(1))
    }

    fn request(&mut self, _lane: Lane) -> Result<Option<Answer>> {
        Ok(Some(self.read()?.map_or(Answer::End, Answer::Sound)))
    }

    #[cfg(windows)]
    fn answer(&mut self, _message: Answered) -> Option<(Lane, Result<Answer>)> {
        None
    }
}

impl Common {
    fn frame_bytes(&self) -> u64 {
        (self.channels * self.width) as u64
    }
}

fn parse_common(body: &[u8]) -> Result<Common> {
    let (fixed, more) = body.split_first_chunk::<18>().ok_or_else(broken)?;
    let [c0, c1, f0, f1, f2, f3, b0, b1, rate @ ..] = *fixed;
    let width = usize::from(u16::from_be_bytes([b0, b1])).div_ceil(8);
    let (coding, width) = match more.first_chunk::<4>() {
        None | Some(b"NONE" | b"twos" | b"in24" | b"in32") => (Coding::Big, width),
        Some(b"sowt") => (Coding::Little, width),
        Some(b"fl32" | b"FL32") => (Coding::Float, 4),
        Some(b"fl64" | b"FL64") => (Coding::Float, 8),
        Some(other) => {
            let name = String::from_utf8_lossy(other);
            return Err(CodecError::Unsupported(format!("AIFF with {name}")));
        }
    };
    let channels = usize::from(u16::from_be_bytes([c0, c1]));
    let possible = coding == Coding::Float || (1..=4).contains(&width);
    if channels == 0 || !possible {
        return Err(broken());
    }
    Ok(Common {
        channels,
        frames: u64::from(u32::from_be_bytes([f0, f1, f2, f3])),
        sample_rate: extended(rate).ok_or_else(broken)?,
        coding,
        width,
    })
}

/// The sample rate is a floating-point number of 80 bits.
fn extended(bytes: [u8; 10]) -> Option<u32> {
    let [e0, e1, mantissa @ ..] = bytes;
    let exponent = i32::from(u16::from_be_bytes([e0, e1])) - 16_383 - 63;
    let value = u64::from_be_bytes(mantissa) as f64 * 2f64.powi(exponent);
    let usable = (8_000.0..=768_000.0).contains(&value);
    usable.then(|| value.round() as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    const RATE_44100: [u8; 10] = [0x40, 0x0e, 0xac, 0x44, 0, 0, 0, 0, 0, 0];

    fn file(coding: Option<&[u8; 4]>, channels: u16, bits: u16, sound: &[u8]) -> Vec<u8> {
        let frames = sound.len() as u32 / u32::from(channels) / u32::from(bits.div_ceil(8));
        let mut common = Vec::new();
        common.extend(channels.to_be_bytes());
        common.extend(frames.to_be_bytes());
        common.extend(bits.to_be_bytes());
        common.extend(RATE_44100);
        if let Some(coding) = coding {
            common.extend(coding);
            common.extend([0, 0]); // An empty name.
        }
        let sound = [&[0, 0, 0, 2, 0, 0, 0, 0, 9, 9][..], sound].concat();
        let mut out = Vec::from(*b"FORM\0\0\0\0AIFC");
        // A chunk with an odd length is padded.
        for (name, body) in [
            (b"NAME", &b"odd"[..]),
            (b"COMM", &common),
            (b"SSND", &sound),
        ] {
            out.extend(name);
            out.extend((body.len() as u32).to_be_bytes());
            out.extend(body);
            out.resize(out.len().next_multiple_of(2), 0);
        }
        out
    }

    fn samples(bytes: Vec<u8>) -> Vec<f32> {
        let mut reader = Aiff::open(Cursor::new(bytes)).unwrap();
        let sound = reader.read().unwrap().unwrap();
        assert!(reader.read().unwrap().is_none());
        assert_eq!(sound.sample_rate, 44_100);
        sound.samples
    }

    #[test]
    fn reads_every_coding() {
        let half = [0.5, -0.5];
        let big = [0x40, 0, 0xc0, 0];
        assert_eq!(samples(file(None, 2, 16, &big)), half);
        assert_eq!(samples(file(Some(b"NONE"), 2, 16, &big)), half);
        let little = [0, 0x40, 0, 0xc0];
        assert_eq!(samples(file(Some(b"sowt"), 2, 16, &little)), half);
        let wide = [0x40, 0, 0, 0xc0, 0, 0];
        assert_eq!(samples(file(None, 2, 24, &wide)), half);
        assert_eq!(samples(file(None, 2, 8, &[0x40, 0xc0])), half);
        let floats = [0.5f32.to_be_bytes(), (-0.5f32).to_be_bytes()].concat();
        assert_eq!(samples(file(Some(b"fl32"), 2, 32, &floats)), half);
        let floats = [0.5f64.to_be_bytes(), (-0.5f64).to_be_bytes()].concat();
        assert_eq!(samples(file(Some(b"fl64"), 2, 64, &floats)), half);
    }

    #[test]
    fn mono_is_heard_on_both_sides() {
        let mono = file(None, 1, 16, &[0x40, 0, 0xc0, 0]);
        assert_eq!(samples(mono), [0.5, 0.5, -0.5, -0.5]);
    }

    #[test]
    fn seeks_to_a_frame() {
        let sound: Vec<u8> = (0..44_100u32)
            .flat_map(|n| ((n / 2) as i16).to_be_bytes())
            .collect();
        let mut reader = Aiff::open(Cursor::new(file(None, 1, 16, &sound))).unwrap();
        assert_eq!(reader.duration(), Some(Duration::from_secs(1)));
        reader.seek(Duration::from_millis(500)).unwrap();
        let piece = reader.read().unwrap().unwrap();
        assert_eq!(piece.samples[0], (22_049 / 2) as f32 / 32_768.0);
        reader.seek(Duration::from_secs(9)).unwrap();
        assert!(reader.read().unwrap().is_none());
    }

    #[test]
    fn a_file_that_was_cut_short_ends_early() {
        let mut bytes = file(None, 2, 16, &[0x40; 400]);
        bytes.truncate(bytes.len() - 102);
        assert_eq!(samples(bytes).len(), 148);
    }

    #[test]
    fn broken_files_are_refused() {
        let good = file(Some(b"sowt"), 2, 16, &[1; 40]);
        for length in 0..good.len() {
            // Must not panic, and whatever opens can be read.
            if let Ok(mut reader) = Aiff::open(Cursor::new(&good[..length])) {
                reader.read().unwrap();
            }
        }
        let changes = [
            (&b"sowt"[..], &b"ima4"[..]),
            (b"\x40\x0e\xac", b"\x7f\xff\xff"),
        ];
        for (from, to) in changes {
            let at = good.windows(from.len()).position(|w| w == from).unwrap();
            let mut bad = good.clone();
            bad[at..at + to.len()].copy_from_slice(to);
            assert!(Aiff::open(Cursor::new(bad)).is_err());
        }
        let odd = file(None, 1, 40, &[0; 100]);
        assert!(Aiff::open(Cursor::new(odd)).is_err());
    }
}
