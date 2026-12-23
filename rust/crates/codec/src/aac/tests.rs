use super::*;
use std::sync::Arc;

pub(super) const START: MediaTime = MediaTime(5_000_000_000);

/// A short burst of noise at `at`, silence before and after.
pub(super) fn click(at: usize, pairs: usize) -> Vec<i16> {
    let mut seed = 1u32;
    (0..pairs * 2)
        .map(|n| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            let loud = (at..at + 400).contains(&(n / 2));
            if loud { (seed >> 16) as i16 / 4 } else { 0 }
        })
        .collect()
}

pub(super) fn blocks(sound: &[i16], pairs: usize, rate: u32) -> Vec<PcmBlock> {
    sound
        .chunks(pairs * 2)
        .enumerate()
        .map(|(n, samples)| PcmBlock {
            samples: Arc::from(samples),
            first_frame: (n * pairs) as u64,
            silent: false,
            captured: MediaTime(START.0 + (n * pairs) as i64 * 10_000_000 / i64::from(rate)),
        })
        .collect()
}

pub(super) fn encode(encoder: &mut AacEncoder, blocks: &[PcmBlock]) -> Vec<AacFrame> {
    let mut frames: Vec<_> = (blocks.iter())
        .flat_map(|block| encoder.encode(block).unwrap())
        .collect();
    frames.extend(encoder.finish().unwrap());
    frames
}

#[test]
fn makes_frames_at_every_rate() {
    for rate in [44_100, 48_000] {
        for kbps in [64, 96, 130, 192, 320] {
            let mut encoder = AacEncoder::new(rate, kbps).unwrap();
            // Noise all the time, so that the encoder needs its bits.
            let sound: Vec<i16> = click(0, 400).repeat(120);
            let frames = encode(&mut encoder, &blocks(&sound, 480, rate));
            let wanted = 48_000 / i64::from(AAC_FRAME) + 1;
            assert!(
                (frames.len() as i64 - wanted).abs() <= 2,
                "{}",
                frames.len()
            );
            let bytes: usize = frames.iter().map(|frame| frame.data.len()).sum();
            let seconds = 48_000.0 / f64::from(rate);
            let measured = bytes as f64 * 8.0 / 1000.0 / seconds;
            let asked = f64::from(nearest_bitrate(kbps));
            println!("{rate} Hz, {kbps} kbit/s: {measured:.0} kbit/s");
            assert!(
                (measured / asked - 1.0).abs() < 0.25,
                "{measured} of {asked}"
            );
        }
    }
    assert!(AacEncoder::new(32_000, 128).is_err());
}

#[test]
fn frames_follow_each_other_without_a_hole() {
    let mut encoder = AacEncoder::new(48_000, 128).unwrap();
    let mut blocks = blocks(&click(100, 48_000), 480, 48_000);
    blocks.remove(50); // 10 ms were lost.
    let frames = encode(&mut encoder, &blocks);
    assert_eq!(frames[0].captured, START);
    for pair in frames.windows(2) {
        let step = pair[1].captured.0 - pair[0].captured.0;
        assert!((step - 213_333).abs() <= 2, "{step}");
    }
    let end = START.0 + 10_000_000;
    let last = frames.last().unwrap().captured.0;
    assert!(last < end && last > end - 3 * 213_334, "{}", end - last);
}

#[test]
fn times_jump_after_a_long_gap() {
    let mut encoder = AacEncoder::new(48_000, 128).unwrap();
    let mut blocks = blocks(&click(100, 48_000 * 4), 480, 48_000);
    blocks.drain(100..300);
    let frames = encode(&mut encoder, &blocks);
    let jumps = frames
        .windows(2)
        .filter(|pair| pair[1].captured.0 - pair[0].captured.0 > 1_000_000);
    assert_eq!(jumps.count(), 1);
    let after = START.0 + 30_000_000;
    assert!(frames.iter().any(|frame| frame.captured.0 == after));
}

#[test]
fn starts_again_after_a_reset() {
    let mut encoder = AacEncoder::new(48_000, 128).unwrap();
    let sound = blocks(&click(100, 9600), 480, 48_000);
    let first = encode(&mut encoder, &sound);
    for block in &sound[..7] {
        encoder.encode(block).unwrap();
    }
    encoder.reset().unwrap();
    let second = encode(&mut encoder, &sound);
    let times = |frames: &[AacFrame]| frames.iter().map(|f| f.captured).collect::<Vec<_>>();
    assert_eq!(times(&first), times(&second));
    assert!(!first.is_empty());
}

#[test]
fn can_move_to_another_thread() {
    let mut encoder = AacEncoder::new(48_000, 128).unwrap();
    let sound = blocks(&click(100, 9600), 480, 48_000);
    encoder.encode(&sound[0]).unwrap();
    let frames = std::thread::spawn(move || encode(&mut encoder, &sound[1..]).len());
    assert!(frames.join().unwrap() >= 9);
}

/// ADTS headers, as MPEG-TS needs them.
fn adts(frames: &[AacFrame], rate: u32) -> Vec<u8> {
    let index: u8 = if rate == 48_000 { 3 } else { 4 };
    let mut out = Vec::new();
    for frame in frames {
        let length = frame.data.len() + 7;
        out.extend([
            0xff,
            0xf1,
            (1 << 6) | (index << 2),
            (2 << 6) | (length >> 11) as u8,
            (length >> 3) as u8,
            ((length as u8 & 7) << 5) | 0x1f,
            0xfc,
        ]);
        out.extend_from_slice(&frame.data);
    }
    out
}

fn run(program: &str, arguments: &[&str]) -> Vec<u8> {
    let output = std::process::Command::new(program)
        .args(arguments)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{program} {arguments:?}: {text}");
    output.stdout
}

/// Decodes what was encoded and looks where the click is: the time of the frames must say where
/// their sound belongs.
#[test]
#[ignore = "needs ffmpeg"]
fn sound_keeps_its_time() {
    let folder = farscreen_core::testing::TempFolder::new();
    for rate in [44_100, 48_000] {
        let at = 24_000;
        let mut encoder = AacEncoder::new(rate, 128).unwrap();
        let frames = encode(
            &mut encoder,
            &blocks(&click(at, rate as usize * 2), 441, rate),
        );
        let path = folder.path().join(format!("{rate}.aac"));
        std::fs::write(&path, adts(&frames, rate)).unwrap();
        let text = path.to_string_lossy();
        let probe = run(
            "ffprobe",
            &[
                "-v",
                "error",
                "-show_entries",
                "stream=codec_name,profile,sample_rate,channels",
                &text,
            ],
        );
        let probe = String::from_utf8_lossy(&probe);
        assert!(
            probe.contains("codec_name=aac") && probe.contains("profile=LC"),
            "{probe}"
        );
        assert!(probe.contains(&format!("sample_rate={rate}")) && probe.contains("channels=2"));
        let raw = ["-v", "error", "-i", &text, "-f", "f32le", "-ac", "1", "-"];
        let decoded: Vec<f32> = (run("ffmpeg", &raw).as_chunks::<4>().0.iter())
            .map(|b| f32::from_le_bytes(*b))
            .collect();
        #[cfg(windows)]
        let by_system = {
            let reader = crate::FileReader::open(&path, crate::Wanted::ALL).unwrap();
            let mut by_system = Vec::new();
            while let crate::Next::Ready(sound) = reader.sound(Duration::from_secs(5)).unwrap() {
                by_system.extend(sound.samples.chunks(2).map(|pair| pair[0]));
            }
            by_system
        };
        // Only ffmpeg reads files here.
        #[cfg(target_os = "linux")]
        let by_system: Vec<f32> = Vec::new();
        let onset = |sound: &[f32]| {
            let loudest = sound.iter().fold(0f32, |a, b| a.max(b.abs()));
            sound.iter().position(|s| s.abs() > loudest / 4.0)
        };
        println!(
            "{rate} Hz: {} frames, click at {at}, ffmpeg hears it at {:?} of {}, the system at {:?} of {}",
            frames.len(),
            onset(&decoded),
            decoded.len(),
            onset(&by_system),
            by_system.len()
        );
        let loudest = decoded.iter().fold(0f32, |a, b| a.max(b.abs()));
        let found = decoded
            .iter()
            .position(|s| s.abs() > loudest / 4.0)
            .unwrap();
        // The decoder begins with the first frame, whose time is that of its first sample.
        let first = frames[0].captured;
        let ticks = (found as i64) * 10_000_000 / i64::from(rate);
        let heard = MediaTime(first.0 + ticks);
        let sent = MediaTime(START.0 + at as i64 * 10_000_000 / i64::from(rate));
        let off_ms = (heard.0 - sent.0) as f64 / 10_000.0;
        println!("{rate} Hz: click heard {off_ms:+.2} ms from where it was");
        assert!(off_ms.abs() < 1.5, "{off_ms} ms");
        let more = decoded.len() as i64 - i64::from(rate) * 2;
        assert!((0..1024).contains(&more), "{more} samples more");
    }
}

/// Where a decoder hears a click, compared to where it was: the best match over all shifts.
#[cfg(target_os = "linux")]
pub(super) fn onset_error(encoder: &mut AacEncoder, rate: u32) -> i64 {
    let folder = farscreen_core::testing::TempFolder::new();
    let sound = click(24_000, 48_000);
    let frames = encode(encoder, &blocks(&sound, 441, rate));
    assert_eq!(frames[0].captured, START);
    let path = folder.path().join("click.aac");
    std::fs::write(&path, adts(&frames, rate)).unwrap();
    let text = path.to_string_lossy();
    let raw = ["-v", "error", "-i", &text, "-f", "f32le", "-"];
    let decoded: Vec<f32> = (run("ffmpeg", &raw).as_chunks::<4>().0.iter())
        .map(|b| f32::from_le_bytes(*b))
        .collect();
    let match_at = |shift: i64| -> f32 {
        let pairs = (24_000..24_400i64).map(|n| {
            let heard = decoded[(n + shift) as usize * 2];
            heard * f32::from(sound[n as usize * 2])
        });
        pairs.sum()
    };
    (-3000..3000)
        .max_by(|a, b| match_at(*a).total_cmp(&match_at(*b)))
        .unwrap()
}
