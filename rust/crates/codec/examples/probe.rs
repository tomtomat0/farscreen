//! Shows what can be decoded here of the given files and reads them to the end:
//! `cargo run -p farscreen-codec --example probe -- film.mkv`.
//!
//! `--seek 12.5` begins there, `--save` writes the first picture as a grey JPEG beside the file,
//! `--repeat 20` reads every file that often and shows the private memory of the process.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use farscreen_codec::{CodecError, FileReader, Next, Picture, Pixels, Wanted, jpeg};

const WAIT: Duration = Duration::from_secs(10);

struct Options {
    seek: Option<f64>,
    save: bool,
    quiet: bool,
}

fn main() {
    let (mut files, mut repeat) = (Vec::new(), 1);
    let mut options = Options {
        seek: None,
        save: false,
        quiet: false,
    };
    let mut arguments = std::env::args().skip(1);
    while let Some(argument) = arguments.next() {
        let mut number = || arguments.next().and_then(|text| text.parse().ok());
        match argument.as_str() {
            "--seek" => options.seek = number(),
            "--repeat" => repeat = number().map_or(1, |n: f64| n as usize),
            "--save" => options.save = true,
            _ => files.push(PathBuf::from(argument)),
        }
    }
    let before = private_mb();
    for round in 0..repeat {
        options.quiet = round > 0;
        for path in &files {
            if !options.quiet {
                println!("{}", path.display());
            }
            if let Err(err) = show(path, &options) {
                println!("  {err}");
            }
        }
        if repeat > 1 {
            println!("round {round}: {:.1} MB private", private_mb());
        }
    }
    if repeat > 1 {
        // The readers' threads end by themselves, shortly after.
        std::thread::sleep(Duration::from_millis(2000));
        println!("{before:.1} MB before, {:.1} MB after", private_mb());
    }
}

fn show(path: &Path, options: &Options) -> Result<(), CodecError> {
    let began = Instant::now();
    let reader = FileReader::open(path, Wanted::ALL)?;
    let say = |text: String| {
        if !options.quiet {
            println!("  {text}");
        }
    };
    say(format!("{:?} after {:.0?}", reader.info(), began.elapsed()));
    if let Some(to) = options.seek {
        reader.seek(Duration::from_secs_f64(to));
    }
    let began = Instant::now();
    let (mut pictures, mut last_picture) = (0, None);
    let (mut pairs, mut first_sound, mut sound_end) = (0, None, Duration::ZERO);
    let (mut sound_over, mut pictures_over) = (false, false);
    while !(sound_over && pictures_over) {
        match reader.sound(if pictures_over { WAIT } else { Duration::ZERO })? {
            Next::Ready(sound) => {
                first_sound.get_or_insert(sound.time);
                sound_end = sound.time + sound.duration();
                pairs += sound.samples.len() / 2;
            }
            Next::End => sound_over = true,
            Next::NotYet => {}
        }
        match reader.picture(if sound_over {
            WAIT
        } else {
            Duration::from_millis(1)
        })? {
            Next::Ready(picture) => {
                if pictures == 0 {
                    say(format!("first {picture:?} after {:.0?}", began.elapsed()));
                    if options.save {
                        let to = path.with_extension("jpg");
                        let written = std::fs::write(to, grey(&picture)?);
                        written.map_err(|err| CodecError::File(err.to_string()))?;
                    }
                }
                (pictures, last_picture) = (pictures + 1, Some(picture.time));
            }
            Next::End => pictures_over = true,
            Next::NotYet => {}
        }
    }
    let rate = reader
        .info()
        .sound
        .ready()
        .map_or(1, |sound| sound.sample_rate);
    let length = pairs as f64 / f64::from(rate);
    say(format!(
        "sound {first_sound:.3?} to {sound_end:.3?}, {length:.3} s; \
         {pictures} pictures to {last_picture:.3?}; after {:.0?}, {:.1} MB private while open",
        began.elapsed(),
        private_mb(),
    ));
    Ok(())
}

/// Brightness only.
fn grey(picture: &Picture) -> Result<bytes::Bytes, CodecError> {
    let (width, height) = (picture.format.width, picture.format.height);
    let luma = &picture.data[..(width * height) as usize];
    let data: Vec<u8> = luma.iter().flat_map(|y| [*y, *y, *y, 255]).collect();
    let pixels = Pixels {
        data: &data,
        width,
        height,
        stride: width * 4,
    };
    jpeg(pixels, (1280, 1280), 0.8)
}

#[cfg(target_os = "linux")]
fn private_mb() -> f64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let line = status
        .lines()
        .find_map(|line| line.strip_prefix("RssAnon:"));
    let kilobytes = line.and_then(|line| line.split_whitespace().next()?.parse::<f64>().ok());
    kilobytes.unwrap_or(f64::NAN) / 1024.0
}

#[cfg(windows)]
fn private_mb() -> f64 {
    use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX};
    use windows::Win32::System::Threading::GetCurrentProcess;

    let mut counters = PROCESS_MEMORY_COUNTERS_EX::default();
    let size = size_of_val(&counters) as u32;
    let pointer = (&raw mut counters).cast();
    let _ = unsafe { GetProcessMemoryInfo(GetCurrentProcess(), pointer, size) };
    counters.PrivateUsage as f64 / 1_048_576.0
}
