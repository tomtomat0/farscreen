//! Files that need ffmpeg, through core's decoder contract with its fake (section 5.2): no ffmpeg
//! runs here. media's own tests run the real one.

use std::sync::Arc;
use std::time::{Duration, Instant};

use farscreen_codec::{Next, Picture, Sound};
use farscreen_core::testing::{FAKE_PICTURE_SIZE, FAKE_SAMPLE, FakeDecoders};
use farscreen_core::{
    DecodeRequest, EngineClient, EngineInput, FileInput, Opened, PcmBlock, PcmTarget, PcmWriter,
    PipelineEvent, PipelineOutput, PipelineSpec, PlayerAction,
};
use farscreen_model::{ErrorCode, PlaybackState};
use parking_lot::Mutex;

use crate::ffmpeg::FfmpegMedia;
use crate::player::{Media, Output, Playback};

const WAIT: Duration = Duration::from_secs(2);

fn request(start_sec: f64, picture: bool) -> DecodeRequest {
    DecodeRequest {
        ffmpeg: "C:/ffmpeg/bin/ffmpeg.exe".into(),
        path: "C:/films/a.mkv".into(),
        start_sec,
        sound: true,
        picture,
    }
}

fn sound(media: &FfmpegMedia) -> Sound {
    match media.sound(WAIT).unwrap() {
        Next::Ready(sound) => sound,
        other => panic!("no sound: {other:?}"),
    }
}

fn picture(media: &FfmpegMedia) -> Picture {
    match media.picture(WAIT).unwrap() {
        Next::Ready(picture) => picture,
        other => panic!("no picture: {other:?}"),
    }
}

/// Positions count from the start of the file, also after a seek, and the samples become the
/// player's -1 to 1 at 48 kHz.
#[test]
fn decoded_sound_and_pictures_keep_their_place_in_the_file() {
    let file = FakeDecoders::new(2.0, 10.0);
    let media = FfmpegMedia::open(&file.factory(), &request(0.5, true)).unwrap();
    assert_eq!(media.picture_format(), Some((16, 8, 10.0)));
    let first = picture(&media);
    assert_eq!(first.time, Duration::from_millis(500));
    let (width, height) = FAKE_PICTURE_SIZE;
    assert_eq!((first.format.width, first.format.height), (width, height));
    assert_eq!(first.format.pixel_shape, (1, 1));
    assert_eq!(first.format.frames_per_second, Some(10.0));
    assert_eq!(first.data.len(), (width * height * 3 / 2) as usize);
    assert_eq!(picture(&media).time, Duration::from_millis(600));
    let heard = sound(&media);
    assert_eq!(
        (heard.time, heard.sample_rate),
        (Duration::from_millis(500), 48_000)
    );
    let level = f32::from(FAKE_SAMPLE) / f32::from(i16::MAX);
    assert!(heard.samples.iter().all(|s| (s - level).abs() < 1e-6));

    // What was read ahead from 0.5 s is dropped.
    media.seek(Duration::from_millis(1200));
    assert_eq!(picture(&media).time, Duration::from_millis(1200));
    assert_eq!(sound(&media).time, Duration::from_millis(1200));
    assert_eq!(file.log(), ["open 0.5", "seek 1.2"]);
}

/// The player seeks to the start position when it opens; ffmpeg was opened there already and is
/// not started again.
#[test]
fn opening_at_a_position_starts_ffmpeg_once() {
    #[derive(Default, Clone)]
    struct Shown(Arc<Mutex<Vec<Duration>>>);
    impl Output for Shown {
        fn picture(&mut self, picture: &Picture, _: Instant) {
            self.0.lock().push(picture.time);
        }
        fn sound(&mut self, _: &Sound, _: Instant) -> bool {
            true
        }
        fn flush(&mut self) {}
    }
    let file = FakeDecoders::new(2.0, 10.0);
    let media = FfmpegMedia::open(&file.factory(), &request(0.7, true)).unwrap();
    let shown = Shown::default();
    let mut playback = Playback::new(media, shown.clone(), true, true, None);
    playback
        .open_at(Duration::from_millis(700), Instant::now())
        .unwrap();
    assert_eq!(*shown.0.lock(), [Duration::from_millis(700)]);
    assert_eq!(file.log(), ["open 0.7"]);
}

#[test]
fn a_failed_seek_is_an_error_of_the_next_read() {
    let file = FakeDecoders::new(2.0, 10.0);
    let media = FfmpegMedia::open(&file.factory(), &request(0.0, true)).unwrap();
    picture(&media);
    *file.fail_seek.lock() = Some("the drive went to sleep".into());
    media.seek(Duration::from_secs(1));
    let error = media.picture(WAIT).unwrap_err();
    assert!(
        error.to_string().contains("the drive went to sleep"),
        "{error}"
    );
    assert!(media.sound(WAIT).is_err());
}

/// Silence is an end after the last sound, and an error in place of the first.
#[cfg(target_os = "linux")]
#[test]
fn a_song_without_any_sound_is_an_error() {
    let file = FakeDecoders::new(0.0, 0.0);
    let media = FfmpegMedia::open(&file.factory(), &request(0.0, false)).unwrap();
    assert!(media.sound(WAIT).is_err());
    media.seek(Duration::from_secs(1));
    assert!(matches!(media.sound(WAIT), Ok(Next::End)));
    let media = FfmpegMedia::open(&file.factory(), &request(3.0, false)).unwrap();
    assert!(matches!(media.sound(WAIT), Ok(Next::End)));
}

/// Dropping the player's media ends the reader, which drops the decoder and so ends ffmpeg.
#[test]
fn ffmpeg_ends_with_the_player() {
    let file = FakeDecoders::new(60.0, 30.0);
    let media = FfmpegMedia::open(&file.factory(), &request(0.0, true)).unwrap();
    picture(&media);
    drop(media);
    let until = Instant::now() + WAIT;
    while file.log().last().map(String::as_str) != Some("drop") {
        assert!(
            Instant::now() < until,
            "the decoder was kept: {:?}",
            file.log()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[derive(Default)]
struct Heard {
    blocks: usize,
    loud: bool,
    gaps: usize,
    next: Option<u64>,
}

struct HeardWriter(Arc<Mutex<Heard>>);

impl PcmWriter for HeardWriter {
    fn write(&mut self, block: PcmBlock) {
        let mut heard = self.0.lock();
        if heard.next.is_some_and(|next| next != block.first_frame) {
            heard.gaps += 1;
        }
        heard.next = Some(block.first_frame + block.samples.len() as u64 / 2);
        heard.blocks += 1;
        heard.loud |= block.samples.iter().any(|s| *s != 0);
    }

    fn flush(&mut self) {}
}

fn ffmpeg_file(start_sec: f64) -> EngineInput {
    EngineInput::File(FileInput {
        path: "C:/music/a.opus".into(),
        ffmpeg: Some("C:/ffmpeg/bin/ffmpeg.exe".into()),
        has_video: false,
        start_sec,
    })
}

fn pcm(heard: &Arc<Mutex<Heard>>) -> PipelineOutput {
    PipelineOutput::Pcm(PcmTarget {
        sample_rate: 44_100,
        block_frames: 352,
        writer: Box::new(HeardWriter(heard.clone())),
    })
}

fn options() -> crate::EngineOptions {
    crate::EngineOptions {
        mute_marker: None,
        rtc_network: false,
        rtc_ports: None,
    }
}

/// The whole way: app hands the engine media's decoder, and a file that names ffmpeg opens
/// paused, plays when told and ends, with its sound in a `Pcm` output. Nothing is heard.
#[tokio::test(flavor = "local")]
async fn a_file_that_needs_ffmpeg_plays_through_the_decoder_of_app() {
    use futures_util::StreamExt;
    let file = FakeDecoders::new(0.6, 0.0);
    let engine = crate::Engine::with_decoder(options(), file.factory());
    let heard = Arc::new(Mutex::new(Heard::default()));
    let spec = PipelineSpec {
        paused: false,
        input: ffmpeg_file(0.1),
        video: None,
        audio: None,
        output: pcm(&heard),
    };
    let Opened { handle, mut events } = engine.start(spec).await.unwrap();
    handle.player(PlayerAction::Play);
    let mut states = Vec::new();
    let limit = tokio::time::Instant::now() + Duration::from_secs(10);
    while let Ok(Some(event)) = tokio::time::timeout_at(limit, events.next()).await {
        match event {
            PipelineEvent::Player(status) => {
                if states.last() != Some(&status.state) {
                    states.push(status.state);
                }
                if status.state == PlaybackState::Ended {
                    // ffmpeg's pipe tells no length.
                    assert_eq!(status.duration_sec, None);
                    assert!((status.position_sec - 0.6).abs() < 0.05, "{status:?}");
                    break;
                }
            }
            PipelineEvent::Stopped(error) => panic!("stopped: {error:?}"),
            _ => {}
        }
    }
    assert_eq!(
        states,
        [
            PlaybackState::Paused,
            PlaybackState::Playing,
            PlaybackState::Ended
        ]
    );
    {
        let heard = heard.lock();
        assert!(heard.blocks > 50 && heard.loud, "{} blocks", heard.blocks);
        assert_eq!(heard.gaps, 0);
    }
    assert_eq!(file.log().first().map(String::as_str), Some("open 0.1"));
    drop(handle);
    engine.stop_all().await;
}

#[tokio::test(flavor = "local")]
async fn without_a_decoder_a_file_that_needs_ffmpeg_is_unsupported() {
    let engine = crate::Engine::new(options());
    let heard = Arc::new(Mutex::new(Heard::default()));
    let spec = PipelineSpec {
        paused: false,
        input: ffmpeg_file(0.0),
        video: None,
        audio: None,
        output: pcm(&heard),
    };
    let error = engine.start(spec).await.err().expect("refused");
    assert_eq!(error.code, ErrorCode::Unsupported);
    engine.stop_all().await;
}

#[tokio::test(flavor = "local")]
async fn a_file_that_ffmpeg_cannot_open_fails_its_start() {
    let file = FakeDecoders::new(1.0, 0.0);
    *file.fail_open.lock() = Some("Invalid data found when processing input".into());
    let engine = crate::Engine::with_decoder(options(), file.factory());
    let heard = Arc::new(Mutex::new(Heard::default()));
    let spec = PipelineSpec {
        paused: false,
        input: ffmpeg_file(0.0),
        video: None,
        audio: None,
        output: pcm(&heard),
    };
    let error = engine.start(spec).await.err().expect("refused");
    assert_eq!(error.code, ErrorCode::Unsupported);
    assert_eq!(error.message, "This file format cannot be played here.");
    engine.stop_all().await;
}
