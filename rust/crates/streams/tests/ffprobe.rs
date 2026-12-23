//! Output of every format opens in ffprobe and decodes in ffmpeg without an error. The input is a
//! real H.264 and AAC fixture made by ffmpeg (3 s, 320x180, 30 fps, key frame every second, AAC-LC
//! 48 kHz stereo).

mod common;

use bytes::Bytes;
use farscreen_core::testing::TempFolder;
use farscreen_core::{AacFrame, EncodedPicture, H264Config, MediaPacket, MediaTime};
use farscreen_streams::aac::AacConfig;
use farscreen_streams::h264::{nal_type, split_annex_b};
use farscreen_streams::hls::{HlsOptions, HlsWindow};
use farscreen_streams::packets::{Container, Item, Packager, Tracks};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

const SECOND: i64 = 10_000_000;

/// Pictures and sound of the fixture in the order of capture, starting at `origin`.
fn fixture(origin: i64) -> Vec<MediaPacket> {
    let video = common::data_file("video.h264");
    let nals = split_annex_b(&video);
    let sps = nals.iter().find(|n| nal_type(n) == 7).unwrap();
    let pps = nals.iter().find(|n| nal_type(n) == 8).unwrap();
    let config = Arc::new(H264Config {
        sps: Bytes::copy_from_slice(sps),
        pps: Bytes::copy_from_slice(pps),
        width: 320,
        height: 180,
    });
    // Access units begin with a delimiter.
    let mut units: Vec<Vec<&[u8]>> = Vec::new();
    for nal in nals {
        if nal_type(nal) == 9 || units.is_empty() {
            units.push(Vec::new());
        }
        units.last_mut().unwrap().push(nal);
    }
    let mut packets: Vec<(i64, MediaPacket)> = Vec::new();
    for (i, unit) in units.iter().enumerate() {
        let mut annex_b = Vec::new();
        for nal in unit {
            annex_b.extend_from_slice(&[0, 0, 0, 1]);
            annex_b.extend_from_slice(nal);
        }
        let at = origin + i as i64 * SECOND / 30;
        let picture = EncodedPicture {
            annex_b: annex_b.into(),
            config: config.clone(),
            key: unit.iter().any(|n| nal_type(n) == 5),
            captured: MediaTime(at),
            encoded: MediaTime(at),
        };
        packets.push((at, MediaPacket::Picture(picture)));
    }
    let sound = common::data_file("sound.aac");
    let (mut at, mut k) = (0, 0);
    while at + 7 <= sound.len() {
        assert_eq!(sound[at..at + 2], [0xff, 0xf1], "ADTS without CRC");
        let len = (usize::from(sound[at + 3] & 3) << 11)
            | (usize::from(sound[at + 4]) << 3)
            | usize::from(sound[at + 5] >> 5);
        let time = origin + k * 1024 * SECOND / 48000;
        let frame = AacFrame {
            data: Bytes::copy_from_slice(&sound[at + 7..at + len]),
            captured: MediaTime(time),
        };
        packets.push((time, MediaPacket::Sound(frame)));
        at += len;
        k += 1;
    }
    packets.sort_by_key(|p| p.0);
    packets.into_iter().map(|p| p.1).collect()
}

fn package(container: Container, video: bool) -> Vec<Item> {
    package_tracks(container, Tracks { video, audio: true })
}

/// The fixture through a packager for `tracks`; the engine sends nothing else.
fn package_tracks(container: Container, tracks: Tracks) -> Vec<Item> {
    let mut packager = Packager::new(container, tracks, AacConfig::stereo(48000));
    let mut items = Vec::new();
    for packet in fixture(123 * SECOND) {
        let wanted = match packet {
            MediaPacket::Picture(_) => tracks.video,
            MediaPacket::Sound(_) => tracks.audio,
        };
        if wanted {
            items.extend(packager.push(packet));
        }
    }
    packager.finish(&mut items);
    items
}

fn whole(items: &[Item]) -> Vec<u8> {
    let mut out = Vec::new();
    for item in items {
        match item {
            Item::Header {
                data: Some(data), ..
            } => out.extend_from_slice(data),
            Item::Header { data: None, .. } => {}
            Item::Packet(packet) => out.extend_from_slice(&packet.data),
        }
    }
    out
}

fn run(program: &str, arguments: &[&str]) -> (String, String) {
    let output = Command::new(program).args(arguments).output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(output.status.success(), "{program} {arguments:?}: {stderr}");
    (String::from_utf8_lossy(&output.stdout).into_owned(), stderr)
}

/// Streams as ffprobe sees them, after counting frames, and ffmpeg's complaints while decoding.
fn probe(path: &Path) -> String {
    let text = path.to_string_lossy();
    let entries = "stream=codec_name,profile,width,height,sample_rate,channels,nb_read_frames";
    let arguments = [
        "-v",
        "error",
        "-count_frames",
        "-show_entries",
        entries,
        &text,
    ];
    let (streams, warnings) = run("ffprobe", &arguments);
    assert!(warnings.trim().is_empty(), "ffprobe {text}: {warnings}");
    let (_, errors) = run("ffmpeg", &["-v", "error", "-i", &text, "-f", "null", "-"]);
    assert!(errors.trim().is_empty(), "ffmpeg {text}: {errors}");
    println!("{text}:\n{streams}");
    streams
}

fn frames(streams: &str) -> Vec<u32> {
    (streams.lines())
        .filter_map(|l| l.strip_prefix("nb_read_frames="))
        .map(|n| n.parse().unwrap())
        .collect()
}

fn check_both(streams: &str, pictures: std::ops::RangeInclusive<u32>) {
    assert!(
        streams.contains("codec_name=h264") && streams.contains("width=320"),
        "{streams}"
    );
    assert!(streams.contains("height=180"));
    assert!(streams.contains("codec_name=aac") && streams.contains("profile=LC"));
    assert!(streams.contains("sample_rate=48000") && streams.contains("channels=2"));
    let counted = frames(streams);
    assert!(
        counted.iter().any(|n| pictures.contains(n)),
        "pictures: {counted:?}"
    );
    assert!(
        counted.iter().any(|n| (138..=142).contains(n)),
        "sound: {counted:?}"
    );
}

#[test]
#[ignore = "needs ffprobe and ffmpeg"]
fn fragmented_mp4_over_http_opens_in_ffprobe() {
    let folder = TempFolder::new();
    let path = folder.path().join("live.mp4");
    std::fs::write(&path, whole(&package(Container::Mp4, true))).unwrap();
    check_both(&probe(&path), 90..=90);
    let sound = folder.path().join("sound.mp4");
    std::fs::write(&sound, whole(&package(Container::Mp4, false))).unwrap();
    let streams = probe(&sound);
    assert!(!streams.contains("h264") && streams.contains("codec_name=aac"));
}

#[test]
#[ignore = "needs ffprobe and ffmpeg"]
fn mpeg_ts_over_http_opens_in_ffprobe() {
    let folder = TempFolder::new();
    let path = folder.path().join("live.ts");
    std::fs::write(&path, whole(&package(Container::Ts, true))).unwrap();
    check_both(&probe(&path), 90..=90);
}

/// A single track: pictures without sound, and sound alone in MPEG-TS.
#[test]
#[ignore = "needs ffprobe and ffmpeg"]
fn single_tracks_open_in_ffprobe() {
    let folder = TempFolder::new();
    let pictures = Tracks {
        video: true,
        audio: false,
    };
    for container in [Container::Mp4, Container::Ts] {
        let path = folder.path().join(format!("pictures-{container:?}"));
        std::fs::write(&path, whole(&package_tracks(container, pictures))).unwrap();
        let streams = probe(&path);
        assert!(streams.contains("codec_name=h264"), "{streams}");
        assert!(!streams.contains("codec_name=aac"), "{streams}");
        let mut counted = frames(&streams);
        // ffprobe 4 names the one stream of a programme twice.
        counted.dedup();
        assert_eq!(counted, [90], "{container:?}");
    }
    let path = folder.path().join("sound.ts");
    std::fs::write(&path, whole(&package(Container::Ts, false))).unwrap();
    let streams = probe(&path);
    assert!(!streams.contains("h264") && streams.contains("codec_name=aac"));
    assert!(frames(&streams).iter().all(|n| (138..=142).contains(n)));
}

/// A receiver that joins late starts at the kept group of pictures: header plus everything from
/// the last start.
#[test]
#[ignore = "needs ffprobe and ffmpeg"]
fn a_late_joiner_gets_a_playable_stream() {
    let folder = TempFolder::new();
    for container in [Container::Mp4, Container::Ts] {
        let items = package(container, true);
        let header = items
            .iter()
            .find(|i| matches!(i, Item::Header { .. }))
            .unwrap();
        let last_start = (items.iter())
            .rposition(|i| matches!(i, Item::Packet(p) if p.start && p.time > 1.5))
            .unwrap();
        let mut late = vec![header.clone()];
        late.extend_from_slice(&items[last_start..]);
        let path = folder.path().join(format!("late-{container:?}"));
        std::fs::write(&path, whole(&late)).unwrap();
        let streams = probe(&path);
        assert!(frames(&streams).contains(&30), "{container:?}: {streams}");
    }
}

#[test]
#[ignore = "needs ffprobe and ffmpeg"]
fn hls_with_ts_and_fmp4_segments_opens_in_ffprobe() {
    let folder = TempFolder::new();
    for (container, fmp4) in [(Container::Ts, false), (Container::Mp4, true)] {
        let options = HlsOptions {
            segment_sec: 1.0,
            ..HlsOptions::default()
        };
        let mut window = HlsWindow::new(fmp4, options);
        for item in package(container, true) {
            match item {
                Item::Header { data, .. } => window.header(data),
                Item::Packet(packet) => drop(window.push(&packet)),
            }
        }
        // The end of the stream completes the last segment.
        window.header(None);
        let dir = folder.path().join(if fmp4 { "fmp4" } else { "ts" });
        std::fs::create_dir(&dir).unwrap();
        let playlist = window.playlist();
        for line in playlist.lines().filter(|l| !l.starts_with('#')) {
            std::fs::write(dir.join(line), window.file(line).unwrap()).unwrap();
        }
        if fmp4 {
            std::fs::write(dir.join("init.mp4"), window.file("init.mp4").unwrap()).unwrap();
        }
        assert_eq!(playlist.matches("#EXTINF:").count(), 3, "{playlist}");
        assert!(
            !playlist.contains("#EXT-X-ENDLIST"),
            "a live playlist has no end"
        );
        // Without an end ffmpeg waits for more segments of the live playlist for ever.
        let path = dir.join("index.m3u8");
        std::fs::write(&path, format!("{playlist}#EXT-X-ENDLIST\n")).unwrap();
        check_both(&probe(&path), 90..=90);
    }
}
