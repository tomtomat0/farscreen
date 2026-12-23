//! Cases 3 to 14 of `test/media/library.test.ts`, with the fake ffmpeg of `tools/fake.rs` and
//! core's `FakeHttp` in place of the real server. What needed the DLNA driver and its mock TV
//! (SOAP, a real HTTP server with ranges) is checked on the published file and its headers instead.

use super::*;
use crate::library::{Library, MediaDeps, MediaOptions};
use crate::tools::fake::{FFMPEG, FFPROBE, FakeChild, FakeFfmpeg};
use farscreen_core::testing::{
    FakeContent, FakeDriver, FakeHttp, FakeStore, TempFolder, fake_deps, read_body, receiver,
};
use farscreen_core::{BaseDeps, ConvertAudio, ConvertTarget, MediaLibrary};
use farscreen_model::SubtitleOrigin;
use futures_util::StreamExt;
use serde_json::json;
use std::sync::{Arc, Mutex};
use std::time::Instant;

fn data(name: &str) -> Vec<u8> {
    let path = format!("{}/tests/data/{name}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read(&path).unwrap_or_else(|e| panic!("{path}: {e}"))
}

async fn until(what: &str, check: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(3);
    while !check() {
        assert!(Instant::now() < end, "not reached in time: {what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

struct Rig {
    dir: TempFolder,
    base: BaseDeps,
    store: Rc<FakeStore>,
    http: Rc<FakeHttp>,
    ff: Rc<FakeFfmpeg>,
    decoded: Arc<Mutex<Option<Decoded>>>,
    library: Rc<Library>,
}

impl Rig {
    fn new(ffmpeg: bool, ffprobe: bool) -> Self {
        let (base, store, _clock) = fake_deps();
        let http = FakeHttp::new();
        let ff = FakeFfmpeg::new();
        let decoded = Arc::new(Mutex::new(None));
        ff.install(ffmpeg, ffprobe);
        let answer = decoded.clone();
        let deps = MediaDeps {
            base: base.clone(),
            http: http.clone(),
            decode_probe: Arc::new(move |_| *answer.lock().unwrap()),
        };
        let library = Library::new(deps, MediaOptions::default());
        FakeFfmpeg::uninstall();
        let dir = TempFolder::new();
        // Leftover-folder cleaning looks here, not in the real temp folder of this computer.
        let root = dir.path().join("convert");
        library.delivery.convert_root.replace(root);
        Self {
            dir,
            base,
            store,
            http,
            ff,
            decoded,
            library,
        }
    }

    fn file(&self, name: &str, bytes: impl AsRef<[u8]>) -> PathBuf {
        let path = self.dir.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }

    async fn add(&self, paths: &[&Path]) -> Vec<MediaItem> {
        let paths = paths.iter().map(|p| p.to_path_buf()).collect();
        self.library.add(paths).await.unwrap()
    }

    /// Windows decodes sound and picture of every file.
    fn windows_plays(&self, yes: bool) {
        let ready = Decoded {
            sound: Decodable::Ready,
            picture: Decodable::Ready,
        };
        *self.decoded.lock().unwrap() = yes.then_some(ready);
    }

    async fn prepare(
        &self,
        item: &MediaItem,
        receiver: &Receiver,
        driver: &Rc<FakeDriver>,
        start: f64,
    ) -> PreparedMedia {
        let driver: Rc<dyn ReceiverDriver> = driver.clone();
        self.library
            .prepare(item, receiver, driver, start)
            .await
            .unwrap()
    }

    async fn fetch(
        &self,
        url: &str,
        method: Method,
        headers: &[(&str, &str)],
        max: usize,
    ) -> Fetched {
        let path = url.strip_prefix("http://127.0.0.1:4747").unwrap_or(url);
        let mut map = HeaderMap::new();
        for (name, value) in headers {
            map.insert(
                HeaderName::from_bytes(name.as_bytes()).unwrap(),
                value.parse().unwrap(),
            );
        }
        let reply = self.http.request(method, path, map).await.unwrap();
        let body = match reply.body {
            Body::Live(mut stream) => {
                let mut all = Vec::new();
                while all.len() < max
                    && let Some(Ok(part)) = stream.next().await
                {
                    all.extend_from_slice(&part);
                }
                all
            }
            body => read_body(body).await.unwrap().to_vec(),
        };
        Fetched {
            status: reply.status,
            headers: reply.headers,
            body,
        }
    }

    async fn get(&self, url: &str) -> Fetched {
        self.fetch(url, Method::GET, &[], usize::MAX).await
    }

    /// The bytes or file behind a published URL.
    fn published(&self, url: &str) -> Option<(Vec<u8>, PublishOptions)> {
        let path = url.strip_prefix("http://127.0.0.1:4747")?;
        let (content, options) = self.http.published().get(path).cloned()?;
        let bytes = match content {
            FakeContent::Bytes(b) => b.to_vec(),
            FakeContent::File(p) => std::fs::read(p).ok()?,
        };
        Some((bytes, options))
    }
}

struct Fetched {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl Fetched {
    fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
    }
}

fn tv() -> Receiver {
    let mut tv = receiver("dlna:uuid:tv", ReceiverFamily::Dlna);
    tv.name = "Living Room TV".into();
    tv.host = "127.0.0.1".into();
    tv.capabilities.subtitles = Some(true);
    tv
}

fn browser() -> Receiver {
    let mut page = receiver("browser:x", ReceiverFamily::Browser);
    page.host = String::new();
    page.capabilities.subtitles = Some(true);
    page
}

fn driver(family: ReceiverFamily, support: MediaSupport, live: bool) -> Rc<FakeDriver> {
    let driver = FakeDriver::new(family);
    *driver.media_support.borrow_mut() = support;
    if !live {
        driver.formats.borrow_mut().clear();
    }
    driver
}

fn convert(reason: &str, target: ConvertTarget) -> MediaSupport {
    MediaSupport::Convert {
        reason: reason.into(),
        target,
    }
}

const MP4_TARGET: ConvertTarget = ConvertTarget {
    container: ConvertContainer::Mp4,
    h264: true,
    audio: ConvertAudio::Aac,
    max_audio_channels: 2,
    max_height: 1080,
    needs_ranges: false,
};
/// What the DLNA driver asks for a TV that takes MPEG-TS with AC-3.
const TV_TARGET: ConvertTarget = ConvertTarget {
    container: ConvertContainer::MpegTs,
    audio: ConvertAudio::Ac3,
    max_audio_channels: 6,
    ..MP4_TARGET
};
const MP3_TARGET: ConvertTarget = ConvertTarget {
    container: ConvertContainer::Mp3,
    h264: false,
    audio: ConvertAudio::Mp3,
    max_audio_channels: 2,
    max_height: 0,
    needs_ranges: false,
};

fn url_of(prepared: &PreparedMedia) -> (&LoadRequest, bool) {
    match prepared {
        PreparedMedia::Url {
            request, converted, ..
        } => (request, *converted),
        other => panic!("expected a URL, got {other:?}"),
    }
}

fn reason_of(prepared: &PreparedMedia) -> &str {
    match prepared {
        PreparedMedia::Unsupported { reason } => reason,
        other => panic!("expected a reason, got {other:?}"),
    }
}

fn input_of(prepared: &PreparedMedia) -> &FileInput {
    match prepared {
        PreparedMedia::Recapture { input } => input,
        other => panic!("expected re-capture, got {other:?}"),
    }
}

fn arg<'a>(child: &'a FakeChild, name: &str) -> &'a str {
    child.arg_after(name).unwrap_or("")
}

fn slice<'a>(child: &'a FakeChild, name: &str, n: usize) -> Vec<&'a str> {
    let i = child.args.iter().position(|a| a == name).unwrap();
    child.args[i..i + n].iter().map(String::as_str).collect()
}

// ---- case 3 ----------------------------------------------------------------------------------------

#[tokio::test(flavor = "local")]
async fn a_dlna_tv_plays_a_file_as_it_is_with_content_features_subtitles_cover_art_and_release() {
    let rig = Rig::new(false, false);
    rig.library.refresh_tools().await;
    let movie = rig.file("Clip.mp4", data("mp4-plain.mp4"));
    rig.file("Clip.de.srt", "1\n00:00:01,000 --> 00:00:02,000\nHallo\n");
    let song = rig.file("Track.mp3", data("mp3-xing-title-cover.mp3"));
    let items = rig.add(&[&movie, &song]).await;
    let (clip, track) = (&items[0], &items[1]);
    rig.library.set_current(Some(&clip.id));
    rig.library.set_subtitle(Some(&clip.subtitles[0].id));
    let dlna = driver(
        ReceiverFamily::Dlna,
        MediaSupport::Direct {
            mime: "video/mp4".into(),
        },
        true,
    );
    let prepared = rig.prepare(clip, &tv(), &dlna, 12.0).await;
    let (request, converted) = url_of(&prepared);
    let size = std::fs::metadata(&movie).unwrap().len();
    assert_eq!(
        (
            request.mime.as_str(),
            request.seekable,
            request.start_sec,
            request.size_bytes,
            converted
        ),
        ("video/mp4", true, Some(12.0), Some(size), false)
    );
    assert_eq!(request.duration_sec, clip.duration_sec);
    let subs: Vec<_> = request
        .subtitles
        .iter()
        .map(|s| (s.label.as_str(), s.language.as_deref()))
        .collect();
    assert_eq!(subs, [("German", Some("de"))]);
    assert_eq!(request.active_subtitle, Some(0));
    assert!(request.url.starts_with("http://127.0.0.1:4747/media/"));

    // What the TV gets: the file as it is, with DLNA headers and the caption URL.
    let (body, options) = rig.published(&request.url).unwrap();
    assert_eq!(body, data("mp4-plain.mp4"));
    let header = |name: &str| {
        options
            .headers
            .get(name)
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned()
    };
    assert!(header("contentfeatures.dlna.org").starts_with("DLNA.ORG_OP=01;DLNA.ORG_CI=0;"));
    assert_eq!(header("transfermode.dlna.org"), "Streaming");
    assert_eq!(header("captioninfo.sec"), request.subtitles[0].url);
    let (vtt, _) = rig.published(&request.subtitles[0].url).unwrap();
    assert_eq!(
        String::from_utf8(vtt).unwrap(),
        "WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nHallo\n"
    );

    // Music: cover art from the ID3 tag.
    let music = rig.prepare(track, &tv(), &dlna, 0.0).await;
    let art_url = url_of(&music).0.art_url.clone().unwrap();
    let (art, art_options) = rig.published(&art_url).unwrap();
    assert_eq!(art_options.mime, "image/jpeg");
    assert_eq!(art[..2], [0xff, 0xd8]);
    assert_eq!(rig.library.delivery.active(), 2);
    drop(prepared);
    drop(music);
    assert!(rig.published(&art_url).is_none());
    assert!(rig.http.published().is_empty());
    assert_eq!(rig.library.delivery.active(), 0);
}

// ---- case 4 ----------------------------------------------------------------------------------------

#[tokio::test(flavor = "local")]
async fn conversion_for_a_tv_arguments_seek_5_1_kept_one_process_per_stream_killed_on_hang_up() {
    let rig = Rig::new(true, true);
    rig.library.refresh_tools().await;
    let tools = rig.base.state.snapshot().tools.clone();
    assert_eq!(tools.ffmpeg_path.as_deref(), Some(FFMPEG));
    assert_eq!(tools.ffmpeg_version.as_deref(), Some("7.1-fake"));
    assert_eq!(tools.ffprobe_path.as_deref(), Some(FFPROBE));
    let path = rig.file("Film.mkv", data("mkv-plain.mkv"));
    let film = rig.add(&[&path]).await.remove(0);
    // ffprobe is "installed" but knows nothing about the file: the header data stays.
    assert_eq!(film.audio_codec.as_deref(), Some("eac3"));
    let dlna = driver(
        ReceiverFamily::Dlna,
        convert("The TV cannot play MKV.", TV_TARGET),
        true,
    );
    let prepared = rig.prepare(&film, &tv(), &dlna, 30.0).await;
    let (request, converted) = url_of(&prepared);
    let duration = film.duration_sec.map(|d| d - 30.0);
    assert_eq!(
        (
            request.mime.as_str(),
            request.seekable,
            request.start_sec,
            request.duration_sec,
            converted
        ),
        ("video/mp2t", false, None, duration, true)
    );
    let tail = request.url.rsplit_once("/media/").unwrap().1;
    assert!(
        tail.ends_with("/stream.ts") && tail.len() >= 24 + 10,
        "{tail}"
    );
    // Embedded text subtitles are offered once ffmpeg exists; bitmap ones are not.
    let embedded: Vec<_> = film
        .subtitles
        .iter()
        .map(|s| (s.label.as_str(), s.origin))
        .collect();
    assert_eq!(embedded, [("English SDH", SubtitleOrigin::Embedded)]);
    // Extracted at the file's own times (no -ss) and shifted by the 30 s the stream starts at.
    let track = &request.subtitles[0];
    let vtt = rig.get(&track.url).await;
    assert_eq!(
        String::from_utf8(vtt.body).unwrap(),
        "WEBVTT\n\n00:00:05.000 --> 00:00:06.500\nLater on\n"
    );
    let extraction = rig.ff.with_arg("webvtt").remove(0);
    assert!(!extraction.has("-ss"));

    let head = rig.fetch(&request.url, Method::HEAD, &[], 0).await;
    assert_eq!(head.status, StatusCode::OK);
    assert!(
        rig.ff.conversions().is_empty(),
        "HEAD must not start ffmpeg"
    );
    assert!(
        head.header("contentfeatures.dlna.org")
            .starts_with("DLNA.ORG_OP=00;DLNA.ORG_CI=1;")
    );

    let got = rig
        .fetch(&request.url, Method::GET, &[("range", "bytes=0-")], 8192)
        .await;
    assert_eq!(
        (got.status, got.header("content-type")),
        (StatusCode::OK, "video/mp2t")
    );
    assert!(got.body.len() >= 1024);
    let first = rig.ff.conversions().remove(0);
    let args = &first.args;
    let at = |name: &str| args.iter().position(|a| a == name).unwrap();
    assert!(at("-ss") < at("-i"));
    assert_eq!(arg(&first, "-ss"), "30.000");
    let input = format!("file:{}", path.display());
    assert_eq!(
        slice(&first, "-i", 6),
        ["-i", &input, "-map", "0:0", "-map", "0:1"]
    );
    assert_eq!(arg(&first, "-c:v"), "copy");
    assert_eq!(
        slice(&first, "-c:a", 6),
        ["-c:a", "ac3", "-b:a", "640k", "-ac", "6"]
    );
    assert_eq!(args[args.len() - 3..], ["-f", "mpegts", "pipe:1"]);
    // The TV hung up after a few kB: its ffmpeg is gone.
    until("the first ffmpeg ends", || first.killed.get()).await;

    // A second and a third request: only the newest keeps a process.
    let url = request.url.clone();
    let rig = Rc::new(rig);
    let a = tokio::task::spawn_local({
        let (rig, url) = (rig.clone(), url.clone());
        async move { rig.fetch(&url, Method::GET, &[], usize::MAX).await }
    });
    until("a second conversion", || rig.ff.conversions().len() == 2).await;
    let b = rig.fetch(&url, Method::GET, &[], 2048).await;
    assert_eq!(b.status, StatusCode::OK);
    a.await.unwrap();
    let conversions = rig.ff.conversions();
    assert!(conversions[1].killed.get());
    until("the third ffmpeg ends", || conversions[2].killed.get()).await;

    // Release while a download runs.
    let running = tokio::task::spawn_local({
        let (rig, url) = (rig.clone(), url.clone());
        async move { rig.fetch(&url, Method::GET, &[], usize::MAX).await }
    });
    until("a fourth conversion", || rig.ff.conversions().len() == 4).await;
    drop(prepared);
    running.await.unwrap();
    assert!(rig.ff.conversions()[3].killed.get());
    assert_eq!(rig.get(&url).await.status, StatusCode::NOT_FOUND);

    // Surround switched off: stereo.
    rig.store.change(|s| s.surround_passthrough = false);
    let stereo = rig.prepare(&film, &tv(), &dlna, 0.0).await;
    rig.fetch(&url_of(&stereo).0.url, Method::GET, &[], 100)
        .await;
    let last = rig.ff.conversions().pop().unwrap();
    assert!(!last.has("-ss"));
    assert_eq!(arg(&last, "-ac"), "2");
}

// ---- case 5 ----------------------------------------------------------------------------------------

#[tokio::test(flavor = "local")]
async fn video_encoding_hardware_probed_once_and_a_failing_one_replaced_by_software() {
    let rig = Rig::new(true, true);
    rig.library.refresh_tools().await;
    let path = rig.file("Clip.webm", data("webm-vp9-opus.webm"));
    let clip = rig.add(&[&path]).await.remove(0);
    let target = ConvertTarget {
        max_height: 100,
        ..MP4_TARGET
    };
    let page = driver(
        ReceiverFamily::Browser,
        convert("Cannot play VP9.", target),
        true,
    );
    let qsv_runs = Rc::new(Cell::new(0));
    let runs = qsv_runs.clone();
    *rig.ff.script.borrow_mut() = Some(Rc::new(move |c: Rc<FakeChild>| {
        if c.has("h264_qsv") {
            runs.set(runs.get() + 1);
            c.err("Error initializing output stream: device failed\n");
            return c.exit(Some(1));
        }
        c.out("ftyp-fragment");
        c.exit(Some(0));
    }));
    let prepared = rig.prepare(&clip, &browser(), &page, 0.0).await;
    let (request, _) = url_of(&prepared);
    assert_eq!((request.mime.as_str(), request.width), ("video/mp4", None));
    let res = rig.get(&request.url).await;
    assert_eq!(res.status, StatusCode::OK);
    assert_eq!(res.body, b"ftyp-fragment");
    let probes: Vec<_> = rig
        .ff
        .with_arg("lavfi")
        .iter()
        .map(|c| arg(c, "-c:v").to_owned())
        .collect();
    assert_eq!(probes, ["h264_nvenc", "h264_qsv"]);
    let runs = rig.ff.conversions();
    let used: Vec<_> = runs.iter().map(|c| arg(c, "-c:v")).collect();
    assert_eq!(used, ["h264_qsv", "libx264"]);
    assert_eq!(arg(&runs[1], "-vf"), "scale=-2:'min(100,ih)'");
    assert_eq!(arg(&runs[1], "-c:a"), "aac");
    assert_eq!(
        arg(&runs[1], "-movflags"),
        "+frag_keyframe+empty_moov+default_base_moof"
    );
    // The broken encoder is not tried again.
    rig.get(&request.url).await;
    assert_eq!(qsv_runs.get(), 1);
}

// ---- case 6 ----------------------------------------------------------------------------------------

#[tokio::test(flavor = "local")]
async fn without_ffmpeg_files_windows_plays_are_played_here_others_get_a_reason_naming_ffmpeg() {
    let rig = Rig::new(false, false);
    rig.library.refresh_tools().await;
    let webm = rig.file("Clip.webm", data("webm-vp9-opus.webm"));
    let old = rig.file("Old.avi", data("avi-2.avi"));
    let items = rig.add(&[&webm, &old]).await;
    let dlna = driver(
        ReceiverFamily::Dlna,
        convert("The TV cannot play WebM.", TV_TARGET),
        true,
    );
    rig.windows_plays(true);
    let here = rig.prepare(&items[0], &tv(), &dlna, 0.0).await;
    let input = input_of(&here);
    assert_eq!(
        (input.path.as_path(), input.ffmpeg.as_ref(), input.has_video),
        (webm.as_path(), None, true)
    );
    rig.windows_plays(false);
    let avi = driver(
        ReceiverFamily::Dlna,
        convert("The TV cannot play AVI.", MP4_TARGET),
        true,
    );
    let no = rig.prepare(&items[1], &tv(), &avi, 0.0).await;
    assert!(
        reason_of(&no).starts_with("The TV cannot play AVI. Install ffmpeg"),
        "{no:?}"
    );
    let no_live = driver(ReceiverFamily::Dlna, convert("Nope.", MP3_TARGET), false);
    assert!(reason_of(&rig.prepare(&items[0], &tv(), &no_live, 0.0).await).starts_with("Nope."));
    let mut gone = items[0].clone();
    gone.path = rig
        .dir
        .path()
        .join("nothing.webm")
        .to_string_lossy()
        .into_owned();
    let reason = rig.prepare(&gone, &tv(), &dlna, 0.0).await;
    assert!(reason_of(&reason).contains("no longer available"));
}

// ---- case 7 ----------------------------------------------------------------------------------------

#[tokio::test(flavor = "local")]
async fn a_speaker_that_takes_sound_only_live_gets_files_played_here_even_with_ffmpeg() {
    let rig = Rig::new(true, true);
    rig.library.refresh_tools().await;
    let song = rig
        .add(&[&rig.file("Track.mp3", data("mp3-song.mp3"))])
        .await
        .remove(0);
    let mut speaker = receiver("airplay:speaker", ReceiverFamily::Airplay);
    speaker.name = "Kitchen".into();
    let live = MediaSupport::Live {
        reason: "Kitchen takes sound only live.".into(),
    };
    let sink = driver(ReceiverFamily::Airplay, live, true);
    rig.windows_plays(true);
    let prepared = rig.prepare(&song, &speaker, &sink, 0.0).await;
    let input = input_of(&prepared);
    assert_eq!(
        (input.has_video, input.start_sec, input.ffmpeg.as_ref()),
        (false, 0.0, None)
    );
    assert!(rig.ff.conversions().is_empty());
    // A driver that says "convert" gets a URL.
    *sink.media_support.borrow_mut() = convert("MP3 only.", MP3_TARGET);
    assert!(matches!(
        rig.prepare(&song, &speaker, &sink, 0.0).await,
        PreparedMedia::Url { .. }
    ));
    // "live" for a picture has nothing to play.
    *sink.media_support.borrow_mut() = MediaSupport::Live {
        reason: "Live only.".into(),
    };
    let photo = rig
        .add(&[&rig.file("Pic.png", data("png-64x32.png"))])
        .await
        .remove(0);
    let picture = rig.prepare(&photo, &speaker, &sink, 0.0).await;
    assert!(matches!(picture, PreparedMedia::Unsupported { .. }));
}

// ---- case 8 ----------------------------------------------------------------------------------------

#[tokio::test(flavor = "local")]
async fn a_live_only_receiver_and_a_file_windows_cannot_decode_is_decoded_by_ffmpeg_for_the_engine()
{
    let rig = Rig::new(true, true);
    rig.library.refresh_tools().await;
    let old = rig
        .add(&[&rig.file("Old.avi", data("avi-2.avi"))])
        .await
        .remove(0);
    let mut speaker = receiver("airplay:speaker", ReceiverFamily::Airplay);
    speaker.capabilities.live_video = true;
    let sink = driver(
        ReceiverFamily::Airplay,
        MediaSupport::Live {
            reason: "Live only.".into(),
        },
        true,
    );
    let prepared = rig.prepare(&old, &speaker, &sink, 12.0).await;
    let input = input_of(&prepared);
    assert_eq!(
        input.start_sec, 12.0,
        "the engine starts where playback resumes"
    );
    assert_eq!(input.ffmpeg.as_deref(), Some(Path::new(FFMPEG)));
    // In Rust the engine decodes with ffmpeg itself: nothing is converted on loopback.
    assert!(rig.ff.conversions().is_empty());
    rig.store.change(|s| s.convert_unsupported_media = false);
    let off = rig.prepare(&old, &speaker, &sink, 0.0).await;
    // With conversion turned off the reason says how to fix it.
    #[cfg(windows)]
    assert!(
        reason_of(&off).starts_with("Live only. Turn on \"Convert files"),
        "{off:?}"
    );
    // The setting is about converting for devices, and here nothing else decodes.
    #[cfg(target_os = "linux")]
    {
        assert_eq!(input_of(&off).ffmpeg.as_deref(), Some(Path::new(FFMPEG)));
        assert!(rig.ff.conversions().is_empty());
    }
}

/// Without ffmpeg the setting is not the reason.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "local")]
async fn only_ffmpeg_is_missing_when_farscreen_cannot_play_a_file_itself() {
    let rig = Rig::new(false, false);
    rig.library.refresh_tools().await;
    rig.store.change(|s| s.convert_unsupported_media = false);
    let old = rig
        .add(&[&rig.file("Old.avi", data("avi-2.avi"))])
        .await
        .remove(0);
    let support = MediaSupport::Live {
        reason: "Live only.".into(),
    };
    let speaker = receiver("airplay:speaker", ReceiverFamily::Airplay);
    let sink = driver(ReceiverFamily::Airplay, support, true);
    let no = rig.prepare(&old, &speaker, &sink, 0.0).await;
    assert_eq!(reason_of(&no), format!("Live only. {}", super::FFMPEG_HINT));
}

// ---- case 9 ----------------------------------------------------------------------------------------

#[tokio::test(flavor = "local")]
async fn a_converted_stream_refuses_to_resume_in_the_middle_and_keeps_the_running_conversion() {
    let rig = Rc::new(Rig::new(true, true));
    rig.library.refresh_tools().await;
    let old = rig
        .add(&[&rig.file("Old.avi", data("avi-2.avi"))])
        .await
        .remove(0);
    let tv_driver = driver(ReceiverFamily::Dlna, convert("No AVI.", TV_TARGET), true);
    let prepared = rig.prepare(&old, &tv(), &tv_driver, 0.0).await;
    let url = url_of(&prepared).0.url.clone();
    let playing = tokio::task::spawn_local({
        let (rig, url) = (rig.clone(), url.clone());
        async move {
            rig.fetch(&url, Method::GET, &[("range", "bytes=0-")], usize::MAX)
                .await
        }
    });
    until("a conversion", || rig.ff.conversions().len() == 1).await;
    // A player that lost its connection asks for the rest; a new conversion would not be the rest.
    let resumed = rig
        .fetch(&url, Method::GET, &[("range", "bytes=5000-")], 4096)
        .await;
    assert_eq!(resumed.status, StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(resumed.header("content-range"), "bytes */*");
    let conversions = rig.ff.conversions();
    assert_eq!((conversions.len(), conversions[0].killed.get()), (1, false));
    drop(prepared);
    playing.await.unwrap();
    assert!(conversions[0].killed.get());
}

// ---- case 10 ---------------------------------------------------------------------------------------

#[tokio::test(flavor = "local")]
async fn a_receiver_whose_driver_does_not_say_it_shows_subtitles_gets_no_tracks() {
    let rig = Rig::new(false, false);
    rig.library.refresh_tools().await;
    let movie = rig.file("Clip.mp4", data("mp4-plain.mp4"));
    rig.file("Clip.de.srt", "1\n00:00:01,000 --> 00:00:02,000\nHallo\n");
    let clip = rig.add(&[&movie]).await.remove(0);
    rig.library.set_subtitle(Some(&clip.subtitles[0].id));
    let direct = driver(
        ReceiverFamily::Airplay,
        MediaSupport::Direct {
            mime: "video/mp4".into(),
        },
        true,
    );
    let mut atv = receiver("airplay:atv", ReceiverFamily::Airplay);
    for (shows, tracks) in [(None, 0), (Some(false), 0), (Some(true), 1)] {
        // The capability decides, not the family.
        atv.capabilities.subtitles = shows;
        let prepared = rig.prepare(&clip, &atv, &direct, 0.0).await;
        assert_eq!(url_of(&prepared).0.subtitles.len(), tracks, "{shows:?}");
        atv.family = ReceiverFamily::Dlna;
    }
}

// ---- case 11 ---------------------------------------------------------------------------------------

#[tokio::test(flavor = "local")]
async fn conversion_switched_off_in_settings_names_the_setting() {
    let rig = Rig::new(true, true);
    rig.library.refresh_tools().await;
    rig.store.change(|s| s.convert_unsupported_media = false);
    let old = rig
        .add(&[&rig.file("Old.avi", data("avi-2.avi"))])
        .await
        .remove(0);
    // Linux sends it live to a TV that takes that.
    let live = cfg!(windows);
    let tv_driver = driver(ReceiverFamily::Dlna, convert("No AVI.", MP4_TARGET), live);
    let no = rig.prepare(&old, &tv(), &tv_driver, 0.0).await;
    assert!(reason_of(&no).contains("Turn on \"Convert files a device cannot play\""));
    assert!(rig.ff.conversions().is_empty());
}

// ---- case 12 ---------------------------------------------------------------------------------------

#[tokio::test(flavor = "local")]
async fn ffprobe_details_win_damaged_headers_are_rescued_and_embedded_subtitles_extracted_on_request()
 {
    let rig = Rig::new(true, true);
    let path = rig.file("Show.mkv", data("mkv-plain.mkv"));
    let mut broken_bytes = vec![0x1a, 0x45, 0xdf, 0xa3];
    broken_bytes.extend((0..200u32).map(|i| (i * 37 % 251) as u8));
    let broken = rig.file("Broken.mkv", broken_bytes);
    rig.ff.probes.borrow_mut().insert(path.clone(), json!({
        "streams": [
            { "index": 0, "codec_type": "video", "codec_name": "h264", "width": 1920, "height": 800, "pix_fmt": "yuv420p" },
            { "index": 1, "codec_type": "audio", "codec_name": "aac", "channels": 2 },
            { "index": 2, "codec_type": "subtitle", "codec_name": "ass", "tags": { "language": "jpn" } },
            { "index": 3, "codec_type": "subtitle", "codec_name": "hdmv_pgs_subtitle" },
        ],
        "format": { "duration": "1500.5" },
    }));
    rig.ff.probes.borrow_mut().insert(
        broken.clone(),
        json!({
            "streams": [{ "index": 0, "codec_type": "audio", "codec_name": "mp3", "channels": 2 }],
            "format": { "duration": "3" },
        }),
    );
    rig.library.refresh_tools().await;
    let items = rig.add(&[&path, &broken]).await;
    let (show, rescued) = (&items[0], &items[1]);
    assert_eq!(
        (show.audio_codec.as_deref(), show.height, show.duration_sec),
        (Some("aac"), Some(800), Some(1500.5))
    );
    let subs: Vec<_> = show
        .subtitles
        .iter()
        .map(|s| (s.label.as_str(), s.language.as_deref()))
        .collect();
    assert_eq!(subs, [("Japanese", Some("ja"))]);
    assert_eq!(rescued.error, None);
    assert_eq!(
        (rescued.kind, rescued.audio_codec.as_deref()),
        (MediaKind::Audio, Some("mp3"))
    );

    rig.library.set_current(Some(&show.id));
    rig.library.set_subtitle(Some(&show.subtitles[0].id));
    let direct = driver(
        ReceiverFamily::Browser,
        MediaSupport::Direct {
            mime: "video/x-matroska".into(),
        },
        true,
    );
    let prepared = rig.prepare(show, &browser(), &direct, 0.0).await;
    let request = url_of(&prepared).0;
    let sub = &request.subtitles[request.active_subtitle.unwrap()];
    let vtt = rig.get(&sub.url).await;
    assert_eq!(vtt.status, StatusCode::OK);
    assert_eq!(vtt.header("content-type"), "text/vtt; charset=utf-8");
    let text = String::from_utf8(vtt.body).unwrap();
    assert!(
        text.starts_with("WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nFrom the file"),
        "{text}"
    );
    let extraction = rig.ff.with_arg("webvtt").remove(0);
    assert_eq!(slice(&extraction, "-map", 2), ["-map", "0:2"]);
    rig.get(&sub.url).await; // kept: no second ffmpeg
    assert_eq!(rig.ff.with_arg("webvtt").len(), 1);
    let sub_url = sub.url.clone();
    drop(prepared);
    assert_eq!(rig.get(&sub_url).await.status, StatusCode::NOT_FOUND);

    // Another item becomes current: the subtitle language is kept when it has one, else cleared.
    rig.library.set_current(Some(&rescued.id));
    assert_eq!(rig.library.queue().subtitle_id, None);
}

// ---- case 13 ---------------------------------------------------------------------------------------

#[tokio::test(flavor = "local")]
async fn quitting_releases_every_delivery_and_stops_running_conversions() {
    let rig = Rc::new(Rig::new(true, true));
    rig.library.refresh_tools().await;
    let film = rig
        .add(&[&rig.file("Film.mkv", data("mkv-plain.mkv"))])
        .await
        .remove(0);
    let tv_driver = driver(ReceiverFamily::Dlna, convert("No MKV.", TV_TARGET), true);
    let prepared = rig.prepare(&film, &tv(), &tv_driver, 0.0).await;
    let url = url_of(&prepared).0.url.clone();
    let download = tokio::task::spawn_local({
        let rig = rig.clone();
        async move { rig.fetch(&url, Method::GET, &[], usize::MAX).await }
    });
    until("a conversion", || rig.ff.conversions().len() == 1).await;
    rig.library.close();
    rig.library.close();
    download.await.unwrap();
    assert!(rig.ff.conversions()[0].killed.get());
    assert_eq!(rig.library.delivery.active(), 0);
    let after = rig.prepare(&film, &tv(), &tv_driver, 0.0).await;
    assert_eq!(reason_of(&after), "Farscreen is closing.");
    drop(prepared);
}

// ---- case 14 ---------------------------------------------------------------------------------------

#[tokio::test(flavor = "local")]
async fn a_request_for_a_converted_stream_that_never_produces_data_times_out_cleanly() {
    let rig = Rig::new(true, true);
    rig.library
        .delivery
        .first_byte
        .set(Duration::from_millis(100));
    rig.library.refresh_tools().await;
    let film = rig
        .add(&[&rig.file("Film.mkv", data("mkv-plain.mkv"))])
        .await
        .remove(0);
    *rig.ff.script.borrow_mut() = Some(Rc::new(|_c: Rc<FakeChild>| {})); // ffmpeg hangs silently
    let tv_driver = driver(ReceiverFamily::Dlna, convert("No MKV.", TV_TARGET), true);
    let prepared = rig.prepare(&film, &tv(), &tv_driver, 0.0).await;
    let res = rig.get(&url_of(&prepared).0.url).await;
    assert_eq!(res.status, StatusCode::GATEWAY_TIMEOUT);
    assert!(rig.ff.conversions()[0].killed.get());
}

// ---- beyond the TypeScript ------------------------------------------------------------------------

#[test]
fn windows_must_decode_every_track_our_own_parse_found() {
    let ready = |sound, picture| Some(Decoded { sound, picture });
    let mut film = ProbeInfo::empty(
        crate::formats::Container::Matroska,
        MediaKind::Video,
        "video/x-matroska",
    );
    film.video = Some(VideoStream::default());
    film.audio.push(crate::formats::AudioStream::default());
    use Decodable::{Missing, Ready, Unreadable};
    assert!(windows_can_play(ready(Ready, Ready), &film));
    // FFV1 in MKV: Windows does not list the picture track at all.
    assert!(!windows_can_play(ready(Ready, Missing), &film));
    assert!(!windows_can_play(ready(Unreadable, Ready), &film));
    assert!(!windows_can_play(None, &film));
    let mut song = ProbeInfo::empty(
        crate::formats::Container::Mp3,
        MediaKind::Audio,
        "audio/mpeg",
    );
    song.audio.push(crate::formats::AudioStream::default());
    assert!(windows_can_play(ready(Ready, Missing), &song));
    assert!(!windows_can_play(ready(Missing, Missing), &song));
}

#[tokio::test(flavor = "local")]
async fn hostile_ffprobe_answers_and_file_names_reach_nothing_but_a_local_file() {
    let rig = Rig::new(true, true);
    // Windows refuses | and : in names; what is left still looks like options to ffmpeg.
    let name = if cfg!(windows) {
        "-i concat;a,b -f hls x.mkv"
    } else {
        "concat:a|b -i http:\\\\x \n-f hls x.mkv"
    };
    let path = rig.file(name, data("mkv-plain.mkv"));
    rig.ff.probes.borrow_mut().insert(path.clone(), json!({
        "streams": [{ "index": "0; rm", "codec_type": "video", "codec_name": "h264\n-i http://x", "width": -5, "height": 1e300 }],
        "format": { "duration": "NaN" },
    }));
    rig.library.refresh_tools().await;
    let film = rig.add(&[&path]).await.remove(0);
    assert!(film.duration_sec.is_none_or(f64::is_finite));
    let tv_driver = driver(ReceiverFamily::Dlna, convert("No MKV.", TV_TARGET), true);
    let prepared = rig.prepare(&film, &tv(), &tv_driver, 0.0).await;
    rig.fetch(&url_of(&prepared).0.url, Method::GET, &[], 10)
        .await;
    let run = rig.ff.conversions().remove(0);
    assert_eq!(
        slice(&run, "-protocol_whitelist", 4)[1..],
        ["file", "-i", &format!("file:{}", path.display())]
    );
    assert!(run.args.iter().all(|a| !a.contains("http://")));
    #[cfg(target_os = "linux")]
    assert_eq!(film.name, name, "a backslash is a part of the name");
}

// ---- found in review --------------------------------------------------------------------------------

/// A TV that read a little and then stopped reading: the server waits on its socket and never
/// polls the body again (stalled live clients, ARCHITECTURE 4.2). The body is returned unpolled.
async fn stalled_download(rig: &Rig, url: &str) -> farscreen_core::ByteStream {
    let path = url.strip_prefix("http://127.0.0.1:4747").unwrap();
    let reply = rig
        .http
        .request(Method::GET, path, HeaderMap::new())
        .await
        .unwrap();
    let Body::Live(mut stream) = reply.body else {
        panic!("expected a live body")
    };
    assert!(matches!(stream.next().await, Some(Ok(_))));
    stream
}

#[tokio::test(flavor = "local")]
async fn a_stalled_download_keeps_no_ffmpeg_after_a_newer_request_a_release_or_quitting() {
    let rig = Rig::new(true, true);
    rig.library.refresh_tools().await;
    let film = rig
        .add(&[&rig.file("Film.mkv", data("mkv-plain.mkv"))])
        .await
        .remove(0);
    let tv_driver = driver(ReceiverFamily::Dlna, convert("No MKV.", TV_TARGET), true);
    let prepared = rig.prepare(&film, &tv(), &tv_driver, 0.0).await;
    let url = url_of(&prepared).0.url.clone();
    let first = stalled_download(&rig, &url).await;
    // The TV opens the URL again: the newest request plays, the stalled one's ffmpeg goes.
    let second = stalled_download(&rig, &url).await;
    until("the replaced ffmpeg ends", || {
        rig.ff.conversions()[0].killed.get()
    })
    .await;
    drop(prepared);
    until("the released ffmpeg ends", || {
        rig.ff.conversions()[1].killed.get()
    })
    .await;
    let again = rig.prepare(&film, &tv(), &tv_driver, 0.0).await;
    let third = stalled_download(&rig, &url_of(&again).0.url).await;
    rig.library.close();
    until("ffmpeg ends on quit", || {
        rig.ff.conversions()[2].killed.get()
    })
    .await;
    drop((first, second, third, again));
}

#[tokio::test(flavor = "local")]
async fn an_embedded_subtitle_extraction_ends_with_its_delivery() {
    let rig = Rc::new(Rig::new(true, true));
    rig.library.refresh_tools().await;
    let film = rig
        .add(&[&rig.file("Film.mkv", data("mkv-plain.mkv"))])
        .await
        .remove(0);
    *rig.ff.script.borrow_mut() = Some(Rc::new(|_c: Rc<FakeChild>| {})); // ffmpeg hangs
    let tv_driver = driver(ReceiverFamily::Dlna, convert("No MKV.", TV_TARGET), true);
    let prepared = rig.prepare(&film, &tv(), &tv_driver, 0.0).await;
    let sub_url = url_of(&prepared).0.subtitles[0].url.clone();
    let waiting = tokio::task::spawn_local({
        let rig = rig.clone();
        async move { rig.get(&sub_url).await }
    });
    until("an extraction runs", || {
        rig.ff.with_arg("webvtt").len() == 1
    })
    .await;
    drop(prepared);
    until("the extraction ends", || {
        rig.ff.with_arg("webvtt")[0].killed.get()
    })
    .await;
    waiting.abort();
}
