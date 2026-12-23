use std::fs;
use std::path::PathBuf;
#[cfg(windows)]
use std::process::Command;
use std::time::Instant;

use crossbeam_channel::{Receiver, unbounded};
use farscreen_core::testing::TempFolder;

use super::shared::Lane;
#[cfg(windows)]
use super::source_reader::Answered;
use super::worker::{Answer, OpenSource, Reading, Source, run};
use super::*;
use crate::CodecError;

const WAIT: Duration = Duration::from_secs(10);

fn ms(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

fn all<T>(next: impl Fn() -> Result<Next<T>>) -> Vec<T> {
    let mut items = Vec::new();
    loop {
        match next().unwrap() {
            Next::Ready(item) => items.push(item),
            Next::NotYet => panic!("no answer after {} items", items.len()),
            Next::End => return items,
        }
    }
}

#[test]
fn readers_can_be_shared_between_threads() {
    fn shareable<T: Send + Sync>() {}
    shareable::<FileReader>();
    shareable::<Sound>();
    shareable::<Picture>();
}

// ---- without Windows ----------------------------------------------------------------------------

/// 100 pictures of 100 ms, with a key picture every second, to which a seek goes back. Hangs where
/// it is told to.
struct Fake {
    next: u64,
    hang: Option<Hang>,
    release: Receiver<()>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Hang {
    /// The answer number never comes.
    Answer(u64),
    /// The call itself does not return until the test lets go.
    Seek,
}

const FORMAT: PictureFormat = PictureFormat {
    width: 2,
    height: 2,
    pixel_shape: (1, 1),
    matrix: ColorMatrix::Bt709,
    full_range: false,
    frames_per_second: Some(10.0),
};

impl Source for Fake {
    fn duration(&self) -> Option<Duration> {
        Some(ms(10_000))
    }

    fn seek(&mut self, to: Duration) -> Result<()> {
        if self.hang == Some(Hang::Seek) {
            let _ = self.release.recv();
        }
        self.next = to.as_secs() * 10;
        Ok(())
    }

    fn request(&mut self, _lane: Lane) -> Result<Option<Answer>> {
        if self.hang == Some(Hang::Answer(self.next)) {
            return Ok(None);
        }
        let time = ms(self.next * 100);
        self.next += 1;
        Ok(Some(match self.next {
            ..=100 => Answer::Picture(Picture {
                time,
                format: FORMAT,
                data: Bytes::new(),
            }),
            _ => Answer::End,
        }))
    }

    #[cfg(windows)]
    fn answer(&mut self, _message: Answered) -> Option<(Lane, Result<Answer>)> {
        None
    }
}

/// The reader, and what ends a hanging seek when it is dropped.
fn fake(hang: Option<Hang>) -> (Result<FileReader>, crossbeam_channel::Sender<()>) {
    let shared = Arc::new(Shared::new(ms(200)));
    let (keep, release) = unbounded();
    run(shared.clone(), move |shared, inbox, _outbox| {
        let source = Box::new(Fake {
            next: 0,
            hang,
            release,
        });
        let (sound, picture) = (Some(Track::Missing), None);
        let open = OpenSource {
            source,
            sound,
            picture,
        };
        Reading::new(shared, &inbox, open).run().map(drop)
    })
    .unwrap();
    (FileReader::when_open(shared), keep)
}

#[test]
fn a_seek_begins_with_the_picture_shown_there() {
    let reader = fake(None).0.unwrap();
    let times = |count: usize| -> Vec<u128> {
        (0..count)
            .map(|_| match reader.picture(WAIT).unwrap() {
                Next::Ready(picture) => picture.time.as_millis(),
                other => panic!("{other:?}"),
            })
            .collect()
    };
    assert_eq!(times(3), [0, 100, 200]);
    reader.seek(ms(4_250));
    assert_eq!(times(3), [4200, 4300, 4400]);
    reader.seek(ms(7_000));
    reader.seek(ms(1_300));
    assert_eq!(times(2), [1300, 1400]);
    // Past the end, the last picture stays.
    reader.seek(ms(60_000));
    assert_eq!(times(1), [9900]);
    assert_eq!(reader.picture(WAIT).unwrap(), Next::End);
    reader.seek(ms(9_950));
    assert_eq!(times(1), [9900]);
    assert_eq!(reader.picture(WAIT).unwrap(), Next::End);
    assert_eq!(reader.sound(WAIT).unwrap(), Next::End);
    reader.seek(Duration::ZERO);
    assert_eq!(times(1), [0]);
}

#[test]
fn a_missing_answer_is_an_error_and_not_a_wait() {
    let began = Instant::now();
    assert!(matches!(
        fake(Some(Hang::Answer(0))).0,
        Err(CodecError::NoAnswer)
    ));
    let reader = fake(Some(Hang::Answer(5))).0.unwrap();
    for _ in 0..5 {
        assert!(matches!(reader.picture(WAIT), Ok(Next::Ready(_))));
    }
    assert!(matches!(reader.picture(ms(10)), Ok(Next::NotYet)));
    for _ in 0..2 {
        assert!(matches!(reader.picture(WAIT), Err(CodecError::NoAnswer)));
    }
    assert!(began.elapsed() < ms(2000));
}

#[test]
fn a_call_that_never_returns_is_an_error_too() {
    let (reader, keep) = fake(Some(Hang::Seek));
    let reader = reader.unwrap();
    reader.seek(ms(100));
    assert!(matches!(reader.picture(WAIT), Err(CodecError::NoAnswer)));
    let began = Instant::now();
    drop(reader);
    assert!(began.elapsed() < ms(50));
    drop(keep);
}

#[test]
fn the_thread_ends_with_its_reader() {
    let reader = fake(None).0.unwrap();
    let shared = Arc::downgrade(&reader.shared);
    drop(reader);
    let began = Instant::now();
    while shared.strong_count() > 0 {
        assert!(began.elapsed() < WAIT);
        std::thread::sleep(ms(1));
    }
}

#[test]
fn a_crash_is_reported() {
    let shared = Arc::new(Shared::new(LIMIT));
    run(shared.clone(), |_, _, _| panic!("on purpose")).unwrap();
    assert!(matches!(
        FileReader::when_open(shared),
        Err(CodecError::Crashed)
    ));
}

// ---- files made here ----------------------------------------------------------------------------

/// Stereo with 16 bits. The left side counts the frames.
fn wav(rate: u32, frames: u32) -> Vec<u8> {
    let mut file = Vec::from(*b"RIFF");
    file.extend((36 + frames * 4).to_le_bytes());
    file.extend(b"WAVEfmt \x10\0\0\0\x01\0\x02\0");
    file.extend(rate.to_le_bytes());
    file.extend((rate * 4).to_le_bytes());
    file.extend(b"\x04\0\x10\0data");
    file.extend((frames * 4).to_le_bytes());
    for n in 0..frames {
        file.extend(((n % 30_000) as i16).to_le_bytes());
        file.extend([0, 0]);
    }
    file
}

#[cfg(windows)]
fn left(sound: &Sound, at: usize) -> u64 {
    (sound.samples[at * 2] * 32_768.0).round() as u64
}

#[cfg(windows)]
#[test]
fn a_wav_file_comes_back_exactly() {
    let folder = TempFolder::new();
    // Names with a meaning in addresses, and a wrong extension.
    for name in ["plain.wav", "50% #1 ä&?.wav".trim_matches('?'), "wrong.bin"] {
        let path = folder.path().join(name.replace('?', ""));
        fs::write(&path, wav(44_100, 44_100 * 3)).unwrap();
        let reader = match FileReader::open(&path, Wanted::ALL) {
            Ok(reader) => reader,
            Err(err) => panic!("{name}: {err}"),
        };
        let info = reader.info();
        assert_eq!(info.sound.ready().unwrap().sample_rate, 44_100);
        assert_eq!(info.picture, Track::Missing);
        assert!(info.is_playable());
        assert_eq!(info.duration, Some(Duration::from_secs(3)));
        let sound = all(|| reader.sound(WAIT));
        let mut frame = 0;
        for piece in &sound {
            assert_eq!(piece.time, sound::duration(frame, 44_100));
            assert_eq!(left(piece, 0), frame as u64 % 30_000);
            frame += piece.samples.len() / 2;
        }
        assert_eq!(frame, 44_100 * 3);

        for at in [1.5, 0.25, 2.999, 0.0] {
            reader.seek(Duration::from_secs_f64(at));
            let Next::Ready(piece) = reader.sound(WAIT).unwrap() else {
                panic!("nothing at {at} s");
            };
            let off = piece.time.as_secs_f64() - at;
            assert!((0.0..0.000_1).contains(&off), "{off}");
            let frame = (piece.time.as_secs_f64() * 44_100.0).round() as u64;
            assert!(left(&piece, 0).abs_diff(frame % 30_000) <= 1);
        }
    }
}

#[test]
fn bad_files_are_refused_with_a_reason() {
    let folder = TempFolder::new();
    let missing = FileReader::probe(&folder.path().join("missing.mp3"));
    assert!(matches!(missing, Err(CodecError::File(_))), "{missing:?}");
    let web = FileReader::probe(&PathBuf::from("http://127.0.0.1:9/a.mp3"));
    assert!(matches!(web, Err(CodecError::File(_))), "{web:?}");
    for (name, content) in [
        ("empty.mp4", &b""[..]),
        ("text.mkv", &[b'x'; 5000]),
        ("broken.aiff", b"FORM\0\0\0\0AIFFCOMM"),
    ] {
        let path = folder.path().join(name);
        fs::write(&path, content).unwrap();
        let result = FileReader::probe(&path);
        assert!(
            matches!(result, Err(CodecError::Unsupported(_))),
            "{name}: {result:?}"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn only_aiff_is_read_without_ffmpeg() {
    let folder = TempFolder::new();
    let path = folder.path().join("a.wav");
    let wav = wav(44_100, 44_100);
    fs::write(&path, &wav).unwrap();
    let refused = FileReader::probe(&path);
    assert!(
        matches!(refused, Err(CodecError::Unsupported(_))),
        "{refused:?}"
    );

    // The same sound, with the bytes in the order of AIFF-C "sowt".
    let sound = &wav[44..];
    let mut body = Vec::from(*b"AIFCCOMM\0\0\0\x18\0\x02");
    body.extend(44_100u32.to_be_bytes());
    body.extend(b"\0\x10\x40\x0e\xac\x44\0\0\0\0\0\0sowt\0\0SSND");
    body.extend((sound.len() as u32 + 8).to_be_bytes());
    body.extend([0; 8]);
    body.extend(sound);
    let mut file = Vec::from(*b"FORM");
    file.extend((body.len() as u32).to_be_bytes());
    file.extend(body);
    let path = folder.path().join("a.bin");
    fs::write(&path, file).unwrap();
    let reader = FileReader::open(&path, Wanted::ALL).unwrap();
    assert!(reader.info().is_playable());
    assert_eq!(reader.info().duration, Some(ms(1000)));
    let pieces = all(|| reader.sound(WAIT));
    let samples: Vec<f32> = pieces.iter().flat_map(|p| p.samples.clone()).collect();
    assert_eq!(samples.len(), 44_100 * 2);
    assert_eq!(samples[2000], 1000.0 / 32_768.0);
    reader.seek(ms(500));
    let Next::Ready(piece) = reader.sound(WAIT).unwrap() else {
        panic!("nothing at 500 ms");
    };
    // To the frame.
    assert!(piece.time - ms(500) < Duration::from_micros(100));
    let first = (piece.samples[0] * 32_768.0).round() as u32;
    assert!((22_050..=22_051).contains(&first), "{first}");
    assert_eq!(reader.picture(WAIT).unwrap(), Next::End);
}

// ---- files made by ffmpeg -----------------------------------------------------------------------

#[cfg(windows)]
const SECONDS: f64 = 6.0;
/// Until here the picture is black and there is no sound, then it is white with a tone.
#[cfg(windows)]
const CHANGE: f64 = 3.0;

#[cfg(windows)]
fn ffmpeg(arguments: &[&str]) {
    let output = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(arguments)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{arguments:?}: {text}");
}

/// A file of 6 s with the given arguments for the codecs.
#[cfg(windows)]
fn make(folder: &TempFolder, name: &str, codecs: &str, picture: bool) -> PathBuf {
    let path = folder.path().join(name);
    let sound = format!(
        "sine=f=1000:r=48000:d={SECONDS},volume=0.008:enable='gte(t,{CHANGE})',\
         volume=0:enable='lt(t,{CHANGE})',aformat=channel_layouts=stereo"
    );
    let film = format!(
        "color=c=black:s=320x180:r=30:d={SECONDS},\
         drawbox=c=white:t=fill:enable='gte(t,{CHANGE})',format=yuv420p"
    );
    let mut arguments = vec!["-f", "lavfi", "-i", &sound];
    if picture {
        arguments.extend(["-f", "lavfi", "-i", &film]);
    }
    let text = path.to_string_lossy();
    arguments.extend(codecs.split_whitespace());
    arguments.push(&text);
    ffmpeg(&arguments);
    path
}

/// When the tone begins and how loud it is.
#[cfg(windows)]
fn onset(sound: &[Sound]) -> (f64, f32) {
    let loudest = (sound.iter().flat_map(|piece| &piece.samples)).fold(0f32, |a, b| a.max(b.abs()));
    for piece in sound {
        let found = piece.samples.iter().position(|s| s.abs() > loudest / 2.0);
        if let Some(at) = found {
            let time = piece.time + sound::duration(at / 2, piece.sample_rate);
            return (time.as_secs_f64(), loudest);
        }
    }
    (f64::NAN, loudest)
}

#[cfg(windows)]
fn white(picture: &Picture) -> bool {
    let format = picture.format;
    let luma = (format.width * format.height) as usize;
    assert_eq!(picture.data.len(), luma * 3 / 2);
    let sum: u64 = picture.data[..luma].iter().map(|v| u64::from(*v)).sum();
    sum / luma as u64 > 128
}

/// Reads sound and pictures as a player would, so that neither waits for the other.
#[cfg(windows)]
fn read_all(reader: &FileReader) -> (Vec<Sound>, Vec<Picture>) {
    std::thread::scope(|scope| {
        let sound = scope.spawn(|| all(|| reader.sound(WAIT)));
        let pictures = all(|| reader.picture(WAIT));
        (sound.join().unwrap(), pictures)
    })
}

/// Where the tone of [`make`] begins: the filter switches in blocks of 1024 samples.
#[cfg(windows)]
const TONE: f64 = 3.008;

/// Reads the file from the start and from 2.5 s on. Returns what is wrong. `seek_error` is how
/// far a seek may miss its place.
#[cfg(windows)]
fn check(
    path: &std::path::Path,
    picture: bool,
    seek_error: f64,
) -> std::result::Result<String, String> {
    let began = Instant::now();
    let reader = FileReader::open(path, Wanted::ALL).map_err(|err| err.to_string())?;
    let opened = began.elapsed();
    let info = *reader.info();
    if !info.is_playable() || info.picture.ready().is_some() != picture {
        return Err(format!("{info:?}"));
    }
    let mut report = String::new();
    let mut problems = Vec::new();
    let mut first_tone = TONE;
    for from in [0.0, 2.5] {
        if from > 0.0 {
            reader.seek(Duration::from_secs_f64(from));
        }
        let (sound, pictures) = read_all(&reader);
        let (Some(first), Some(last)) = (sound.first(), sound.last()) else {
            return Err(format!("no sound from {from} s"));
        };
        let length: Duration = sound.iter().map(Sound::duration).sum();
        let end = (last.time + last.duration()).as_secs_f64();
        let start = first.time.as_secs_f64();
        let (tone, loud) = onset(&sound);
        report += &format!(
            " | {start:.3}..{end:.3} s, {:.3} s, tone {tone:.3} at {loud:.4}",
            length.as_secs_f64()
        );
        let near = |value: f64, wanted: f64, by: f64| (value - wanted).abs() <= by;
        // Encoders add up to 60 ms of silence at the start.
        let tone_is_right = match from {
            0.0 => near(tone, TONE, 0.06),
            _ => near(tone, first_tone, seek_error),
        };
        first_tone = tone;
        if !near(start, from, 0.1)
            || !near(end, SECONDS, 0.1)
            || !near(length.as_secs_f64(), SECONDS - from, 0.1)
            || !tone_is_right
            // Of 5.1 sound, the front channels are lowered by 10 dB.
            || !(0.000_15..0.002).contains(&loud)
        {
            problems.push(format!("sound from {from}"));
        }
        if picture {
            let time = |picture: &Picture| picture.time.as_secs_f64();
            let change = pictures.iter().find(|p| white(p)).map_or(f64::NAN, time);
            let start = pictures.first().map_or(f64::NAN, time);
            report += &format!(
                ", {} pictures from {start:.3}, white {change:.3}",
                pictures.len()
            );
            let wanted = ((SECONDS - from) * 30.0) as i64;
            if (pictures.len() as i64 - wanted).abs() > 2
                || !near(start, from, 0.04)
                || !near(change, CHANGE, 0.04)
                || !pictures.windows(2).all(|pair| pair[0].time < pair[1].time)
            {
                problems.push(format!("pictures from {from}"));
            }
        }
    }
    let total = began.elapsed();
    let duration = info.duration.map_or(f64::NAN, |d| d.as_secs_f64());
    let text = format!("open {opened:.0?}, all {total:.0?}, duration {duration:.3}{report}");
    if problems.is_empty() {
        Ok(text)
    } else {
        Err(format!("{problems:?}: {text}"))
    }
}

/// The files of section 5.2 in ARCHITECTURE.md.
#[cfg(windows)]
#[test]
#[ignore = "needs ffmpeg and the codecs of the Microsoft Store"]
fn the_files_people_have_decode_to_the_right_length() {
    const X264: &str = "-c:v libx264 -preset ultrafast -g 60";
    let folder = TempFolder::new();
    let sound = [
        ("a.mp3", "-c:a libmp3lame"),
        ("a.aac", "-c:a aac"),
        ("a.m4a", "-c:a aac"),
        ("a.flac", "-c:a flac"),
        ("a.wav", "-c:a pcm_s16le"),
        ("alac.m4a", "-c:a alac"),
        ("a.ogg", "-c:a libvorbis"),
        ("a.ac3", "-c:a ac3"),
        ("a.wma", "-c:a wmav2"),
        ("a.opus", "-c:a libopus"),
        ("opus.webm", "-c:a libopus"),
        ("a.aiff", "-c:a pcm_s16be"),
        ("b.aiff", "-c:a pcm_s24be -ar 44100 -ac 1"),
        ("surround.ac3", "-c:a ac3 -af pan=5.1|FL=FL|FR=FR"),
        ("mono.mp3", "-c:a libmp3lame -ac 1 -ar 22050"),
        ("vbr.mp3", "-c:a libmp3lame -q:a 2"),
        ("24.wav", "-c:a pcm_s24le -ar 96000"),
    ];
    let film = [
        ("h264.mp4", format!("{X264} -c:a aac")),
        (
            "hevc.mp4",
            "-c:v libx265 -preset ultrafast -x265-params log-level=none -c:a aac".into(),
        ),
        ("h264ac3.mkv", format!("{X264} -c:a ac3")),
        ("h264.ts", format!("{X264} -c:a aac")),
        ("xvid.avi", "-c:v mpeg4 -c:a libmp3lame".into()),
    ];
    let files = (sound
        .iter()
        .map(|(name, codecs)| (*name, (*codecs).to_owned(), false)))
    .chain(film.into_iter().map(|(name, codecs)| (name, codecs, true)));
    let mut failed = Vec::new();
    for (name, codecs, picture) in files {
        let path = make(&folder, name, &codecs, picture);
        // Without a container, Media Foundation guesses the place from the bitrate.
        let raw = [".mp3", ".aac", ".ac3"]
            .iter()
            .any(|end| name.ends_with(end));
        let seek_error = if raw { 0.08 } else { 0.002 };
        match check(&path, picture, seek_error) {
            Ok(text) => println!("{name:13} ok     {text}"),
            Err(text) => {
                println!("{name:13} FAILED {text}");
                failed.push(name);
            }
        }
    }
    assert!(failed.is_empty(), "{failed:?}");
}

/// A codec without a usable decoder must not pass as playable. The answers are those of the
/// development laptop, which has the VP9 and AV1 extensions of the Microsoft Store.
#[cfg(windows)]
#[test]
#[ignore = "needs ffmpeg and the codec extensions of the Microsoft Store"]
fn unreadable_tracks_are_named() {
    let folder = TempFolder::new();
    for ((name, codecs), picture) in [
        (
            "vp9.webm",
            "-c:v libvpx-vp9 -deadline realtime -cpu-used 8 -c:a libopus",
        ),
        ("av1.mp4", "-c:v libsvtav1 -preset 12 -c:a aac"),
        ("theora.ogg", "-c:v libtheora -c:a libvorbis"),
        ("ffv1.mkv", "-c:v ffv1 -c:a flac"),
    ]
    .into_iter()
    // None: decodes. FFV1 in Matroska is not even listed by Windows.
    .zip([None, None, Some(Track::Unreadable), Some(Track::Missing)])
    {
        let path = make(&folder, name, codecs, true);
        let began = Instant::now();
        let info = FileReader::probe(&path);
        println!("{name}: {info:?} after {:.0?}", began.elapsed());
        assert!(began.elapsed() < Duration::from_secs(10));
        let info = info.unwrap();
        assert!(info.sound.ready().is_some(), "{name}");
        match picture {
            Some(wanted) => assert_eq!(info.picture, wanted, "{name}"),
            None => {
                let text = check(&path, true, 0.002).unwrap_or_else(|err| panic!("{name}: {err}"));
                println!("{text}");
            }
        }
    }
}

/// Phones store films lying on their side and say so in the file.
#[cfg(windows)]
#[test]
#[ignore = "needs ffmpeg"]
fn turned_films_come_upright() {
    let folder = TempFolder::new();
    let plain = folder.path().join("plain.mp4");
    let plain_text = plain.to_string_lossy();
    let source = "testsrc=s=320x180:r=30:d=1,format=yuv420p";
    ffmpeg(&["-f", "lavfi", "-i", source, "-c:v", "libx264", &plain_text]);
    for rotation in ["90", "180", "270"] {
        let turned = folder.path().join(format!("{rotation}.mp4"));
        let turned_text = turned.to_string_lossy();
        let picture = folder.path().join(format!("{rotation}.gray"));
        let picture_text = picture.to_string_lossy();
        ffmpeg(&[
            "-display_rotation",
            rotation,
            "-i",
            &plain_text,
            "-c",
            "copy",
            &turned_text,
        ]);
        let raw = ["-f", "rawvideo", "-pix_fmt", "gray"];
        ffmpeg(
            &[
                &["-i", &*turned_text, "-frames:v", "1"][..],
                &raw,
                &[&*picture_text],
            ]
            .concat(),
        );
        let wanted = fs::read(&picture).unwrap();

        let reader = FileReader::open(&turned, Wanted::ALL).unwrap();
        let Next::Ready(picture) = reader.picture(WAIT).unwrap() else {
            panic!("no picture");
        };
        let size = (picture.format.width, picture.format.height);
        assert_eq!(
            size,
            if rotation == "180" {
                (320, 180)
            } else {
                (180, 320)
            }
        );
        let luma = &picture.data[..wanted.len()];
        let differ = luma
            .iter()
            .zip(&wanted)
            .filter(|(a, b)| a.abs_diff(**b) > 24);
        let share = differ.count() as f64 / wanted.len() as f64;
        assert!(share < 0.02, "{rotation}: {share}");
    }
}
