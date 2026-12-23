//! Decoding a file with ffmpeg for the engine, when Windows cannot (section 5.2, item 4). On Linux
//! that is every file the engine plays.
//!
//! Blocking and without tokio: the engine reads on threads of its own. Two children per file,
//! both started at the same position and both ending with us (`job`): one writes sound as s16le stereo
//! at 48 kHz, the other pictures as YUV4MPEG (its header gives size and rate), turned into NV12
//! here. A seek starts both again. Departure from 5.2: two pipes on stdout in place of a named
//! pipe for the pictures, which needs nothing beyond the standard library.

use std::io::{self, BufRead, BufReader, Read};
use std::process::{ChildStdout, Command, Stdio};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use farscreen_core::FileDecoder;
pub use farscreen_core::{DecodeRequest, DecoderFactory, Nv12Frame, PcmChunk};

/// Sound rate of [`PcmChunk`].
pub const PCM_RATE: u32 = PcmChunk::RATE;
/// Channels of [`PcmChunk`], interleaved.
pub const PCM_CHANNELS: u32 = PcmChunk::CHANNELS;
const MAX_SIDE: u32 = 8192;
const MAX_HEADER: usize = 1024;
/// How long opening waits for the first picture. ffmpeg writes the YUV4MPEG header only once it
/// decoded that picture. The engine opens and seeks on a player thread of its own, not on its
/// control thread, but that thread must still not hang (section 5.2 gives a Windows reader 5 s;
/// decoding and an exact seek come on top here).
const HEADER_LIMIT: Duration = Duration::from_secs(10);

/// The factory that starts the real ffmpeg; app hands it to engine.
pub fn decoder_factory() -> DecoderFactory {
    Arc::new(|request: &DecodeRequest| {
        let decoder = FfmpegDecoder::open(request)?;
        Ok(Box::new(decoder) as Box<dyn FileDecoder>)
    })
}

/// A child that ends when it is dropped and when this process ends.
pub(crate) struct Running {
    #[cfg(target_os = "linux")]
    #[cfg_attr(not(test), expect(dead_code, reason = "held for its drop"))]
    child: super::job::Tied,
    #[cfg(windows)]
    child: std::process::Child,
    #[cfg(windows)]
    _job: Option<super::job::Job>,
}

impl Running {
    /// The process id (tests).
    #[cfg(test)]
    pub(crate) fn id(&self) -> u32 {
        self.child.id()
    }
}

#[cfg(windows)]
impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

/// Starts ffmpeg by its full path, without a window, in a job object of its own. On Linux it does
/// not matter whether the calling thread ends before the child: `job` starts it on another one.
pub(crate) fn start(
    ffmpeg: &std::path::Path,
    args: &[String],
) -> io::Result<(Running, ChildStdout)> {
    if !ffmpeg.is_absolute() {
        return Err(io::Error::other("ffmpeg is started by its full path only"));
    }
    let mut command = Command::new(ffmpeg);
    command
        .args(args)
        .env_remove("FFREPORT")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(super::CREATE_NO_WINDOW);
    }
    #[cfg(windows)]
    let mut child = command.spawn()?;
    #[cfg(target_os = "linux")]
    let (child, stdout) = super::job::Tied::start(command)?;
    #[cfg(windows)]
    let job = {
        use std::os::windows::io::AsRawHandle;
        let job = super::job::Job::new().and_then(|job| {
            job.assign(child.as_raw_handle())?;
            Ok(job)
        });
        job.inspect_err(|e| tracing::warn!("ffmpeg runs outside a job object: {e}"))
            .ok()
    };
    #[cfg(windows)]
    let stdout = child.stdout.take();
    let stdout = stdout.ok_or_else(|| io::Error::other("no stdout"))?;
    let running = Running {
        child,
        #[cfg(windows)]
        _job: job,
    };
    Ok((running, stdout))
}

fn input(request: &DecodeRequest, at: f64) -> io::Result<Vec<String>> {
    let mut args = super::strings(super::QUIET);
    if at > 0.0 {
        args.push("-ss".into());
        args.push(format!("{at:.3}"));
    }
    args.extend(super::input_args(&request.path)?);
    Ok(args)
}

struct Sound {
    _running: Running,
    out: BufReader<ChildStdout>,
    start: f64,
    frames: u64,
}

/// A Y4M header with the reader positioned after it.
type Headed<R> = (BufReader<R>, (u32, u32, (u32, u32)));

/// Reads the Y4M header on a thread of its own and gives up after `limit`. The thread ends when
/// the pipe does.
fn header_within<R: Read + Send + 'static>(out: R, limit: Duration) -> io::Result<Headed<R>> {
    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("farscreen-ffmpeg-header".into())
        .spawn(move || {
            let mut out = BufReader::with_capacity(1 << 20, out);
            let header = read_y4m_header(&mut out);
            let _ = tx.send(header.map(|h| (out, h)));
        })?;
    match rx.recv_timeout(limit) {
        Ok(read) => read,
        Err(mpsc::RecvTimeoutError::Timeout) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "ffmpeg gave no picture in time",
        )),
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            Err(io::Error::other("the header reader ended"))
        }
    }
}

struct Pictures {
    _running: Running,
    out: BufReader<ChildStdout>,
    start: f64,
    width: u32,
    height: u32,
    rate: (u32, u32),
    frames: u64,
}

/// A file decoded by ffmpeg. Dropping it ends the children.
pub struct FfmpegDecoder {
    request: DecodeRequest,
    sound: Option<Sound>,
    pictures: Option<Pictures>,
}

impl FfmpegDecoder {
    /// Starts ffmpeg at `request.start_sec`. Fails when the file has no picture although one was
    /// asked for.
    pub fn open(request: &DecodeRequest) -> io::Result<Self> {
        let mut decoder = Self {
            request: request.clone(),
            sound: None,
            pictures: None,
        };
        decoder.seek(request.start_sec)?;
        Ok(decoder)
    }

    /// Starts again at `at_sec`, from the start of the file.
    pub fn seek(&mut self, at_sec: f64) -> io::Result<()> {
        let at = if at_sec.is_finite() {
            at_sec.max(0.0)
        } else {
            0.0
        };
        self.sound = None;
        self.pictures = None;
        let ffmpeg = self.request.ffmpeg.clone();
        if self.request.sound {
            let mut args = input(&self.request, at)?;
            args.extend(super::strings(["-map", "0:a:0?", "-vn", "-sn", "-dn"]));
            // Raw PCM carries no times, and the stamps count samples from `at`. async=1 fills
            // (or trims) every gap of more than 0.1 s against the track's own times, also the one
            // before a sound track that starts later than `at`; it never stretches the sound.
            // The pictures need nothing: YUV4MPEG has a constant rate, and ffmpeg repeats the
            // first picture back to `at` (measured with ffmpeg 9.1).
            args.extend(super::strings(["-af", "aresample=async=1:first_pts=0"]));
            args.extend(super::strings([
                "-ac", "2", "-ar", "48000", "-f", "s16le", "pipe:1",
            ]));
            let (running, out) = start(&ffmpeg, &args)?;
            self.sound = Some(Sound {
                _running: running,
                out: BufReader::with_capacity(64 * 1024, out),
                start: at,
                frames: 0,
            });
        }
        if self.request.picture {
            let mut args = input(&self.request, at)?;
            args.extend(super::strings([
                "-map", "0:v:0", "-an", "-sn", "-dn", "-vf",
            ]));
            // Square pixels and even sizes, as NV12 and the encoders want them.
            args.push("scale=trunc(iw*sar/2)*2:trunc(ih/2)*2,setsar=1".into());
            args.extend(super::strings([
                "-pix_fmt",
                "yuv420p",
                "-f",
                "yuv4mpegpipe",
                "pipe:1",
            ]));
            let (running, out) = start(&ffmpeg, &args)?;
            // On an error `running` is dropped, which ends ffmpeg and with it the reading thread.
            let (out, (width, height, rate)) = header_within(out, HEADER_LIMIT)?;
            self.pictures = Some(Pictures {
                _running: running,
                out,
                start: at,
                width,
                height,
                rate,
                frames: 0,
            });
        }
        Ok(())
    }

    /// Up to `max_frames` sample frames; `None` at the end of the sound.
    pub fn read_pcm(&mut self, max_frames: usize) -> io::Result<Option<PcmChunk>> {
        let Some(sound) = &mut self.sound else {
            return Ok(None);
        };
        let mut bytes = vec![0; max_frames.max(1) * 4];
        let mut filled = 0;
        while filled < bytes.len() {
            let n = sound.out.read(&mut bytes[filled..])?;
            if n == 0 {
                break;
            }
            filled += n;
        }
        filled -= filled % 4;
        if filled == 0 {
            return Ok(None);
        }
        let samples = bytes[..filled]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| i16::from_le_bytes(*b))
            .collect();
        let at_sec = sound.start + sound.frames as f64 / f64::from(PCM_RATE);
        sound.frames += (filled / 4) as u64;
        Ok(Some(PcmChunk { at_sec, samples }))
    }

    /// The next picture; `None` at the end.
    pub fn read_picture(&mut self) -> io::Result<Option<Nv12Frame>> {
        let Some(p) = &mut self.pictures else {
            return Ok(None);
        };
        let mut marker = Vec::new();
        (&mut p.out)
            .take(MAX_HEADER as u64)
            .read_until(b'\n', &mut marker)?;
        if marker.is_empty() {
            return Ok(None);
        }
        if !marker.starts_with(b"FRAME") || marker.last() != Some(&b'\n') {
            return Err(io::Error::other("not a YUV4MPEG frame"));
        }
        let (w, h) = (p.width as usize, p.height as usize);
        let mut i420 = vec![0; w * h * 3 / 2];
        p.out.read_exact(&mut i420)?;
        let (luma, chroma) = i420.split_at(w * h);
        let (u, v) = chroma.split_at(w * h / 4);
        let mut data = Vec::with_capacity(i420.len());
        data.extend_from_slice(luma);
        for (u, v) in u.iter().zip(v) {
            data.push(*u);
            data.push(*v);
        }
        let (num, den) = p.rate;
        let at_sec = p.start + p.frames as f64 * f64::from(den) / f64::from(num);
        p.frames += 1;
        Ok(Some(Nv12Frame {
            at_sec,
            width: p.width,
            height: p.height,
            data,
        }))
    }

    /// Size and rate of the pictures, when there are any.
    pub fn picture_format(&self) -> Option<(u32, u32, f64)> {
        let p = self.pictures.as_ref()?;
        Some((p.width, p.height, f64::from(p.rate.0) / f64::from(p.rate.1)))
    }
}

impl FileDecoder for FfmpegDecoder {
    fn read_pcm(&mut self, max_frames: usize) -> io::Result<Option<PcmChunk>> {
        FfmpegDecoder::read_pcm(self, max_frames)
    }

    fn read_picture(&mut self) -> io::Result<Option<Nv12Frame>> {
        FfmpegDecoder::read_picture(self)
    }

    fn seek(&mut self, at_sec: f64) -> io::Result<()> {
        FfmpegDecoder::seek(self, at_sec)
    }

    fn picture_format(&self) -> Option<(u32, u32, f64)> {
        FfmpegDecoder::picture_format(self)
    }
}

/// Width, height and rate from `YUV4MPEG2 W320 H180 F24:1 ...`.
fn read_y4m_header(out: &mut impl BufRead) -> io::Result<(u32, u32, (u32, u32))> {
    let mut line = Vec::new();
    out.take(MAX_HEADER as u64).read_until(b'\n', &mut line)?;
    let text = String::from_utf8_lossy(&line);
    let mut fields = text.split_whitespace();
    if fields.next() != Some("YUV4MPEG2") {
        return Err(io::Error::other(
            "the file has no picture ffmpeg can decode",
        ));
    }
    let (mut width, mut height, mut rate) = (0, 0, (0, 0));
    for field in fields {
        // ffmpeg writes ASCII; anything else is skipped, never split inside a character.
        let Some((key, value)) = field.split_at_checked(1) else {
            continue;
        };
        match key {
            "W" => width = value.parse().unwrap_or(0),
            "H" => height = value.parse().unwrap_or(0),
            "F" => {
                if let Some((n, d)) = value.split_once(':') {
                    rate = (n.parse().unwrap_or(0), d.parse().unwrap_or(0));
                }
            }
            "C" if !value.starts_with("420") => {
                return Err(io::Error::other("unexpected YUV4MPEG colour layout"));
            }
            _ => {}
        }
    }
    let sane = |s: u32| s > 0 && s <= MAX_SIDE && s.is_multiple_of(2);
    if !sane(width) || !sane(height) || rate.0 == 0 || rate.1 == 0 {
        return Err(io::Error::other("unusable YUV4MPEG header"));
    }
    Ok((width, height, rate))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{Spawner, detect, find_candidates, run, spawn_system, strings};
    use farscreen_core::testing::TempFolder;
    use std::io::Write;
    use std::rc::Rc;
    use std::time::Duration;

    #[test]
    fn y4m_headers_are_checked() {
        let mut ok: &[u8] = b"YUV4MPEG2 W320 H180 F24:1 Ip A1:1 C420jpeg XYSCSS=420JPEG\n";
        assert_eq!(read_y4m_header(&mut ok).unwrap(), (320, 180, (24, 1)));
        for bad in [
            &b"YUV4MPEG2 W321 H180 F24:1\n"[..],
            b"YUV4MPEG2 W320 H180 F0:1\n",
            b"RIFF\n",
            b"",
        ] {
            let mut bad = bad;
            assert!(read_y4m_header(&mut bad).is_err());
        }
        let mut huge: &[u8] = b"YUV4MPEG2 W100000 H180 F24:1\n";
        assert!(read_y4m_header(&mut huge).is_err());
        // A field that is not ASCII is an error, not a panic.
        let mut odd: &[u8] = b"YUV4MPEG2 \xff320 W320 H180 F24:1\n";
        assert!(read_y4m_header(&mut odd).is_ok());
        let mut odd: &[u8] = b"YUV4MPEG2 W320 H180 F24:1 \xc3\xa9x\n";
        assert!(read_y4m_header(&mut odd).is_ok());
    }

    /// ffmpeg writes the header only after it decoded the first picture, and opening runs on the
    /// engine's control thread: a file that never gets there is an error after the limit.
    #[test]
    fn a_header_that_never_comes_is_an_error_within_the_limit() {
        let (reader, mut writer) = std::io::pipe().unwrap();
        let started = std::time::Instant::now();
        let limit = Duration::from_millis(200);
        let Err(e) = header_within(reader, limit) else {
            panic!("a silent pipe gave a header")
        };
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(2));
        // The reading thread ends with the pipe; nothing waits for it.
        drop(writer.write_all(b"x"));
        drop(writer);

        let (reader, mut writer) = std::io::pipe().unwrap();
        writer
            .write_all(b"YUV4MPEG2 W320 H180 F24:1\nFRAME\n")
            .unwrap();
        let (mut out, header) = header_within(reader, limit).unwrap();
        assert_eq!(header, (320, 180, (24, 1)));
        let mut rest = [0; 6];
        out.read_exact(&mut rest).unwrap();
        assert_eq!(&rest, b"FRAME\n");
    }

    /// The real ffmpeg: a 2 s test file, opened at 0.5 s, then a seek to 1.5 s.
    #[tokio::test(flavor = "local")]
    async fn real_ffmpeg_decodes_timestamped_nv12_and_pcm_and_seeks() {
        let spawner: Spawner = Rc::new(spawn_system);
        let env = |key: &str| std::env::var_os(key);
        let tools = detect(&spawner, find_candidates(&env, cfg!(windows))).await;
        let Some(ffmpeg) = tools.ffmpeg else {
            eprintln!("skipped: no ffmpeg on this computer");
            return;
        };
        let dir = TempFolder::new();
        let file = dir.path().join("clip.mkv");
        let mut args = strings(["-hide_banner", "-loglevel", "error", "-nostdin", "-y"]);
        args.extend(strings([
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=320x180:r=24:d=2",
        ]));
        args.extend(strings(["-f", "lavfi", "-i", "sine=d=2:sample_rate=44100"]));
        args.push(file.to_string_lossy().into_owned());
        let made = run(&spawner, &ffmpeg, &args, Duration::from_secs(60), 1 << 20).await;
        assert_eq!(made.code, Some(0), "{}", made.stderr);
        let request = DecodeRequest {
            ffmpeg,
            path: file,
            start_sec: 0.5,
            sound: true,
            picture: true,
        };
        let factory = decoder_factory();
        let thread = std::thread::spawn(move || {
            let mut decoder = factory(&request).unwrap();
            assert_eq!(decoder.picture_format(), Some((320, 180, 24.0)));
            let first = decoder.read_picture().unwrap().unwrap();
            assert_eq!((first.at_sec, first.width, first.height), (0.5, 320, 180));
            assert_eq!(first.data.len(), 320 * 180 * 3 / 2);
            let mut pictures = 1;
            while decoder.read_picture().unwrap().is_some() {
                pictures += 1;
            }
            assert!(
                (34..=38).contains(&pictures),
                "{pictures} pictures in 1.5 s"
            );
            let sound = decoder.read_pcm(4800).unwrap().unwrap();
            assert_eq!((sound.at_sec, sound.samples.len()), (0.5, 9600));
            assert!(sound.samples.iter().any(|s| *s != 0), "the sine is there");
            let next = decoder.read_pcm(4800).unwrap().unwrap();
            assert!((next.at_sec - 0.6).abs() < 1e-9);
            decoder.seek(1.5).unwrap();
            assert_eq!(decoder.read_picture().unwrap().unwrap().at_sec, 1.5);
            assert_eq!(decoder.read_pcm(10).unwrap().unwrap().at_sec, 1.5);
        });
        thread.join().unwrap();
    }

    /// Raw PCM has no times. A sound track that starts after the read position (here 0.5 s after
    /// the picture, as in many TS and MKV files) must still be stamped where it plays.
    #[tokio::test(flavor = "local")]
    async fn sound_that_starts_after_the_picture_keeps_its_place() {
        let spawner: Spawner = Rc::new(spawn_system);
        let env = |key: &str| std::env::var_os(key);
        let tools = detect(&spawner, find_candidates(&env, cfg!(windows))).await;
        let Some(ffmpeg) = tools.ffmpeg else {
            eprintln!("skipped: no ffmpeg on this computer");
            return;
        };
        let dir = TempFolder::new();
        let file = dir.path().join("late-sound.mkv");
        let mut args = strings(["-hide_banner", "-loglevel", "error", "-nostdin", "-y"]);
        args.extend(strings(["-f", "lavfi", "-i", "testsrc2=s=64x36:r=24:d=2"]));
        args.extend(strings(["-itsoffset", "0.5", "-f", "lavfi", "-i"]));
        args.push("sine=d=2:sample_rate=48000".into());
        args.extend(strings(["-c:v", "mpeg4", "-c:a", "aac"]));
        args.push(file.to_string_lossy().into_owned());
        let made = run(&spawner, &ffmpeg, &args, Duration::from_secs(60), 1 << 20).await;
        assert_eq!(made.code, Some(0), "{}", made.stderr);
        let request = DecodeRequest {
            ffmpeg,
            path: file,
            start_sec: 0.0,
            sound: true,
            picture: false,
        };
        let thread = std::thread::spawn(move || {
            let mut decoder = FfmpegDecoder::open(&request).unwrap();
            while let Some(chunk) = decoder.read_pcm(4800).unwrap() {
                let loud = chunk.samples.iter().position(|s| s.unsigned_abs() > 50);
                if let Some(i) = loud {
                    return chunk.at_sec + (i / 2) as f64 / f64::from(PCM_RATE);
                }
            }
            panic!("no sound decoded");
        });
        let heard = thread.join().unwrap();
        assert!(
            (heard - 0.5).abs() < 0.03,
            "the sound starts at {heard:.3} s"
        );
    }

    /// The engine opens and seeks on a player's thread, reads on another one, and the first may be
    /// gone long before the film ends. The parent death signal of Linux must not notice.
    #[tokio::test(flavor = "local")]
    async fn a_film_is_read_to_its_end_after_the_opening_thread_is_gone() {
        let spawner: Spawner = Rc::new(spawn_system);
        let env = |key: &str| std::env::var_os(key);
        let tools = detect(&spawner, find_candidates(&env, cfg!(windows))).await;
        let Some(ffmpeg) = tools.ffmpeg else {
            eprintln!("skipped: no ffmpeg on this computer");
            return;
        };
        let dir = TempFolder::new();
        // To ffmpeg this must be nothing but a name.
        let file = dir.path().join(if cfg!(windows) {
            "-i %03d.mkv"
        } else {
            "concat:a|b -i %03d.mkv"
        });
        let mut args = strings(["-hide_banner", "-loglevel", "error", "-nostdin", "-y"]);
        args.extend(strings([
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=640x360:r=25:d=4",
        ]));
        args.extend(strings(["-f", "lavfi", "-i", "sine=d=4:sample_rate=48000"]));
        args.push(file.to_string_lossy().into_owned());
        let made = run(&spawner, &ffmpeg, &args, Duration::from_secs(60), 1 << 20).await;
        assert_eq!(made.code, Some(0), "{}", made.stderr);
        let request = DecodeRequest {
            ffmpeg,
            path: file,
            start_sec: 1.0,
            sound: true,
            picture: true,
        };
        // 3 s of pictures are 26 MB, far more than the pipe and the reader hold.
        let mut decoder = std::thread::spawn(move || FfmpegDecoder::open(&request).unwrap())
            .join()
            .unwrap();
        std::thread::sleep(Duration::from_millis(500));
        let mut pictures = 0;
        while decoder.read_picture().unwrap().is_some() {
            pictures += 1;
        }
        assert!((74..=76).contains(&pictures), "{pictures} pictures in 3 s");
        let mut samples = 0;
        while let Some(chunk) = decoder.read_pcm(4800).unwrap() {
            samples += chunk.samples.len() / 2;
        }
        assert!((143_000..=146_000).contains(&samples), "{samples} samples");
    }

    #[test]
    fn the_factory_and_the_decoder_cross_threads() {
        fn shared<T: Send + Sync>(_: &T) {}
        fn sent<T: Send>() {}
        shared(&decoder_factory());
        sent::<FfmpegDecoder>();
    }

    /// The factory is core's contract type, so engine needs no dependency on media. Without
    /// ffmpeg it still refuses an ffmpeg that is not named by its full path, before starting it.
    #[test]
    fn the_factory_is_the_contract_of_core() {
        let factory: farscreen_core::DecoderFactory = decoder_factory();
        let request = DecodeRequest {
            ffmpeg: "ffmpeg.exe".into(),
            path: std::env::temp_dir().join("none.mkv"),
            start_sec: 0.0,
            sound: true,
            picture: false,
        };
        let Err(error) = factory(&request) else {
            panic!("a bare program name was started")
        };
        assert_eq!(error.to_string(), "ffmpeg is started by its full path only");
        assert_eq!((PCM_RATE, PCM_CHANNELS), (48_000, 2));
    }
}
