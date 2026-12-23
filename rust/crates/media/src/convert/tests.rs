//! Ported from `test/media/ffmpeg-args.test.ts`, the plan case of `tools.test.ts`,
//! `convert-hls.test.ts` and `ffmpeg-real.test.ts`. Arguments differ from the TypeScript in one
//! way on purpose: the input is `-protocol_whitelist file -i file:<path>`.

use super::hls::{HlsConversion, HlsOptions, Segments, clean_stale_conversions, hls_output_args};
use super::*;
use crate::formats::{AudioStream, Container, VideoStream};
use crate::probe::apply_ffprobe;
use crate::tools::{Detected, ENCODER_ORDER, detect, ffprobe, find_candidates, run, spawn_system};
use farscreen_core::testing::{FakeHttp, TempFolder, read_body};
use serde_json::json;

fn target(
    container: ConvertContainer,
    h264: bool,
    audio: ConvertAudio,
    ch: u32,
    h: u32,
) -> ConvertTarget {
    ConvertTarget {
        container,
        h264,
        audio,
        max_audio_channels: ch,
        max_height: h,
        needs_ranges: false,
    }
}

const FMP4: ConvertTarget = ConvertTarget {
    container: ConvertContainer::Mp4,
    h264: true,
    audio: ConvertAudio::Aac,
    max_audio_channels: 2,
    max_height: 1080,
    needs_ranges: false,
};
const TS: ConvertTarget = ConvertTarget {
    container: ConvertContainer::MpegTs,
    audio: ConvertAudio::Ac3,
    max_audio_channels: 6,
    ..FMP4
};
const AIRPLAY_SURROUND: ConvertTarget = ConvertTarget {
    audio: ConvertAudio::Ac3,
    max_audio_channels: 6,
    ..FMP4
};
const AUDIO_MP4: ConvertTarget = ConvertTarget {
    h264: false,
    max_height: 0,
    ..FMP4
};

fn info(video: Option<VideoStream>, audio: Vec<AudioStream>) -> ProbeInfo {
    let mut info = ProbeInfo::empty(Container::Matroska, MediaKind::Video, "video/x-matroska");
    info.video = video;
    info.audio = audio;
    info
}

fn video(codec: &str, height: u32, high_bit_depth: bool) -> VideoStream {
    VideoStream {
        index: Some(0),
        codec: Some(codec.into()),
        width: Some(1920),
        height: Some(height),
        high_bit_depth,
        fps: Some(24.0),
    }
}

fn h264() -> VideoStream {
    video("h264", 1080, false)
}

fn hevc10() -> VideoStream {
    video("hevc", 1080, true)
}

fn sound(codec: &str, channels: u32, index: Option<u32>) -> AudioStream {
    AudioStream {
        index,
        codec: Some(codec.into()),
        channels: Some(channels),
        ..AudioStream::default()
    }
}

fn ac3x6() -> AudioStream {
    sound("ac3", 6, Some(1))
}

fn aac2() -> AudioStream {
    sound("aac", 2, Some(1))
}

/// Full path of a file that is only named.
fn media(name: &str) -> String {
    let folder = if cfg!(windows) { r"C:\m\" } else { "/m/" };
    format!("{folder}{name}")
}

fn args(info: &ProbeInfo, plan: &ConvertPlan, start: f64, encoder: Option<&str>) -> Vec<String> {
    ffmpeg_args(
        Path::new(&media("in.mkv")),
        info,
        plan,
        start,
        encoder,
        None,
    )
    .unwrap()
}

fn after<'a>(args: &'a [String], name: &str) -> &'a str {
    let i = args.iter().position(|a| a == name).unwrap();
    &args[i + 1]
}

fn at(args: &[String], name: &str) -> usize {
    args.iter().position(|a| a == name).unwrap_or(usize::MAX)
}

fn has(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}

fn slice<'a>(args: &'a [String], name: &str, n: usize) -> Vec<&'a str> {
    let i = at(args, name);
    args[i..i + n].iter().map(String::as_str).collect()
}

#[test]
fn conversion_plans_copy_what_fits_encode_what_does_not_and_keep_5_1_only_where_allowed() {
    let p1 = plan_conversion(&info(Some(h264()), vec![ac3x6()]), TS, true);
    assert_eq!(
        (p1.encode_video, p1.audio, p1.audio_channels, p1.mime),
        (false, AudioPlan::Copy, 6, "video/mp2t")
    );
    let p2 = plan_conversion(&info(Some(h264()), vec![sound("dts", 6, None)]), TS, true);
    assert_eq!((p2.audio, p2.audio_channels), (AudioPlan::Encode, 6));
    let p3 = plan_conversion(&info(Some(h264()), vec![sound("ac3", 6, None)]), TS, false);
    assert_eq!((p3.audio, p3.audio_channels), (AudioPlan::Encode, 2));
    let aac = ConvertTarget {
        audio: ConvertAudio::Aac,
        ..TS
    };
    let p4 = plan_conversion(&info(Some(h264()), vec![sound("aac", 6, None)]), aac, true);
    assert_eq!((p4.audio, p4.audio_channels), (AudioPlan::Encode, 2));
    let p5 = plan_conversion(&info(Some(video("h264", 1080, true)), vec![]), aac, true);
    assert_eq!((p5.encode_video, p5.audio), (true, AudioPlan::None));
    let tall = VideoStream {
        height: Some(2160),
        ..h264()
    };
    assert!(plan_conversion(&info(Some(tall), vec![]), aac, true).encode_video);
    // A WMV without ffprobe: streams unknown, so both are converted (sound mapped as optional).
    let wmv_info = ProbeInfo::empty(Container::Asf, MediaKind::Video, "video/x-ms-wmv");
    let wmv = plan_conversion(&wmv_info, TS, true);
    assert_eq!(
        (wmv.has_video, wmv.encode_video, wmv.audio),
        (true, true, AudioPlan::Encode)
    );
    let wmv_args = ffmpeg_args(
        Path::new(&media("x.wmv")),
        &wmv_info,
        &wmv,
        0.0,
        Some("libx264"),
        None,
    )
    .unwrap();
    assert_eq!(
        wmv_args[4..12],
        [
            "-protocol_whitelist",
            "file",
            "-i",
            &format!("file:{}", media("x.wmv")),
            "-map",
            "0:v:0",
            "-map",
            "0:a:0?"
        ]
    );
    let mp3 = target(ConvertContainer::Mp3, false, ConvertAudio::Mp3, 2, 0);
    let flac = info(Some(h264()), vec![sound("flac", 2, None)]);
    let p7 = plan_conversion(&flac, mp3, true);
    assert_eq!(
        (p7.has_video, p7.encode_video, p7.audio, p7.mime),
        (false, false, AudioPlan::Encode, "audio/mpeg")
    );
    let all = ffmpeg_args(Path::new(&media("a.mkv")), &flac, &p7, 0.0, None, None).unwrap();
    let expected = [
        "-hide_banner",
        "-loglevel",
        "error",
        "-nostdin",
        "-protocol_whitelist",
        "file",
        "-i",
        &format!("file:{}", media("a.mkv")),
        "-map",
        "0:a:0?",
        "-sn",
        "-dn",
        "-map_metadata",
        "-1",
        "-map_chapters",
        "-1",
        "-vn",
        "-c:a",
        "libmp3lame",
        "-b:a",
        "256k",
        "-ac",
        "2",
        "-ar",
        "44100",
        "-f",
        "mp3",
        "pipe:1",
    ];
    assert_eq!(all, expected);
}

#[test]
fn fragmented_mp4_with_ac3_or_eac3_delays_the_moov() {
    let surround = info(Some(hevc10()), vec![ac3x6()]);
    let copied = plan_conversion(&surround, AIRPLAY_SURROUND, true);
    assert_eq!(copied.audio, AudioPlan::Copy);
    let flags = "+frag_keyframe+empty_moov+delay_moov+default_base_moof";
    assert_eq!(
        after(&args(&surround, &copied, 0.0, Some("libx264")), "-movflags"),
        flags
    );
    let i = info(Some(h264()), vec![ac3x6()]);
    let stereo = plan_conversion(&i, AIRPLAY_SURROUND, false);
    assert_eq!(
        (stereo.audio, stereo.audio_channels),
        (AudioPlan::Encode, 2)
    );
    assert!(after(&args(&i, &stereo, 0.0, None), "-movflags").contains("+delay_moov+"));
    let eac3 = ConvertTarget {
        audio: ConvertAudio::Eac3,
        ..AIRPLAY_SURROUND
    };
    let e = plan_conversion(&i, eac3, true);
    let e_args = args(&i, &e, 0.0, None);
    assert_eq!(
        slice(&e_args, "-c:a", 6),
        ["-c:a", "eac3", "-b:a", "640k", "-ac", "6"]
    );
    assert!(after(&e_args, "-movflags").contains("+delay_moov+"));
    // AAC (and no sound at all) keeps the moov up front, so the first bytes go out at once.
    let aac = plan_conversion(&i, FMP4, false);
    let plain = "+frag_keyframe+empty_moov+default_base_moof";
    assert_eq!(after(&args(&i, &aac, 0.0, None), "-movflags"), plain);
    let silent_info = info(Some(hevc10()), vec![]);
    let silent = plan_conversion(&silent_info, AIRPLAY_SURROUND, true);
    assert_eq!(silent.audio, AudioPlan::None);
    let silent_args = args(&silent_info, &silent, 0.0, Some("libx264"));
    assert!(!after(&silent_args, "-movflags").contains("delay_moov"));
    // MPEG-TS has no moov at all.
    let ts = plan_conversion(&surround, TS, true);
    assert!(!has(
        &args(&surround, &ts, 0.0, Some("libx264")),
        "-movflags"
    ));
}

#[test]
fn seeking_with_copied_video_uses_noaccurate_seek() {
    let i = info(Some(h264()), vec![ac3x6()]);
    let plan = plan_conversion(&i, FMP4, false);
    assert_eq!((plan.encode_video, plan.audio), (false, AudioPlan::Encode));
    let a = args(&i, &plan, 7.7, None);
    let head = [
        "-hide_banner",
        "-loglevel",
        "error",
        "-nostdin",
        "-noaccurate_seek",
        "-ss",
        "7.700",
        "-protocol_whitelist",
        "file",
        "-i",
        &format!("file:{}", media("in.mkv")),
    ];
    assert_eq!(a[..at(&a, "-i") + 2], head);
    assert!(!has(&a, "-copypriorss"));
    let both_info = info(Some(h264()), vec![aac2()]);
    let both = plan_conversion(&both_info, FMP4, false);
    assert_eq!((both.encode_video, both.audio), (false, AudioPlan::Copy));
    let b = args(&both_info, &both, 30.0, None);
    assert!(at(&b, "-noaccurate_seek") < at(&b, "-ss") && at(&b, "-ss") < at(&b, "-i"));
    assert!(!has(&b, "-copypriorss"));
}

#[test]
fn seeking_with_encoded_video_and_copied_audio_drops_the_audio_before_ss() {
    let i = info(Some(hevc10()), vec![ac3x6()]);
    for target in [TS, AIRPLAY_SURROUND] {
        let plan = plan_conversion(&i, target, true);
        assert_eq!(
            (plan.encode_video, plan.audio, plan.audio_channels),
            (true, AudioPlan::Copy, 6)
        );
        let a = args(&i, &plan, 7.7, Some("h264_nvenc"));
        assert!(!has(&a, "-noaccurate_seek"));
        assert!(at(&a, "-ss") < at(&a, "-i"));
        let copy = at(&a, "-copypriorss");
        let last_f = a.iter().rposition(|x| x == "-f").unwrap();
        assert!(
            copy > at(&a, "-c:a") && copy < last_f,
            "output option, after the codecs"
        );
        assert_eq!(a[copy + 1], "0");
    }
    let audio_info = info(Some(h264()), vec![aac2()]);
    let audio_only = plan_conversion(&audio_info, AUDIO_MP4, false);
    assert_eq!(
        (audio_only.has_video, audio_only.audio),
        (false, AudioPlan::Copy)
    );
    let a = args(&audio_info, &audio_only, 12.0, None);
    assert_eq!(after(&a, "-copypriorss"), "0");
    assert!(!has(&a, "-noaccurate_seek"));
}

#[test]
fn seeking_with_everything_encoded_or_not_seeking_has_no_seek_flags() {
    let i = info(Some(hevc10()), vec![ac3x6()]);
    let plan = plan_conversion(&i, FMP4, false);
    assert_eq!((plan.encode_video, plan.audio), (true, AudioPlan::Encode));
    let a = args(&i, &plan, 7.7, Some("libx264"));
    assert!(!has(&a, "-noaccurate_seek") && !has(&a, "-copypriorss"));
    assert_eq!(after(&a, "-ss"), "7.700");
    let h = info(Some(h264()), vec![ac3x6()]);
    for start in [0.0, 0.4] {
        for (inf, target, pass) in [(&h, FMP4, false), (&i, TS, true)] {
            let p = plan_conversion(inf, target, pass);
            let a = args(inf, &p, start, Some("libx264"));
            assert!(!has(&a, "-ss") && !has(&a, "-noaccurate_seek") && !has(&a, "-copypriorss"));
        }
    }
}

#[test]
fn ffprobe_pixel_formats_decide_whether_video_is_encoded_again() {
    let mut base = info(Some(video("h264", 720, true)), vec![aac2()]);
    base.container = Container::Mp4;
    let probed = |pix: Option<&str>| {
        let mut stream = json!({
            "index": 0, "codec_type": "video", "codec_name": "h264", "width": 1280,
            "height": 720, "avg_frame_rate": "30/1",
        });
        if let Some(pix) = pix {
            stream["pix_fmt"] = json!(pix);
        }
        let audio =
            json!({ "index": 1, "codec_type": "audio", "codec_name": "aac", "channels": 2 });
        let all = json!({ "streams": [stream, audio], "format": { "duration": "6.0" } });
        apply_ffprobe(&base, &all)
    };
    let high = [
        "yuv444p",
        "yuvj444p",
        "yuv422p",
        "yuv420p10le",
        "yuv422p10le",
        "yuv444p12le",
    ];
    for pix in high.into_iter().chain(["p010le", "gbrp", "yuv444p16le"]) {
        let merged = probed(Some(pix));
        assert!(merged.video.as_ref().unwrap().high_bit_depth, "{pix}");
        assert!(plan_conversion(&merged, FMP4, false).encode_video, "{pix}");
    }
    for pix in ["yuv420p", "yuvj420p", "nv12"] {
        let merged = probed(Some(pix));
        assert!(!merged.video.as_ref().unwrap().high_bit_depth, "{pix}");
        assert!(!plan_conversion(&merged, FMP4, false).encode_video, "{pix}");
    }
    // No pixel format from ffprobe: the header parser's verdict stays.
    assert!(probed(None).video.unwrap().high_bit_depth);
    assert!(probed(Some("unknown")).video.unwrap().high_bit_depth);
}

#[test]
fn every_h264_encoder_outputs_8_bit_4_2_0_and_libx264_picks_its_own_level() {
    for encoder in ENCODER_ORDER {
        let a = encoder_args(encoder, 24.0);
        assert_eq!(after(&a, "-c:v"), encoder);
        assert_eq!(after(&a, "-g"), "48");
        // VAAPI takes pictures of the graphics card, so the format is that of the upload.
        if encoder == "h264_vaapi" {
            let vf = crate::tools::filter_args(encoder, None);
            assert_eq!(after(&vf, "-vf"), "format=nv12,hwupload");
            assert!(!has(&a, "-pix_fmt"));
            continue;
        }
        let pix = after(&a, "-pix_fmt");
        assert!(pix == "yuv420p" || pix == "nv12", "{encoder}: {pix}");
    }
    assert!(!has(&encoder_args("libx264", 60.0), "-level:v"));
    assert_eq!(
        after(&encoder_args("h264_nvenc", 30.0), "-pix_fmt"),
        "yuv420p"
    );
    let i = info(Some(hevc10()), vec![ac3x6()]);
    let a = args(
        &i,
        &plan_conversion(&i, FMP4, false),
        0.0,
        Some("h264_nvenc"),
    );
    assert_eq!(slice(&a, "-c:v", 2), ["-c:v", "h264_nvenc"]);
    assert_eq!(after(&a, "-pix_fmt"), "yuv420p");
    assert_eq!(
        slice(&a, "-c:a", 6),
        ["-c:a", "aac", "-b:a", "192k", "-ac", "2"]
    );
}

#[test]
fn leftover_conversion_folders_of_ended_runs_are_removed_and_live_ones_kept() {
    let root = TempFolder::new();
    let mine = format!("{}-mine", std::process::id());
    for name in [
        "999999-dead",
        mine.as_str(),
        "4242-other-instance",
        "junk",
        "12-",
    ] {
        std::fs::create_dir(root.path().join(name)).unwrap();
        std::fs::write(root.path().join(name).join("seg-00000.ts"), "x").unwrap();
    }
    std::fs::write(root.path().join("notes.txt"), "not ours").unwrap();
    assert_eq!(clean_stale_conversions(root.path(), &|pid| pid == 4242), 1);
    let mut left: Vec<String> = std::fs::read_dir(root.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    left.sort();
    let mut expected = vec![
        mine,
        "12-".into(),
        "4242-other-instance".into(),
        "junk".into(),
        "notes.txt".into(),
    ];
    expected.sort();
    assert_eq!(left, expected);
    assert_eq!(
        clean_stale_conversions(&root.path().join("missing"), &|_| false),
        0
    );
}

/// A height limit and the upload of VAAPI share one `-vf`: ffmpeg takes only the last of two.
#[cfg(target_os = "linux")]
#[test]
fn vaapi_scales_before_the_upload() {
    let mut tall = hevc10();
    tall.height = Some(2160);
    let i = info(Some(tall), vec![ac3x6()]);
    let mut limited = FMP4;
    limited.max_height = 1080;
    let plan = plan_conversion(&i, limited, false);
    let a = args(&i, &plan, 0.0, Some("h264_vaapi"));
    assert_eq!(
        after(&a, "-vf"),
        "scale=-2:'min(1080,ih)',format=nv12,hwupload"
    );
    assert_eq!(a.iter().filter(|a| *a == "-vf").count(), 1);
    let a = args(&i, &plan, 0.0, Some("libx264"));
    assert_eq!(after(&a, "-vf"), "scale=-2:'min(1080,ih)'");
}

#[cfg(target_os = "linux")]
#[test]
fn conversions_are_written_to_the_users_cache() {
    use super::hls::root_in;
    let root = |vars: &[(&str, &str)]| {
        let vars = vars.to_vec();
        root_in(&move |key| {
            let found = vars.iter().find(|(k, _)| *k == key);
            found.map(|(_, value)| value.into())
        })
    };
    let home = ("HOME", "/home/me");
    let in_home = Path::new("/home/me/.cache/farscreen/convert");
    assert_eq!(root(&[home]), in_home);
    let cache = root(&[home, ("XDG_CACHE_HOME", "/var/me")]);
    assert_eq!(cache, Path::new("/var/me/farscreen/convert"));
    // Relative values are to be ignored, says the XDG specification.
    assert_eq!(root(&[home, ("XDG_CACHE_HOME", "cache")]), in_home);
    let user = std::os::unix::fs::MetadataExt::uid(&std::fs::metadata("/proc/self").unwrap());
    let elsewhere = std::env::temp_dir().join(format!("farscreen-convert-{user}"));
    assert_eq!(root(&[]), elsewhere);
    assert_eq!(root(&[("HOME", "/home/100%d")]), elsewhere);
}

/// Films of one user are nothing for the others.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "local")]
async fn a_conversion_folder_is_for_its_owner_only() {
    use std::os::unix::fs::MetadataExt;
    let temp = TempFolder::new();
    let root = temp.path().join("farscreen").join("convert");
    let hls = idle_hls(&root);
    for dir in [root.as_path(), hls.dir()] {
        assert_eq!(std::fs::metadata(dir).unwrap().mode() & 0o777, 0o700);
    }
}

/// Without a cache the films go to `/tmp`, where another user may have been first.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "local")]
async fn a_shared_folder_that_others_can_use_is_not_written_to() {
    use super::hls::{is_private, root_in};
    use std::os::unix::fs::{PermissionsExt, chown, symlink};
    let temp = TempFolder::new();
    let folder = temp.path().join("folder");
    std::fs::create_dir(&folder).unwrap();
    let close = |mode| {
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(mode)).unwrap();
        is_private(&folder).unwrap()
    };
    assert!(close(0o700));
    assert!(!close(0o777) && !close(0o750));
    assert!(close(0o700));
    let link = temp.path().join("link");
    symlink(&folder, &link).unwrap();
    assert!(!is_private(&link).unwrap());
    assert!(is_private(&temp.path().join("missing")).is_err());
    // Only root can give a folder away.
    if chown(&folder, Some(65534), None).is_ok() {
        assert!(!is_private(&folder).unwrap());
    }

    // The real place, which is only touched where it does not exist.
    let root = root_in(&|_| None);
    if std::fs::create_dir(&root).is_err() {
        return;
    }
    let left = root.join("12-left");
    std::fs::create_dir(&left).unwrap();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o777)).unwrap();
    let refused = try_idle_hls(&root).err().map(|err| err.kind());
    let cleaned = clean_stale_conversions(&root, &|_| false);
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    let accepted = try_idle_hls(&root).is_ok();
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(refused, Some(std::io::ErrorKind::PermissionDenied));
    assert_eq!(cleaned, 0);
    assert!(accepted);
}

#[cfg(target_os = "linux")]
#[test]
fn hls_output_arguments_on_linux() {
    let fmp4 = hls_output_args(Path::new(r"/c/a\b/"), Segments::Fmp4);
    assert_eq!(fmp4.last().unwrap(), r"/c/a\b/index.m3u8");
    assert_eq!(
        after(&fmp4, "-hls_segment_filename"),
        r"/c/a\b/seg-%05d.m4s"
    );
}

#[test]
fn hls_output_arguments_complete_segments_event_playlist_fmp4_init_or_ts() {
    let (folder, slash) = if cfg!(windows) {
        (r"D:\c", r"D:\c\")
    } else {
        ("D:/c", "D:/c/")
    };
    let fmp4 = hls_output_args(Path::new(folder), Segments::Fmp4);
    assert_eq!(fmp4[..2], ["-f", "hls"]);
    assert_eq!(after(&fmp4, "-hls_playlist_type"), "event");
    assert_eq!(after(&fmp4, "-hls_flags"), "temp_file+independent_segments");
    assert_eq!(after(&fmp4, "-hls_fmp4_init_filename"), "init.mp4");
    // Forward slashes: with backslashes ffmpeg put init.mp4 into its working directory.
    assert_eq!(fmp4.last().unwrap(), "D:/c/index.m3u8");
    assert_eq!(after(&fmp4, "-hls_segment_filename"), "D:/c/seg-%05d.m4s");
    let ts = hls_output_args(Path::new(slash), Segments::MpegTs);
    assert!(!has(&ts, "-hls_fmp4_init_filename"));
    assert_eq!(after(&ts, "-hls_segment_filename"), "D:/c/seg-%05d.ts");
}

// ---- with the real ffmpeg -------------------------------------------------------------------------

/// The ffmpeg of this computer when it has what the tests need; `None` skips them.
async fn real_tools(needed: &[&str]) -> Option<(Spawner, Detected)> {
    let spawner: Spawner = Rc::new(spawn_system);
    let env = |key: &str| std::env::var_os(key);
    let detected = detect(&spawner, find_candidates(&env, cfg!(windows))).await;
    let complete = detected.ffmpeg.is_some()
        && detected.ffprobe.is_some()
        && needed.iter().all(|e| detected.encoders.contains(*e));
    if !complete {
        eprintln!("skipped: no ffmpeg and ffprobe with {needed:?}");
        return None;
    }
    Some((spawner, detected))
}

async fn ff(spawner: &Spawner, ffmpeg: &Path, extra: &[&str]) -> RunResultCheck {
    let mut args = strings(QUIET);
    args.push("-y".into());
    args.extend(extra.iter().map(|s| (*s).to_owned()));
    let r = run(spawner, ffmpeg, &args, Duration::from_secs(120), 1 << 20).await;
    RunResultCheck(r.code, r.stderr)
}

struct RunResultCheck(Option<i32>, String);

async fn probe_file(spawner: &Spawner, ffprobe_path: &Path, path: &Path) -> ProbeInfo {
    let text = path.to_string_lossy().into_owned();
    let src = crate::source::FileSource::open(path).unwrap();
    let base = crate::probe::probe_headers(&src, &text).unwrap();
    let json = ffprobe(spawner, ffprobe_path, path).await.unwrap();
    apply_ffprobe(&base, &json)
}

struct Converted {
    plan: ConvertPlan,
    video: Option<serde_json::Value>,
    audio: Option<serde_json::Value>,
    duration: f64,
    head: Vec<u8>,
}

/// Runs a conversion through [`ConvertedStream`] and reads what ffprobe sees in the result.
#[allow(
    clippy::too_many_arguments,
    reason = "a test helper, each case differs in all of them"
)]
async fn convert_real(
    spawner: &Spawner,
    tools: &Detected,
    dir: &Path,
    name: &str,
    input: &Path,
    target: ConvertTarget,
    pass: bool,
    start: f64,
) -> Converted {
    let (ffmpeg, ffprobe_path) = (
        tools.ffmpeg.clone().unwrap(),
        tools.ffprobe.clone().unwrap(),
    );
    let info = probe_file(spawner, &ffprobe_path, input).await;
    let plan = plan_conversion(&info, target, pass);
    let http = FakeHttp::new();
    let (input_path, args_info, args_plan) = (input.to_owned(), info.clone(), plan.clone());
    let encode = plan.encode_video;
    let options = StreamOptions {
        spawner: spawner.clone(),
        ffmpeg: ffmpeg.clone(),
        args: Rc::new(move |e| ffmpeg_args(&input_path, &args_info, &args_plan, start, e, None)),
        encoders: Rc::new(move || vec![encode.then_some("libx264")]),
        encoder_failed: Rc::new(|_| {}),
        mime: plan.mime.into(),
        headers: HeaderMap::new(),
        first_byte: Duration::from_secs(60),
    };
    let stream = ConvertedStream::new(&*http, "/media/x/", options);
    let reply = http.get("/media/x/stream").await.unwrap();
    assert_eq!(reply.status, StatusCode::OK, "{name}");
    let data = read_body(reply.body).await.unwrap();
    drop(stream);
    let out = dir.join(name);
    std::fs::write(&out, &data).unwrap();
    let json = ffprobe(spawner, &ffprobe_path, &out).await.unwrap();
    let mut decode = strings(["-v", "error"]);
    decode.extend(crate::tools::input_args(&out).unwrap());
    decode.extend(strings(["-f", "null", "-"]));
    let r = run(spawner, &ffmpeg, &decode, Duration::from_secs(120), 1 << 20).await;
    assert_eq!(r.code, Some(0));
    // ffmpeg 4 of Ubuntu 22.04 says so of two pictures in one tick of its raw output, which is no
    // damage.
    let ticks = |line: &&str| cfg!(windows) || !line.contains("non monotonically increasing dts");
    let said: Vec<&str> = r.stderr.trim().lines().filter(ticks).collect();
    assert_eq!(said.join("\n"), "", "{name} decodes cleanly");
    let streams = json["streams"].as_array().cloned().unwrap_or_default();
    let of = |kind: &str| streams.iter().find(|s| s["codec_type"] == kind).cloned();
    Converted {
        plan,
        video: of("video"),
        audio: of("audio"),
        duration: json["format"]["duration"]
            .as_str()
            .and_then(|d| d.parse().ok())
            .unwrap_or(0.0),
        head: data[..data.len().min(64 * 1024)].to_vec(),
    }
}

fn top_boxes(b: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    let mut o = 0usize;
    while o + 8 <= b.len() && out.len() < 4 {
        let size = u32::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]) as usize;
        out.push(String::from_utf8_lossy(&b[o + 4..o + 8]).into_owned());
        if size < 8 {
            break;
        }
        o += size;
    }
    out
}

fn num(v: &Option<serde_json::Value>, key: &str) -> f64 {
    v.as_ref()
        .and_then(|v| v[key].as_str())
        .and_then(|s| s.parse().ok())
        .unwrap_or(f64::NAN)
}

fn text<'a>(v: &'a Option<serde_json::Value>, key: &str) -> Option<&'a str> {
    v.as_ref().and_then(|v| v[key].as_str())
}

const SURROUND_SOURCE: [&str; 12] = [
    "-f",
    "lavfi",
    "-i",
    "testsrc2=s=320x180:r=24:d=8",
    "-f",
    "lavfi",
    "-i",
    "sine=d=8:sample_rate=48000",
    "-filter_complex",
    "[1]pan=5.1|FL=c0|FR=c0|FC=c0|LFE=c0|BL=c0|BR=c0[a]",
    "-map",
    "0",
];

#[tokio::test(flavor = "local")]
async fn real_ffmpeg_conversions_play_from_the_first_byte_and_stay_aligned_after_a_seek() {
    let Some((spawner, tools)) = real_tools(&["libx264", "ac3", "aac", "libmp3lame"]).await else {
        return;
    };
    let ffmpeg = tools.ffmpeg.clone().unwrap();
    let dir = TempFolder::new();
    let surround = dir.path().join("hevc10-ac3.mkv");
    let surround_text = surround.to_string_lossy().into_owned();
    let codec: &[&str] = if tools.encoders.contains("libx265") {
        &[
            "-c:v",
            "libx265",
            "-x265-params",
            "log-level=error:keyint=48:min-keyint=48:scenecut=0",
        ]
    } else {
        &["-c:v", "libx264", "-g", "48"]
    };
    let mut make: Vec<&str> = SURROUND_SOURCE.to_vec();
    make.extend(["-map", "[a]"]);
    make.extend(codec);
    make.extend([
        "-pix_fmt",
        "yuv420p10le",
        "-c:a",
        "ac3",
        "-b:a",
        "448k",
        &surround_text,
    ]);
    if ff(&spawner, &ffmpeg, &make).await.0 != Some(0) {
        eprintln!("skipped: this ffmpeg cannot make a 10-bit test video");
        return;
    }
    let h264_file = dir.path().join("h264-ac3.mkv");
    let h264_text = h264_file.to_string_lossy().into_owned();
    let made = ff(
        &spawner,
        &ffmpeg,
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=320x180:r=24:d=8",
            "-f",
            "lavfi",
            "-i",
            "sine=d=8:sample_rate=48000",
            "-c:v",
            "libx264",
            "-g",
            "72",
            "-keyint_min",
            "72",
            "-sc_threshold",
            "0",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "ac3",
            "-ac",
            "2",
            &h264_text,
        ],
    )
    .await;
    assert_eq!(made.0, Some(0), "{}", made.1);
    let yuv444 = dir.path().join("h264-444.mp4");
    let yuv444_text = yuv444.to_string_lossy().into_owned();
    let made = ff(
        &spawner,
        &ffmpeg,
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=320x180:r=24:d=2",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv444p",
            &yuv444_text,
        ],
    )
    .await;
    assert_eq!(made.0, Some(0), "{}", made.1);
    let ffprobe_path = tools.ffprobe.clone().unwrap();
    let probed = probe_file(&spawner, &ffprobe_path, &surround).await;
    assert!(probed.video.unwrap().high_bit_depth);
    let d = dir.path();

    let p444 = convert_real(&spawner, &tools, d, "444.mp4", &yuv444, FMP4, false, 0.0).await;
    assert!(p444.plan.encode_video);
    assert_eq!(
        (text(&p444.video, "profile"), text(&p444.video, "pix_fmt")),
        (Some("High"), Some("yuv420p"))
    );

    // HEVC 10-bit and AC-3 5.1 to fragmented MP4: H.264 High 8-bit, AAC stereo, moov first.
    let browser = convert_real(
        &spawner,
        &tools,
        d,
        "browser.mp4",
        &surround,
        FMP4,
        false,
        0.0,
    )
    .await;
    assert_eq!(text(&browser.video, "codec_name"), Some("h264"));
    assert_eq!(text(&browser.video, "pix_fmt"), Some("yuv420p"));
    assert_eq!(text(&browser.audio, "codec_name"), Some("aac"));
    assert_eq!(browser.audio.as_ref().unwrap()["channels"], 2);
    assert_eq!(top_boxes(&browser.head)[..3], ["ftyp", "moov", "moof"]);

    // AirPlay surround: AC-3 5.1 copied into fragmented MP4 (needs delay_moov), also after a seek.
    for start in [0.0, 3.3] {
        let name = format!("airplay-{start}.mp4");
        let air = convert_real(
            &spawner,
            &tools,
            d,
            &name,
            &surround,
            AIRPLAY_SURROUND,
            true,
            start,
        )
        .await;
        assert_eq!(air.plan.audio, AudioPlan::Copy);
        assert_eq!(text(&air.audio, "codec_name"), Some("ac3"));
        assert_eq!(air.audio.as_ref().unwrap()["channels"], 6);
        assert_eq!(top_boxes(&air.head)[..2], ["ftyp", "moov"]);
        assert!(
            (air.duration - (8.0 - start)).abs() < 0.4,
            "airplay duration {}",
            air.duration
        );
    }

    // TS with AC-3 passed through after a seek: encoded video and copied sound start together.
    let ts = convert_real(&spawner, &tools, d, "tv.ts", &surround, TS, true, 3.3).await;
    assert_eq!(
        (ts.plan.encode_video, ts.plan.audio),
        (true, AudioPlan::Copy)
    );
    let (v, a) = (num(&ts.video, "start_time"), num(&ts.audio, "start_time"));
    assert!((v - a).abs() < 0.1, "starts {v} / {a}");
    assert!(
        (ts.duration - (8.0 - 3.3)).abs() < 0.4,
        "ts duration {}",
        ts.duration
    );
    let stereo = convert_real(
        &spawner,
        &tools,
        d,
        "tv-stereo.ts",
        &surround,
        TS,
        false,
        0.0,
    )
    .await;
    assert_eq!(stereo.audio.as_ref().unwrap()["channels"], 2);

    // Copied video after a seek starts at the key frame before it; encoded sound starts there too.
    let copy = convert_real(
        &spawner, &tools, d, "copy.mp4", &h264_file, FMP4, false, 2.0,
    )
    .await;
    assert_eq!(
        (copy.plan.encode_video, copy.plan.audio),
        (false, AudioPlan::Encode)
    );
    let (v, a) = (
        num(&copy.video, "start_time"),
        num(&copy.audio, "start_time"),
    );
    assert!((v - a).abs() < 0.15, "starts {v} / {a}");

    // Sound only (music to a speaker): MP3 stereo from 5.1.
    let mp3_target = target(ConvertContainer::Mp3, false, ConvertAudio::Mp3, 2, 0);
    let mp3 = convert_real(
        &spawner,
        &tools,
        d,
        "music.mp3",
        &surround,
        mp3_target,
        false,
        0.0,
    )
    .await;
    assert!(mp3.video.is_none());
    assert_eq!(text(&mp3.audio, "codec_name"), Some("mp3"));
    assert_eq!(mp3.audio.as_ref().unwrap()["channels"], 2);
}

#[tokio::test(flavor = "local")]
async fn real_ffmpeg_hls_for_receivers_that_need_ranges_plays_and_is_removed_on_release() {
    let Some((spawner, tools)) = real_tools(&["libx264", "aac"]).await else {
        return;
    };
    // 10-bit: the video is encoded and starts exactly at 2 s.
    hls_real(&spawner, &tools, &["-pix_fmt", "yuv420p10le"], 0.0).await;
    // 8-bit with a key frame every second: the video is copied from a key frame at or before 2 s
    // (the MKV seek lands up to one before), and the sound starts with it.
    let keys = ["-g", "24", "-keyint_min", "24", "-sc_threshold", "0"];
    hls_real(&spawner, &tools, &keys, 1.0).await;
}

/// `early`: how much sooner than 2 s the copied video may start.
async fn hls_real(spawner: &Spawner, tools: &Detected, video: &[&str], early: f64) {
    let spawner = spawner.clone();
    let ffmpeg = tools.ffmpeg.clone().unwrap();
    let root = TempFolder::new();
    let input = root.path().join("input.mkv");
    let input_text = input.to_string_lossy().into_owned();
    let mut make: Vec<&str> = SURROUND_SOURCE.to_vec();
    if cfg!(windows) {
        make[3] = "testsrc2=s=320x180:r=24:d=12";
        make[7] = "sine=d=12:sample_rate=48000";
    } else {
        make[3] =
            "color=black:s=320x180:r=24:d=12,drawbox=c=white:t=fill:enable='between(t,5,5.25)'";
        make[7] = "sine=d=12:sample_rate=48000,volume=0:enable='not(between(t,5,5.25))'";
    }
    make.extend(["-map", "[a]", "-c:v", "libx264"]);
    make.extend(video);
    make.extend(["-c:a", "ac3", &input_text]);
    let made = ff(&spawner, &ffmpeg, &make).await;
    assert_eq!(made.0, Some(0), "{}", made.1);
    let ffprobe_path = tools.ffprobe.clone().unwrap();
    let info = probe_file(&spawner, &ffprobe_path, &input).await;
    let plan = plan_conversion(&info, FMP4, false);
    let http = FakeHttp::new();
    let (path, args_info, args_plan) = (input.clone(), info.clone(), plan.clone());
    let options = HlsOptions {
        spawner: spawner.clone(),
        ffmpeg: ffmpeg.clone(),
        args: Rc::new(move |e, output| {
            ffmpeg_args(&path, &args_info, &args_plan, 2.0, e, Some(output))
        }),
        encoders: Rc::new(|| vec![Some("libx264")]),
        encoder_failed: Rc::new(|_| {}),
        segments: Segments::Fmp4,
        first_segment: Duration::from_secs(60),
        http: http.clone(),
        headers: HeaderMap::new(),
        host: Some([127, 0, 0, 1].into()),
        root: root.path().to_owned(),
    };
    let hls = HlsConversion::new("/media/h/", options).unwrap();
    let dir = hls.dir().to_owned();
    let mut playlist = String::new();
    for _ in 0..600 {
        let reply = http.get("/media/h/index.m3u8").await.unwrap();
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(reply.headers["content-type"], super::hls::HLS_MIME);
        playlist = String::from_utf8(read_body(reply.body).await.unwrap().to_vec()).unwrap();
        if playlist.contains("#EXT-X-ENDLIST") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(playlist.contains("#EXT-X-ENDLIST"), "{playlist}");
    let init = playlist
        .split("URI=\"")
        .nth(1)
        .and_then(|r| r.split('"').next())
        .unwrap();
    assert!(init.starts_with("http://127.0.0.1:"), "{init}");
    let segments: Vec<&str> = playlist
        .lines()
        .filter(|l| l.starts_with("http://"))
        .collect();
    assert!(segments.len() >= 2, "{playlist}");
    // Each URL is a published file of the folder; the server answers ranges for those.
    let published = http.published();
    let file_of = |url: &str| {
        let path = url.split_once("4747").unwrap().1;
        match &published[path].0 {
            farscreen_core::testing::FakeContent::File(p) => p.clone(),
            farscreen_core::testing::FakeContent::Bytes(_) => panic!("a file"),
        }
    };
    let mut joined = std::fs::read(file_of(init)).unwrap();
    for s in &segments {
        joined.extend(std::fs::read(file_of(s)).unwrap());
    }
    let out = root.path().join("joined.mp4");
    std::fs::write(&out, joined).unwrap();
    let json = ffprobe(&spawner, &ffprobe_path, &out).await.unwrap();
    let streams = json["streams"].as_array().unwrap();
    let v = streams.iter().find(|s| s["codec_type"] == "video").unwrap();
    let a = streams.iter().find(|s| s["codec_type"] == "audio").unwrap();
    assert_eq!(
        (&v["codec_name"], &v["pix_fmt"]),
        (&json!("h264"), &json!("yuv420p"))
    );
    assert_eq!(
        (&a["codec_name"], &a["channels"]),
        (&json!("aac"), &json!(2))
    );
    let duration: f64 = json["format"]["duration"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let start = |s: &serde_json::Value| -> f64 {
        s["start_time"]
            .as_str()
            .and_then(|t| t.parse().ok())
            .unwrap_or(f64::NAN)
    };
    let (vs, as_) = (start(v), start(a));
    eprintln!("hls {video:?}: duration {duration}, video starts {vs}, sound {as_}");
    #[cfg(windows)]
    assert!((vs - as_).abs() < 0.15, "starts {vs} / {as_}");
    // The start times differ more with ffmpeg 4 of Ubuntu 22.04, so what is seen is compared with
    // what is heard.
    #[cfg(target_os = "linux")]
    {
        let (flash, beep) = flash_and_beep(&spawner, &ffmpeg, &out).await;
        assert!((flash - beep).abs() < 0.15, "seen {flash}, heard {beep}");
    }
    assert!(
        duration > 9.4 && duration < 10.6 + early,
        "duration {duration}"
    );

    // Release: URLs withdrawn and the folder removed.
    drop(hls);
    assert!(http.published().is_empty());
    assert_eq!(
        http.get("/media/h/index.m3u8").await.unwrap().status,
        StatusCode::NOT_FOUND
    );
    for _ in 0..50 {
        if !dir.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(!dir.exists());
}

/// When a black and silent film is white for the first time, and when it is loud.
#[cfg(target_os = "linux")]
async fn flash_and_beep(spawner: &Spawner, ffmpeg: &Path, film: &Path) -> (f64, f64) {
    let mut args = strings(["-hide_banner", "-nostdin", "-i", film.to_str().unwrap()]);
    args.extend(strings([
        "-vf",
        "blackdetect=d=0.1:pix_th=0.5",
        "-af",
        "silencedetect=n=-30dB:d=0.1",
        "-f",
        "null",
        "-",
    ]));
    let r = run(spawner, ffmpeg, &args, Duration::from_secs(60), 1 << 20).await;
    let first = |name: &str| -> f64 {
        let found = r.stderr.split_once(name).map(|(_, rest)| rest.trim_start());
        let number = found.and_then(|rest| rest.split([' ', '\n', '\r']).next());
        number
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("no {name} in {}", r.stderr))
    };
    (first("black_end:"), first("silence_end:"))
}

/// A conversion whose ffmpeg runs and writes nothing.
fn idle_hls(root: &Path) -> HlsConversion {
    try_idle_hls(root).unwrap()
}

fn try_idle_hls(root: &Path) -> std::io::Result<HlsConversion> {
    let fake = crate::tools::fake::FakeFfmpeg::new();
    *fake.script.borrow_mut() = Some(Rc::new(|_c| {}));
    let options = HlsOptions {
        spawner: fake.spawner(),
        ffmpeg: crate::tools::fake::FFMPEG.into(),
        args: Rc::new(|_, output| Ok(output)),
        encoders: Rc::new(|| vec![None]),
        encoder_failed: Rc::new(|_| {}),
        segments: Segments::Fmp4,
        first_segment: Duration::from_secs(1),
        http: FakeHttp::new(),
        headers: HeaderMap::new(),
        host: None,
        root: root.to_owned(),
    };
    HlsConversion::new("/media/h/", options)
}

/// Found in review: a delivery's lease can outlive the runtime (a service dropped after it), and
/// dropping the conversion then must not panic for want of a runtime to clean up on.
#[test]
fn a_conversion_dropped_after_the_runtime_is_gone_does_not_panic() {
    let root = TempFolder::new();
    let runtime = farscreen_core::local_runtime().unwrap();
    let hls = runtime.block_on(async {
        let hls = idle_hls(root.path());
        tokio::task::yield_now().await;
        hls
    });
    drop(runtime);
    let dir = hls.dir().to_owned();
    drop(hls);
    // Left for the next start, which removes folders whose process no longer runs.
    assert!(dir.exists());
}
