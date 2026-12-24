//! `test/engine/capture-player.test.ts`: the player waits for main, and seeks only when told.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use farscreen_codec::{CodecError, ColorMatrix, Next, Picture, PictureFormat, Sound, Wanted};
use farscreen_core::testing::TempFolder;
use farscreen_core::{FileInput, PlayerAction};
use farscreen_model::PlaybackState;
use parking_lot::Mutex;

use crate::player::{Media, Output, Playback, Player, PlayerEvent};

#[tokio::test(flavor = "local")]
async fn pcm_with_an_unusable_sound_output_does_not_report_running() {
    use farscreen_core::{EngineClient, EngineInput, PcmTarget, PipelineOutput, PipelineSpec};
    let folder = TempFolder::new();
    let path = quiet(&folder, "quiet", 48_000, 24_000);
    let engine = crate::Engine::new(crate::EngineOptions {
        mute_marker: None,
        rtc_network: false,
        rtc_ports: None,
    });
    let result = engine
        .start(PipelineSpec {
            paused: false,
            input: EngineInput::File(FileInput {
                path,
                ffmpeg: None,
                has_video: false,
                start_sec: 0.0,
            }),
            video: None,
            audio: None,
            output: PipelineOutput::Pcm(PcmTarget {
                sample_rate: 44_100,
                block_frames: 0,
                writer: Box::new(HeardWriter(Arc::default())),
            }),
        })
        .await;
    let error = result
        .err()
        .expect("there cannot be a running PCM pipeline without sound");
    assert_eq!(error.code, farscreen_model::ErrorCode::Internal);
}

/// A file of `seconds` with a picture and 100 ms of sound every 100 ms.
#[derive(Clone)]
struct FakeFile {
    log: Arc<Mutex<Vec<String>>>,
    sounds: Arc<Mutex<VecDeque<Sound>>>,
    pictures: Arc<Mutex<VecDeque<Picture>>>,
    picture_pending: Arc<AtomicBool>,
    seconds: u64,
}

fn sound(at: Duration) -> Sound {
    Sound {
        time: at,
        sample_rate: 48_000,
        samples: vec![0.0; 4800 * 2],
    }
}

fn picture(at: Duration) -> Picture {
    Picture {
        time: at,
        format: PictureFormat {
            width: 2,
            height: 2,
            pixel_shape: (1, 1),
            matrix: ColorMatrix::Bt709,
            full_range: false,
            frames_per_second: Some(10.0),
        },
        data: Bytes::from_static(&[16, 16, 16, 16, 128, 128]),
    }
}

impl FakeFile {
    fn new(seconds: u64) -> Self {
        let file = Self {
            log: Arc::default(),
            sounds: Arc::default(),
            pictures: Arc::default(),
            picture_pending: Arc::default(),
            seconds,
        };
        file.fill(Duration::ZERO);
        file
    }

    fn fill(&self, from: Duration) {
        let steps = (self.seconds * 10).saturating_sub(from.as_millis() as u64 / 100);
        let at = |n: u64| from + Duration::from_millis(n * 100);
        *self.sounds.lock() = (0..steps).map(|n| sound(at(n))).collect();
        *self.pictures.lock() = (0..steps).map(|n| picture(at(n))).collect();
    }

    fn seeks(&self) -> Vec<String> {
        self.log.lock().clone()
    }
}

impl Media for FakeFile {
    fn sound(&self, _: Duration) -> Result<Next<Sound>, CodecError> {
        Ok(self
            .sounds
            .lock()
            .pop_front()
            .map_or(Next::End, Next::Ready))
    }

    fn picture(&self, _: Duration) -> Result<Next<Picture>, CodecError> {
        let empty = if self.picture_pending.load(Ordering::Relaxed) {
            Next::NotYet
        } else {
            Next::End
        };
        Ok(self.pictures.lock().pop_front().map_or(empty, Next::Ready))
    }

    fn seek(&self, to: Duration) {
        self.log.lock().push(format!("seek {}", to.as_secs_f64()));
        self.fill(to);
    }
}

#[derive(Clone, Default)]
struct Seen {
    pictures: Arc<Mutex<Vec<Duration>>>,
    sounds: Arc<Mutex<Vec<Duration>>>,
}

impl Output for Seen {
    fn picture(&mut self, picture: &Picture, _: Instant) {
        self.pictures.lock().push(picture.time);
    }

    fn sound(&mut self, sound: &Sound, _: Instant) -> bool {
        self.sounds.lock().push(sound.time);
        true
    }

    fn flush(&mut self) {}
}

fn playback(seconds: u64) -> (Playback<FakeFile, Seen>, FakeFile, Seen) {
    let file = FakeFile::new(seconds);
    let seen = Seen::default();
    let duration = Some(Duration::from_secs(seconds));
    let playback = Playback::new(file.clone(), seen.clone(), true, true, duration);
    (playback, file, seen)
}

/// Runs the player's steps for `long`, as its thread would.
fn run(playback: &mut Playback<FakeFile, Seen>, from: Instant, long: Duration) -> Instant {
    let mut now = from;
    while now < from + long {
        let wake = playback.step(now);
        now = wake
            .min(now + Duration::from_millis(50))
            .max(now + Duration::from_millis(1));
    }
    now
}

#[test]
fn a_new_file_waits_for_play() {
    let (mut playback, file, seen) = playback(2);
    let start = Instant::now();
    playback.open_at(Duration::ZERO, start).unwrap();
    let now = run(&mut playback, start, Duration::from_secs(1));
    // Main has not said play: the receiver may still be loading.
    assert!(seen.sounds.lock().is_empty());
    assert_eq!(playback.status(now).state, PlaybackState::Paused);
    assert_eq!(playback.status(now).position_sec, 0.0);
    playback.act(PlayerAction::Play, now);
    let now = run(&mut playback, now, Duration::from_millis(500));
    assert!(!seen.sounds.lock().is_empty());
    assert_eq!(playback.status(now).state, PlaybackState::Playing);
    assert!(file.seeks().is_empty(), "{:?}", file.seeks());
}

#[test]
fn a_file_with_pictures_has_its_first_one_before_anyone_presses_play() {
    let (mut playback, file, seen) = playback(2);
    playback.open_at(Duration::ZERO, Instant::now()).unwrap();
    assert_eq!(*seen.pictures.lock(), [Duration::ZERO]);
    assert!(file.seeks().is_empty());

    // Starting later shows the picture there.
    let (mut playback, file, seen) = self::playback(2);
    playback
        .open_at(Duration::from_millis(1500), Instant::now())
        .unwrap();
    assert_eq!(*seen.pictures.lock(), [Duration::from_millis(1500)]);
    assert_eq!(file.seeks(), ["seek 1.5"]);
}

#[test]
fn a_missing_first_picture_is_reported_as_an_error() {
    let (mut playback, file, seen) = playback(2);
    file.pictures.lock().clear();
    let now = Instant::now();
    let error = playback.open_at(Duration::ZERO, now).unwrap_err();
    assert!(seen.pictures.lock().is_empty());
    assert_eq!(error.message, "The file did not show a picture in time.");
}

#[test]
fn video_only_retries_when_the_decoder_has_no_picture_yet() {
    let file = FakeFile::new(1);
    let mut playback = Playback::new(file.clone(), Seen::default(), false, true, None);
    let now = Instant::now();
    playback.open_at(Duration::ZERO, now).unwrap();
    file.pictures.lock().clear();
    file.picture_pending.store(true, Ordering::Relaxed);
    playback.act(PlayerAction::Play, now);
    let now = now + Duration::from_secs(1);
    assert!(playback.step(now) <= now + Duration::from_millis(10));
}

#[test]
fn the_player_only_seeks_when_told_even_from_the_end() {
    let (mut playback, file, _) = playback(1);
    let start = Instant::now();
    playback.open_at(Duration::ZERO, start).unwrap();
    playback.act(PlayerAction::Play, start);
    let now = run(&mut playback, start, Duration::from_secs(2));
    assert_eq!(playback.status(now).state, PlaybackState::Ended);
    assert_eq!(playback.status(now).position_sec, 1.0);
    // Being over does not stop or restart anything by itself.
    let now = run(&mut playback, now, Duration::from_secs(1));
    assert!(file.seeks().is_empty());
    assert_eq!(playback.status(now).state, PlaybackState::Ended);

    // Seeking back from the end does not start it.
    playback.act(PlayerAction::Seek(0.5), now);
    assert_eq!(file.seeks(), ["seek 0.5"]);
    assert_eq!(playback.status(now).state, PlaybackState::Paused);
    assert_eq!(playback.status(now).position_sec, 0.5);
    playback.act(PlayerAction::Play, now);
    assert_eq!(file.seeks(), ["seek 0.5"]);
    assert_eq!(playback.status(now).state, PlaybackState::Playing);
}

#[test]
fn reports_come_on_change_and_twice_a_second_while_playing() {
    let (mut playback, _, _) = playback(10);
    let start = Instant::now();
    playback.open_at(Duration::ZERO, start).unwrap();
    assert_eq!(
        playback.report(start).map(|s| s.state),
        Some(PlaybackState::Paused)
    );
    assert!(playback.report(start + Duration::from_secs(5)).is_none());
    let now = start + Duration::from_secs(5);
    playback.act(PlayerAction::Play, now);
    assert_eq!(
        playback.report(now).map(|s| s.state),
        Some(PlaybackState::Playing)
    );
    assert!(playback.report(now + Duration::from_millis(100)).is_none());
    assert!(playback.report(now + Duration::from_millis(600)).is_some());
}

/// A silent file that codec reads by itself, without ffmpeg.
pub(super) fn quiet(folder: &TempFolder, name: &str, rate: u32, frames: u32) -> PathBuf {
    #[cfg(windows)]
    let (kind, data) = ("wav", wav(rate, frames));
    #[cfg(target_os = "linux")]
    let (kind, data) = ("aiff", aiff(rate, frames));
    let path = folder.path().join(name).with_extension(kind);
    std::fs::write(&path, data).unwrap();
    path
}

/// Stereo with 16 bits, silent.
#[cfg(target_os = "linux")]
fn aiff(rate: u32, frames: u32) -> Vec<u8> {
    let sound = frames * 4;
    let mut file = Vec::from(*b"FORM");
    file.extend((4 + 8 + 18 + 8 + 8 + sound).to_be_bytes());
    file.extend(b"AIFFCOMM\0\0\0\x12\0\x02");
    file.extend(frames.to_be_bytes());
    file.extend(b"\0\x10");
    // The rate is a number with 80 bits.
    let exponent = rate.ilog2();
    file.extend((16_383 + exponent as u16).to_be_bytes());
    file.extend((u64::from(rate) << (63 - exponent)).to_be_bytes());
    file.extend(b"SSND");
    file.extend((8 + sound).to_be_bytes());
    file.resize(file.len() + 8 + sound as usize, 0);
    file
}

/// Stereo with 16 bits, silent.
#[cfg(windows)]
fn wav(rate: u32, frames: u32) -> Vec<u8> {
    let mut file = Vec::from(*b"RIFF");
    file.extend((36 + frames * 4).to_le_bytes());
    file.extend(b"WAVEfmt \x10\0\0\0\x01\0\x02\0");
    file.extend(rate.to_le_bytes());
    file.extend((rate * 4).to_le_bytes());
    file.extend(b"\x04\0\x10\0data");
    file.extend((frames * 4).to_le_bytes());
    file.resize(file.len() + frames as usize * 4, 0);
    file
}

/// The player thread with a real file: it opens paused, waits for play and reports the end
/// without stopping. An action sent while the file opens reaches it.
#[test]
fn a_real_file_plays_to_its_end_when_told() {
    let folder = TempFolder::new();
    let path = quiet(&folder, "quiet", 48_000, 24_000);
    let input = FileInput {
        path,
        ffmpeg: None,
        has_video: false,
        start_sec: 0.0,
    };
    let (send, events) = crossbeam_channel::unbounded();
    let wanted = Wanted {
        sound: true,
        picture: false,
    };
    let player = Player::start(input, wanted, None, move |event| {
        let _ = send.send(event);
    })
    .unwrap();
    player.act(PlayerAction::Play);
    let mut states = Vec::new();
    let mut opened = false;
    let limit = Instant::now() + Duration::from_secs(10);
    while let Ok(event) = events.recv_deadline(limit) {
        match event {
            PlayerEvent::Opened(result) => opened = result.unwrap().sound.is_some(),
            PlayerEvent::Status(status) => {
                if states.last() != Some(&status.state) {
                    states.push(status.state);
                }
                if status.state == PlaybackState::Ended {
                    assert_eq!(status.duration_sec, Some(0.5));
                    break;
                }
            }
        }
    }
    assert!(opened);
    assert_eq!(
        states,
        [
            PlaybackState::Paused,
            PlaybackState::Playing,
            PlaybackState::Ended
        ]
    );
}

#[test]
fn dropping_a_player_discards_its_queued_actions() {
    let folder = TempFolder::new();
    let path = quiet(&folder, "quiet", 48_000, 24_000);
    let input = FileInput {
        path,
        ffmpeg: None,
        has_video: false,
        start_sec: 0.0,
    };
    let (send, events) = crossbeam_channel::unbounded();
    let (release, gate) = crossbeam_channel::bounded(1);
    let player = Player::start(input, Wanted { sound: true, picture: false }, None, move |event| {
        let paused = matches!(&event, PlayerEvent::Status(status) if status.state == PlaybackState::Paused);
        let _ = send.send(event);
        if paused {
            gate.recv_timeout(Duration::from_secs(3)).unwrap();
        }
    }).unwrap();
    assert!(matches!(
        events.recv_timeout(Duration::from_secs(5)).unwrap(),
        PlayerEvent::Opened(Ok(_))
    ));
    assert!(
        matches!(events.recv_timeout(Duration::from_secs(2)).unwrap(), PlayerEvent::Status(status) if status.state == PlaybackState::Paused)
    );
    player.act(PlayerAction::Play);
    drop(player);
    release.send(()).unwrap();
    assert!(matches!(
        events.recv_timeout(Duration::from_secs(2)),
        Err(crossbeam_channel::RecvTimeoutError::Disconnected)
    ));
}

#[derive(Default)]
struct Heard {
    flushes: usize,
    gaps: usize,
    next: Option<u64>,
}

struct HeardWriter(Arc<Mutex<Heard>>);

impl farscreen_core::PcmWriter for HeardWriter {
    fn write(&mut self, block: farscreen_core::PcmBlock) {
        let mut heard = self.0.lock();
        if heard.next.is_some_and(|next| next != block.first_frame) {
            heard.gaps += 1;
        }
        heard.next = Some(block.first_frame + block.samples.len() as u64 / 2);
    }

    fn flush(&mut self) {
        self.0.lock().flushes += 1;
    }
}

/// Player states of one file, in order and without repeats, until it ends.
async fn states_until_ended(
    events: &mut farscreen_core::EventStream<farscreen_core::PipelineEvent>,
    duration: f64,
) -> Vec<PlaybackState> {
    use farscreen_core::PipelineEvent;
    use futures_util::StreamExt;
    let mut states = Vec::new();
    let limit = tokio::time::Instant::now() + Duration::from_secs(10);
    while let Ok(Some(event)) = tokio::time::timeout_at(limit, events.next()).await {
        match event {
            PipelineEvent::Player(status) => {
                assert_eq!(status.duration_sec, Some(duration), "{status:?}");
                if states.last() != Some(&status.state) {
                    states.push(status.state);
                }
                if status.state == PlaybackState::Ended {
                    break;
                }
            }
            PipelineEvent::Stopped(error) => panic!("stopped: {error:?}"),
            _ => {}
        }
    }
    states
}

/// capture-player.test.ts, case 1, through the real engine: a new file waits for play, and
/// actions sent right after a switch reach the new file, which is still opening; the old one is
/// only let go. Silent files into a `Pcm` output: nothing is heard, no device is used.
#[tokio::test(flavor = "local")]
async fn actions_sent_after_a_switch_reach_the_new_file() {
    use farscreen_core::{
        EngineClient, EngineInput, Opened, PcmTarget, PipelineChange, PipelineOutput, PipelineSpec,
    };
    let folder = TempFolder::new();
    let a = quiet(&folder, "a", 48_000, 24_000);
    let b = quiet(&folder, "b", 44_100, 44_100);
    let file = |path: &std::path::Path| {
        EngineInput::File(FileInput {
            path: path.to_owned(),
            ffmpeg: None,
            has_video: false,
            start_sec: 0.0,
        })
    };
    let engine = crate::Engine::new(crate::EngineOptions {
        mute_marker: None,
        rtc_network: false,
        rtc_ports: None,
    });
    let heard = Arc::new(Mutex::new(Heard::default()));
    let spec = PipelineSpec {
        paused: false,
        input: file(&a),
        video: None,
        audio: None,
        output: PipelineOutput::Pcm(PcmTarget {
            sample_rate: 44_100,
            block_frames: 352,
            writer: Box::new(HeardWriter(heard.clone())),
        }),
    };
    let began = Instant::now();
    let Opened { handle, mut events } = engine.start(spec).await.unwrap();
    println!("started {:?}", began.elapsed());
    // Main has not said play yet: the receiver may still be loading.
    tokio::time::sleep(Duration::from_millis(300)).await;
    handle.player(PlayerAction::Play);
    let first = states_until_ended(&mut events, 0.5).await;
    assert_eq!(
        first,
        [
            PlaybackState::Paused,
            PlaybackState::Playing,
            PlaybackState::Ended
        ]
    );
    let flushes = heard.lock().flushes;
    println!("a ended {:?}", began.elapsed());

    // A is over; the queue moves on to B, which main starts from the beginning.
    handle.update(PipelineChange {
        input: Some(file(&b)),
        ..PipelineChange::default()
    });
    handle.player(PlayerAction::Seek(0.0));
    handle.player(PlayerAction::Play);
    let second = states_until_ended(&mut events, 1.0).await;
    assert_eq!(
        second,
        [
            PlaybackState::Paused,
            PlaybackState::Playing,
            PlaybackState::Ended
        ]
    );
    println!("b ended {:?}", began.elapsed());
    let (now, gaps) = {
        let heard = heard.lock();
        (heard.flushes, heard.gaps)
    };
    assert!(
        (1..=2).contains(&(now - flushes)),
        "the new input flushes: {}",
        now - flushes
    );
    assert_eq!(gaps, 0);
    drop(handle);
    engine.stop_all().await;
}
