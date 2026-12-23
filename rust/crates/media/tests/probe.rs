//! Ported from `test/media/probe.test.ts`. The files in `data` were written by the TypeScript
//! fixtures (`test/media/fixtures.ts`); their names say which options made them.

use farscreen_media::formats::{Container, ProbeInfo};
use farscreen_media::languages::normalize_language;
use farscreen_media::probe::{Sniffed, apply_ffprobe, probe_headers, sniff};
use farscreen_media::source::BufferSource;
use farscreen_model::{ErrorCode, FarscreenError, MediaKind};
use serde_json::json;

/// Where the files seem to be; the parsers only look at the name.
const FOLDER: &str = if cfg!(windows) {
    r"C:\media\"
} else {
    "/media/"
};

fn data(name: &str) -> Vec<u8> {
    let path = format!("{}/tests/data/{name}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read(&path).unwrap_or_else(|e| panic!("{path}: {e}"))
}

fn probe(bytes: Vec<u8>, name: &str) -> Result<ProbeInfo, FarscreenError> {
    probe_headers(&BufferSource::new(bytes), &format!("{FOLDER}{name}"))
}

fn ok(file: &str, name: &str) -> ProbeInfo {
    probe(data(file), name).unwrap_or_else(|e| panic!("{file}: {e}"))
}

fn close(a: Option<f64>, b: f64, within: f64) -> bool {
    a.is_some_and(|a| (a - b).abs() < within)
}

#[test]
fn mp4_codecs_in_ffprobe_names_aac_channels_from_esds_title_and_cover() {
    let bytes = data("mp4-aac6-title-cover.mp4");
    let info = probe(bytes.clone(), "clip.mp4").unwrap();
    assert_eq!(info.kind, MediaKind::Video);
    assert_eq!(info.mime, "video/mp4");
    let video = info.video.clone().unwrap();
    assert_eq!(video.codec.as_deref(), Some("h264"));
    assert_eq!(
        (video.width, video.height, video.index),
        (Some(1920), Some(1080), Some(0))
    );
    assert_eq!(info.audio.len(), 1);
    let audio = &info.audio[0];
    assert_eq!(audio.codec.as_deref(), Some("aac"));
    assert_eq!((audio.channels, audio.index), (Some(6), Some(1)));
    assert_eq!(audio.language.as_deref(), Some("de"));
    assert!(audio.title.is_none() && !audio.default);
    assert_eq!(info.duration_sec, Some(90.0));
    assert_eq!(info.title.as_deref(), Some("Holiday"));
    let cover = info.cover.unwrap();
    let start = cover.offset as usize;
    let picture = &bytes[start..start + cover.length as usize];
    assert_eq!(picture, data("jpeg-300.jpg"));
}

#[test]
fn mp4_ac3_from_dac3_moov_behind_mdat_quicktime_10_bit_text_track() {
    let info = ok("mp4-ac3-end-qt-10bit-text.mov", "film.mov");
    assert_eq!(info.container, Container::Mov);
    assert_eq!(info.mime, "video/quicktime");
    assert_eq!(info.audio[0].codec.as_deref(), Some("ac3"));
    assert_eq!(info.audio[0].channels, Some(6));
    assert!(info.video.unwrap().high_bit_depth);
    assert_eq!(info.subtitles[0].codec.as_deref(), Some("mov_text"));
    assert!(info.subtitles[0].text);
    let music = ok("mp4-audio-only.m4a", "song.m4a");
    assert_eq!(music.kind, MediaKind::Audio);
    assert_eq!(music.mime, "audio/mp4");
}

#[test]
fn matroska_and_webm_tracks_duration_languages_subtitles_seek_head_unknown_sizes() {
    let info = ok("mkv-plain.mkv", "film.mkv");
    assert_eq!(info.container, Container::Matroska);
    assert_eq!(info.mime, "video/x-matroska");
    assert_eq!(info.duration_sec, Some(125.0));
    assert_eq!(info.title.as_deref(), Some("Big Film"));
    let video = info.video.unwrap();
    assert_eq!(
        (
            video.index,
            video.codec.as_deref(),
            video.width,
            video.height
        ),
        (Some(0), Some("h264"), Some(1280), Some(720))
    );
    assert!(!video.high_bit_depth && video.fps.is_none());
    assert_eq!(info.audio[0].codec.as_deref(), Some("eac3"));
    assert_eq!(info.audio[0].channels, Some(6));
    assert_eq!(info.audio[0].language.as_deref(), Some("de"));
    assert_eq!(info.subtitles.len(), 2);
    let first = &info.subtitles[0];
    assert_eq!(
        (
            first.codec.as_deref(),
            first.text,
            first.language.as_deref()
        ),
        (Some("subrip"), true, Some("en"))
    );
    assert!(!info.subtitles[1].text);
    let late = ok("mkv-late-unknown.mkv", "late.mkv");
    assert_eq!(late.duration_sec, Some(125.0));
    assert_eq!(late.video.unwrap().codec.as_deref(), Some("h264"));
    let webm = ok("webm-vp9-opus.webm", "x.webm");
    assert_eq!(webm.mime, "video/webm");
    assert_eq!(webm.video.unwrap().codec.as_deref(), Some("vp9"));
    assert_eq!(webm.audio[0].codec.as_deref(), Some("opus"));
}

#[test]
fn mp3_id3_title_and_cover_xing_duration_cbr_estimate() {
    let bytes = data("mp3-xing-title-cover.mp3");
    let vbr = probe(bytes.clone(), "a.mp3").unwrap();
    assert_eq!(vbr.title.as_deref(), Some("Ünïcode Song"));
    assert_eq!(vbr.audio[0].codec.as_deref(), Some("mp3"));
    assert_eq!(vbr.audio[0].channels, Some(2));
    assert!(close(vbr.duration_sec, 1000.0 * 1152.0 / 44100.0, 0.001));
    let cover = vbr.cover.unwrap();
    let start = cover.offset as usize;
    assert_eq!(
        &bytes[start..start + cover.length as usize],
        data("jpeg-10.jpg")
    );
    let cbr = ok("mp3-cbr-100.mp3", "b.mp3");
    assert!(close(
        cbr.duration_sec,
        100.0 * 417.0 * 8.0 / 128_000.0,
        0.01
    ));
}

#[test]
fn flac_wav_ogg_adts_mpegts_avi_pictures() {
    let fl = ok("flac-6ch-live.flac", "x.flac");
    assert_eq!(fl.audio[0].codec.as_deref(), Some("flac"));
    assert_eq!(
        (fl.audio[0].channels, fl.duration_sec),
        (Some(6), Some(10.0))
    );
    assert_eq!(fl.title.as_deref(), Some("Live"));
    let wav = ok("wav-24-ext.wav", "x.wav");
    assert_eq!(wav.audio[0].codec.as_deref(), Some("pcm_s24le"));
    assert_eq!(wav.duration_sec, Some(1.0));
    let opus = ok("opus-5.opus", "x.opus");
    assert_eq!(opus.audio[0].codec.as_deref(), Some("opus"));
    assert_eq!(
        (opus.audio[0].channels, opus.duration_sec),
        (Some(2), Some(5.0))
    );
    assert_eq!(opus.mime, "audio/ogg");
    let vorbis = ok("vorbis-3.ogg", "x.ogg");
    assert_eq!(vorbis.audio[0].codec.as_deref(), Some("vorbis"));
    assert_eq!(vorbis.duration_sec, Some(3.0));
    let aac = ok("adts-100.aac", "x.aac");
    assert_eq!(aac.audio[0].codec.as_deref(), Some("aac"));
    assert!(close(aac.duration_sec, 100.0 * 1024.0 / 48000.0, 0.01));
    let ts = ok("ts-10.ts", "x.ts");
    assert_eq!(ts.video.unwrap().codec.as_deref(), Some("h264"));
    assert_eq!(ts.audio[0].codec.as_deref(), Some("ac3"));
    assert_eq!(ts.audio[0].language.as_deref(), Some("en"));
    assert_eq!(ts.duration_sec, Some(10.0));
    let avi = ok("avi-8.avi", "x.avi");
    let video = avi.video.unwrap();
    assert_eq!(
        (video.codec.as_deref(), video.width),
        (Some("mpeg4"), Some(720))
    );
    assert_eq!(avi.audio[0].codec.as_deref(), Some("mp3"));
    assert_eq!(avi.duration_sec, Some(8.0));
    let jpg = ok("jpeg-4000x3000.jpg", "x.jpg");
    assert_eq!(
        (jpg.kind, jpg.mime.as_str()),
        (MediaKind::Image, "image/jpeg")
    );
    let size = jpg.video.unwrap();
    assert_eq!((size.width, size.height), (Some(4000), Some(3000)));
    let png = ok("png-64x32.png", "x.png");
    assert_eq!(
        (png.mime.as_str(), png.video.unwrap().width),
        ("image/png", Some(64))
    );
}

#[test]
fn content_decides_over_the_extension_heic_empty_and_unknown_files_refused_in_plain_words() {
    assert_eq!(
        ok("mkv-plain.mkv", "film.mp4").container,
        Container::Matroska
    );
    let e = probe(data("heic.heic"), "IMG_1.jpg").unwrap_err();
    assert!(e.code == ErrorCode::Unsupported && e.message.contains("HEIC"));
    assert!(
        probe(b"x".to_vec(), "IMG_1.heic")
            .unwrap_err()
            .message
            .contains("HEIC")
    );
    assert!(
        probe(Vec::new(), "x.mp4")
            .unwrap_err()
            .message
            .contains("is empty")
    );
    let text = b"hello world, plain text".to_vec();
    let e = probe(text.clone(), "notes.txt").unwrap_err();
    assert!(e.message.contains("not a video, music or picture"), "{e}");
    assert!(
        probe(text, "fake.mp4")
            .unwrap_err()
            .message
            .contains("could not be read")
    );
}

/// Pseudo-random bytes, the same as `noise` of the fixtures.
fn noise(length: usize, seed: u32) -> Vec<u8> {
    let mut x = if seed == 0 { 1 } else { seed };
    (0..length)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            (x & 0xff) as u8
        })
        .collect()
}

/// In Rust the error type is always `FarscreenError`; what is left to show is that no damaged
/// file makes a parser panic, read out of bounds or overflow.
#[test]
fn damaged_files_never_panic() {
    let samples = [
        ("a.mp4", "mp4-title-cover-small.mp4"),
        ("b.mkv", "mkv-late.mkv"),
        ("c.mp3", "mp3-xing9.mp3"),
        ("d.flac", "flac-plain.flac"),
        ("e.wav", "wav-100.wav"),
        ("f.opus", "opus-2.opus"),
        ("g.aac", "adts-10.aac"),
        ("h.ts", "ts-2.ts"),
        ("i.avi", "avi-2.avi"),
        ("j.jpg", "jpeg-2.jpg"),
    ];
    let mut runs = 0;
    for (name, file) in samples {
        let bytes = data(file);
        let mut variants = Vec::new();
        let step = (bytes.len() / 40).max(1);
        for cut in (0..bytes.len()).step_by(step) {
            variants.push(bytes[..cut].to_vec());
        }
        for seed in 1..=40u32 {
            let mut copy = bytes.clone();
            let n = noise(16, seed);
            for k in 0..8 {
                let place =
                    (usize::from(n[k]) * 131 + usize::from(n[k + 8]) * 7 + seed as usize * 977)
                        % copy.len();
                copy[place] = n[(k + 3) % 16];
            }
            variants.push(copy);
        }
        // Absurd box sizes and EBML lengths.
        let mut big = bytes.clone();
        big[..4].copy_from_slice(&[0xff; 4]);
        variants.push(big);
        let mut ones = bytes[..16.min(bytes.len())].to_vec();
        ones.extend([0xff; 64]);
        variants.push(ones);
        for v in variants {
            runs += 1;
            let _ = probe(v, name);
        }
    }
    for seed in 1..60 {
        let _ = probe(noise(5000, seed), "random.mkv");
    }
    assert!(runs > 400, "{runs}");
}

#[test]
fn ffprobe_json_refines_the_header_data() {
    let base = ok("mkv-plain.mkv", "film.mkv");
    let merged = apply_ffprobe(
        &base,
        &json!({
            "streams": [
                { "index": 0, "codec_type": "video", "codec_name": "hevc", "width": 3840, "height": 2160,
                  "pix_fmt": "yuv420p10le", "avg_frame_rate": "24000/1001" },
                { "index": 1, "codec_type": "audio", "codec_name": "aac", "channels": 2, "tags": { "language": "eng" } },
                { "index": 2, "codec_type": "audio", "codec_name": "eac3", "channels": 6, "disposition": { "default": 1 },
                  "tags": { "language": "ger", "title": "Deutsch" } },
                { "index": 3, "codec_type": "subtitle", "codec_name": "subrip", "tags": { "language": "eng" },
                  "disposition": { "forced": 1 } },
                { "index": 4, "codec_type": "video", "codec_name": "mjpeg", "disposition": { "attached_pic": 1 } },
            ],
            "format": { "duration": "5400.250000", "tags": { "title": "Ignored, the header title wins" } },
        }),
    );
    let video = merged.video.clone().unwrap();
    assert_eq!(video.codec.as_deref(), Some("hevc"));
    assert!(video.high_bit_depth);
    assert!(close(video.fps, 23.976, 0.01));
    assert_eq!(merged.audio[0].codec.as_deref(), Some("eac3"));
    assert_eq!(merged.audio[0].index, Some(2));
    assert_eq!(merged.audio[0].language.as_deref(), Some("de"));
    assert!(merged.subtitles[0].forced);
    assert_eq!(merged.duration_sec, Some(5400.25));
    assert_eq!(merged.title.as_deref(), Some("Big Film"));
    assert_eq!(apply_ffprobe(&base, &json!("garbage")), base);
    let data_only = json!({ "streams": [{ "codec_type": "data" }] });
    assert_eq!(apply_ffprobe(&base, &data_only), base);
}

/// `chromiumCanPlay` is not ported: `FileReader::probe` of codec decides that now (5.3).
#[test]
fn sniffing_and_languages() {
    assert_eq!(
        sniff(&data("mp4-plain.mp4")),
        Some(Sniffed::Container(Container::Mp4))
    );
    assert_eq!(sniff(&data("heic.heic")), Some(Sniffed::Heic));
    assert_eq!(
        sniff(&data("adts-2.aac")),
        Some(Sniffed::Container(Container::Aac))
    );
    assert_eq!(normalize_language(Some("ger")).as_deref(), Some("de"));
    assert_eq!(normalize_language(Some("pt_BR")).as_deref(), Some("pt-BR"));
    assert_eq!(normalize_language(Some("und")), None);
    assert_eq!(normalize_language(Some("<script>")), None);
}
