//! Ported from the queue part of `test/media/library.test.ts`: the first two cases. The others
//! deliver files to receivers and belong to package 15.

use super::*;
use farscreen_core::testing::{FakeHttp, FakeStore, TempFolder, fake_deps};
use std::cell::RefCell;

fn data(name: &str) -> Vec<u8> {
    let path = format!("{}/tests/data/{name}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read(&path).unwrap_or_else(|e| panic!("{path}: {e}"))
}

struct Rig {
    dir: TempFolder,
    base: BaseDeps,
    store: Rc<FakeStore>,
    library: Rc<Library>,
}

impl Rig {
    fn new() -> Self {
        let (base, store, _clock) = fake_deps();
        let library = library(&base);
        Self {
            dir: TempFolder::new(),
            base,
            store,
            library,
        }
    }

    /// A library after a restart: the same store, a new bus and state.
    fn restart(&self) -> (BaseDeps, Rc<Library>) {
        let store: Rc<dyn farscreen_core::Store> = self.store.clone();
        let base = BaseDeps::new((*self.base.app).clone(), store, self.base.clock.clone());
        let library = library(&base);
        (base, library)
    }

    fn file(&self, name: &str, bytes: impl AsRef<[u8]>) -> String {
        let path = self.dir.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        path.to_string_lossy().into_owned()
    }

    fn saved(&self) -> Option<Value> {
        farscreen_core::Store::value(&*self.store, QUEUE_KEY)
    }
}

fn library(base: &BaseDeps) -> Rc<Library> {
    let deps = MediaDeps {
        base: base.clone(),
        http: FakeHttp::new(),
        decode_probe: Arc::new(|_| None),
    };
    Library::new(deps, MediaOptions::default())
}

/// Adding comes from the panel; the rest from a phone remote, as in the TypeScript test.
async fn run(base: &BaseDeps, command: Command) -> farscreen_model::CommandResult {
    let origin = match command {
        Command::MediaAdd { .. } => CommandOrigin::Panel,
        _ => CommandOrigin::Remote,
    };
    base.bus.execute(command, origin).await
}

fn add(paths: &[&str], play: Option<bool>) -> Command {
    Command::MediaAdd {
        paths: paths.iter().map(|p| (*p).to_owned()).collect(),
        play,
    }
}

#[tokio::test(flavor = "local")]
async fn adding_files_probing_sidecars_cover_art_refusals_and_the_notice_for_skipped_files() {
    let rig = Rig::new();
    rig.library.refresh_tools().await;
    let movie = rig.file("Movie.mkv", data("mkv-plain.mkv"));
    rig.file("Movie.en.srt", "1\n00:00:01,000 --> 00:00:02,000\nHi\n");
    rig.file(
        "Movie.en.forced.srt",
        "1\n00:00:01,000 --> 00:00:02,000\nHi\n",
    );
    let song = rig.file("Song.mp3", data("mp3-song.mp3"));
    let photo = rig.file("Photo.JPG", data("jpeg-640x480.jpg"));
    let heic = rig.file("IMG_0001.HEIC", data("heic.heic"));
    let folder = rig.dir.path().join("Folder");
    std::fs::create_dir(&folder).unwrap();
    let folder = folder.to_string_lossy().into_owned();
    let gone = rig
        .dir
        .path()
        .join("gone.mp4")
        .to_string_lossy()
        .into_owned();
    let paths = [
        &*movie,
        &*song,
        &*photo,
        &*heic,
        &*folder,
        &*gone,
        "relative.mp4",
    ];
    let result = run(&rig.base, add(&paths, None)).await;
    assert!(result.ok, "{result:?}");
    let notices = rig.base.notices.list();
    let text = &notices[0].text;
    assert!(
        text.starts_with("4 files were skipped. \"IMG_0001.HEIC\" is a HEIC picture"),
        "{text}"
    );
    let items = rig.library.items();
    assert_eq!(items.len(), 3);
    let (m, s, p) = (&items[0], &items[1], &items[2]);
    assert_eq!(m.kind, MediaKind::Video);
    assert_eq!(m.video_codec.as_deref(), Some("h264"));
    assert_eq!(m.audio_codec.as_deref(), Some("eac3"));
    assert_eq!((m.audio_channels, m.duration_sec), (Some(6), Some(125.0)));
    assert_eq!((m.title.as_str(), m.width), ("Big Film", Some(1280)));
    // Embedded subtitles need ffmpeg, which is missing here.
    let tracks: Vec<_> = m
        .subtitles
        .iter()
        .map(|t| (t.label.as_str(), t.language.as_deref(), t.origin))
        .collect();
    assert_eq!(
        tracks,
        [
            ("English", Some("en"), SubtitleOrigin::Sidecar),
            ("English (forced)", Some("en"), SubtitleOrigin::Sidecar)
        ]
    );
    let audio = m.audio_tracks.as_ref().unwrap();
    assert_eq!(audio[0].language.as_deref(), Some("de"));
    assert_eq!(
        (s.kind, s.title.as_str(), s.mime.as_str()),
        (MediaKind::Audio, "My Song", "audio/mpeg")
    );
    assert_eq!((p.kind, p.mime.as_str()), (MediaKind::Image, "image/jpeg"));
    assert_eq!((p.width, p.height), (Some(640), Some(480)));
    assert!(p.subtitles.is_empty());
    let none = run(&rig.base, add(&[&heic], None)).await;
    assert!(!none.ok);
    let error = none.error.unwrap();
    assert!(
        error.contains("HEIC picture") && error.contains("Save it as JPEG"),
        "{error}"
    );
    let empty = run(&rig.base, add(&[], None)).await;
    assert_eq!(empty.error.as_deref(), Some("No files were given."));
    assert_eq!(rig.base.state.snapshot().tools.ffmpeg_path, None);
    // The failed items name their file and give the reason.
    let failed = rig.library.add(vec![PathBuf::from(&folder)]).await.unwrap();
    let reason = failed[0].error.as_deref().unwrap();
    assert!(
        reason.ends_with("is a folder. Add the files inside it instead."),
        "{reason}"
    );
}

#[tokio::test(flavor = "local")]
async fn the_queue_survives_a_restart_commands_remove_current_play_right_away() {
    let rig = Rig::new();
    rig.library.refresh_tools().await;
    let paths = [
        rig.file("a.mp4", data("mp4-plain.mp4")),
        rig.file("b.mp3", data("mp3-plain.mp3")),
        rig.file("c.flac", data("flac-plain.flac")),
    ];
    let played = Rc::new(RefCell::new(Vec::new()));
    rig.base.bus.register(&[CommandType::MediaPlay], {
        let played = played.clone();
        move |command, _| {
            if let Command::MediaPlay { item_id } = command {
                played.borrow_mut().push(item_id.unwrap_or_default());
            }
            Box::pin(ready(Ok(())))
        }
    });
    let all: Vec<&str> = paths.iter().map(String::as_str).collect();
    assert!(run(&rig.base, add(&all, Some(true))).await.ok);
    let items = rig.library.items();
    let (a, b, c) = (&items[0], &items[1], &items[2]);
    assert_eq!(*played.borrow(), [a.id.as_str()]);
    let moved = Command::MediaMove {
        item_id: c.id.clone(),
        to_index: 0,
    };
    assert!(run(&rig.base, moved).await.ok);
    let order: Vec<_> = rig.library.items().into_iter().map(|i| i.id).collect();
    assert_eq!(order, [c.id.clone(), a.id.clone(), b.id.clone()]);
    let gone = Command::MediaMove {
        item_id: "nope".into(),
        to_index: 0,
    };
    assert!(!run(&rig.base, gone).await.ok);
    let repeat = Command::MediaSetRepeat {
        repeat: RepeatMode::All,
    };
    assert!(run(&rig.base, repeat).await.ok);
    rig.library.set_current(Some(&a.id));
    assert_eq!(
        rig.library.next_item(false).map(|i| i.id),
        Some(b.id.clone())
    );
    assert_eq!(
        rig.library.previous_item().map(|i| i.id),
        Some(c.id.clone())
    );
    let remove = Command::MediaRemove {
        item_id: a.id.clone(),
    };
    assert!(run(&rig.base, remove).await.ok);
    assert_eq!(rig.library.current_id(), None);
    assert_eq!(
        rig.library.next_item(true).map(|i| i.id),
        Some(b.id.clone())
    );
    assert_eq!(
        rig.saved(),
        Some(
            json!({ "version": 1, "paths": [paths[2], paths[1]], "repeat": "all", "shuffle": false })
        )
    );

    // Restart with the same store; a file disappeared meanwhile.
    std::fs::remove_file(&paths[1]).unwrap();
    let (base, again) = rig.restart();
    assert!(again.items().is_empty()); // making it does no I/O
    again.refresh_tools().await;
    let added = again.add(vec![PathBuf::from(&paths[0])]).await.unwrap(); // after the restore
    let order: Vec<_> = again.items().into_iter().map(|i| i.path).collect();
    assert_eq!(order, [paths[2].clone(), paths[0].clone()]);
    assert_eq!(added[0].path, paths[0]);
    assert_eq!(again.repeat(), RepeatMode::All);
    assert_ne!(again.items()[0].id, c.id);
    assert!(run(&base, Command::MediaClear).await.ok);
    assert!(again.items().is_empty());
    assert_eq!(rig.saved().unwrap()["paths"], json!([]));
    again.close();

    let saved =
        json!({ "version": 1, "paths": [paths[2], paths[0]], "repeat": "off", "shuffle": false });
    farscreen_core::Store::set_value(&*rig.store, QUEUE_KEY, Some(saved));
    // Changes before the saved queue was read back must not overwrite it.
    let (_base, early) = rig.restart();
    early.set_shuffle(true);
    early.set_repeat(RepeatMode::One);
    assert_eq!(
        rig.saved().unwrap()["paths"].as_array().map(Vec::len),
        Some(2)
    );
    early.close();
    // Adding without refresh_tools first still restores before adding: no duplicates later.
    let (_base, direct) = rig.restart();
    direct.add(vec![PathBuf::from(&paths[0])]).await.unwrap();
    let order: Vec<_> = direct.items().into_iter().map(|i| i.path).collect();
    assert_eq!(
        order,
        [paths[2].clone(), paths[0].clone(), paths[0].clone()]
    );
    direct.close();
}

#[tokio::test(flavor = "local")]
async fn subtitle_choice_follows_the_language_and_embedded_tracks_need_ffmpeg() {
    let rig = Rig::new();
    let one = rig.file("One.mkv", data("mkv-plain.mkv"));
    rig.file("One.de.srt", "1\n00:00:01,000 --> 00:00:02,000\nHallo\n");
    let two = rig.file("Two.mkv", data("mkv-plain.mkv"));
    rig.file("Two.en.srt", "1\n00:00:01,000 --> 00:00:02,000\nHi\n");
    rig.file("Two.de.srt", "1\n00:00:01,000 --> 00:00:02,000\nHallo\n");
    rig.library.add(vec![one.into(), two.into()]).await.unwrap();
    let items = rig.library.items();
    let german = |i: &MediaItem| {
        let track = i
            .subtitles
            .iter()
            .find(|t| t.language.as_deref() == Some("de"));
        track.map(|t| t.id.clone())
    };
    rig.library.set_current(Some(&items[0].id));
    rig.library.set_subtitle(german(&items[0]).as_deref());
    rig.library.set_current(Some(&items[1].id));
    assert_eq!(rig.library.queue().subtitle_id, german(&items[1]));
    rig.library.set_subtitle(Some("unknown.s0"));
    assert_eq!(rig.library.queue().subtitle_id, german(&items[1]));

    // With ffmpeg the subtitle stream inside the file shows up too.
    let tools = ToolsInfo {
        ffmpeg_path: Some("C:/ffmpeg/ffmpeg.exe".into()),
        ..ToolsInfo::default()
    };
    rig.library.set_tools(tools, None);
    let first = &rig.library.items()[0];
    let labels: Vec<_> = first
        .subtitles
        .iter()
        .map(|t| (t.label.as_str(), t.origin))
        .collect();
    assert_eq!(
        labels,
        [
            ("German", SubtitleOrigin::Sidecar),
            ("English SDH", SubtitleOrigin::Embedded)
        ]
    );
    let entry = rig.library.entry(&first.id).unwrap();
    assert!(entry.art.is_none() && entry.sidecars.len() == 1);
    rig.library.remove(&rig.library.items()[1].id.clone());
    assert_eq!(rig.library.queue().subtitle_id, None);
}

#[tokio::test(flavor = "local")]
async fn ffprobe_rescues_damaged_headers_and_its_details_win() {
    let rig = Rig::new();
    let ffprobe: Ffprobe = Rc::new(|path: PathBuf| {
        let film = path.to_string_lossy().ends_with("broken.mp4");
        let json = json!({
            "streams": [
                { "index": 0, "codec_type": "video", "codec_name": "hevc", "width": 3840, "height": 2160 },
                { "index": 1, "codec_type": "audio", "codec_name": "aac", "channels": 2 },
            ],
            "format": { "duration": "12.5" },
        });
        Box::pin(ready(film.then_some(json)))
    });
    rig.library.set_tools(ToolsInfo::default(), Some(ffprobe));
    let broken = rig.file("broken.mp4", b"hello world, plain text");
    let song = rig.file("song.mp3", data("mp3-plain.mp3"));
    let added = rig
        .library
        .add(vec![broken.into(), song.into()])
        .await
        .unwrap();
    assert_eq!(added[0].error, None);
    assert_eq!(added[0].video_codec.as_deref(), Some("hevc"));
    assert_eq!(
        (added[0].width, added[0].duration_sec),
        (Some(3840), Some(12.5))
    );
    assert_eq!(added[1].audio_codec.as_deref(), Some("mp3")); // ffprobe had no answer
}

/// Commands, the saved queue and ffmpeg's arguments are text, so such a name is refused with a
/// reason, and nothing half read reaches the queue. Files next to a film may have such names.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "local")]
async fn a_name_that_is_not_utf8_is_refused_with_a_reason() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    let rig = Rig::new();
    let film = rig.file("caf\u{e9}.mkv", data("mkv-plain.mkv"));
    let latin1 = rig.dir.path().join(OsStr::from_bytes(b"caf\xe9.mkv"));
    std::fs::write(&latin1, data("mkv-plain.mkv")).unwrap();
    let items = rig.library.add(vec![latin1, film.into()]).await.unwrap();
    let error = items[0].error.as_deref().unwrap();
    assert!(error.contains("not UTF-8"), "{error}");
    assert_eq!(items[0].name, "caf\u{fffd}.mkv");
    assert_eq!(items[1].error, None);
    let queue = rig.library.items();
    assert_eq!(queue.len(), 1);
    assert_eq!(queue[0].name, "caf\u{e9}.mkv");
}
