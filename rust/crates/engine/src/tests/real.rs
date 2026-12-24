//! The engine with the real screen, encoders and sound of this computer. Read only: nothing is
//! shown, played or changed. Run with `--ignored --test-threads=1`; the numbers are printed.
//! On Linux `tests/desktop.sh` makes a desktop for this that nobody sees or hears.

use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use farscreen_core::testing::TempFolder;
use farscreen_core::{
    AudioParams, EncodedPicture, EngineClient, EngineInput, EventStream, FileInput, MediaPacket,
    Opened, PcmBlock, PcmTarget, PcmWriter, Pipeline, PipelineEvent, PipelineOutput, PipelineSpec,
    PlayerAction, VideoParams, VideoWriter,
};
use farscreen_model::{PlaybackState, RtcSignal};
use futures_util::StreamExt;
use tokio::sync::mpsc;

use crate::{Engine, EngineOptions};

pub(super) fn engine() -> Rc<Engine> {
    let options = EngineOptions {
        // Never the real switch of the computer's sound.
        mute_marker: None,
        rtc_network: false,
        rtc_ports: Some(4867..=4869),
    };
    #[cfg(windows)]
    return Engine::new(options);
    // As app does it: only ffmpeg plays nearly all files.
    #[cfg(target_os = "linux")]
    Engine::with_decoder(options, farscreen_media::decoder_factory())
}

fn primary() -> String {
    let list = farscreen_video::sources::sources();
    list.into_iter()
        .find(|s| s.display.as_ref().is_some_and(|d| d.primary))
        .map(|s| s.id)
        .unwrap()
}

fn video_fixture() -> EngineInput {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/black-h264.mp4");
    EngineInput::File(FileInput {
        path,
        ffmpeg: cfg!(target_os = "linux").then(|| "/usr/bin/ffmpeg".into()),
        has_video: true,
        start_sec: 0.0,
    })
}

pub(super) fn video() -> VideoParams {
    VideoParams {
        max_width: 1280,
        max_height: 720,
        max_fps: 30,
        bitrate_kbps: 2000,
        motion: false,
        underscan_percent: 0.0,
    }
}

pub(super) fn packets(source: &str) -> (PipelineSpec, mpsc::Receiver<MediaPacket>) {
    let (to, from) = mpsc::channel(256);
    let spec = PipelineSpec {
        paused: false,
        input: EngineInput::Desktop {
            source_id: source.into(),
            audio: false,
        },
        video: Some(video()),
        audio: None,
        output: PipelineOutput::Packets {
            to,
            key_frame_every: Duration::from_secs(1),
        },
    };
    (spec, from)
}

pub(super) type Started = Opened<dyn Pipeline, PipelineEvent>;

pub(super) async fn start(engine: &Engine, spec: PipelineSpec) -> (Started, Duration) {
    let began = Instant::now();
    let opened = engine.start(spec).await.unwrap();
    (opened, began.elapsed())
}

/// Pictures and key frames that arrived meanwhile.
fn count(from: &mut mpsc::Receiver<MediaPacket>) -> (u32, u32) {
    let (mut pictures, mut keys) = (0, 0);
    while let Ok(packet) = from.try_recv() {
        if let MediaPacket::Picture(picture) = packet {
            pictures += 1;
            keys += u32::from(picture.key);
        }
    }
    (pictures, keys)
}

fn stopped(events: &mut EventStream<PipelineEvent>) -> bool {
    farscreen_core::testing::drain(events)
        .iter()
        .any(|e| matches!(e, PipelineEvent::Stopped(_)))
}

pub(super) async fn sleep(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

#[tokio::test(flavor = "local")]
#[ignore = "needs a desktop"]
async fn screen_start_distinguishes_capture_failure_from_a_disconnected_display() {
    let engine = engine();
    let source = primary();
    let (spec, _packets) = packets(&source);
    match engine.start(spec).await {
        Ok(opened) => opened.handle.stop().await,
        Err(error) if farscreen_video::sources::resolve(&source).is_some() => {
            assert_eq!(error.code, farscreen_model::ErrorCode::Internal);
            #[cfg(windows)]
            let text = "Windows could not capture this window or screen.";
            #[cfg(target_os = "linux")]
            let text = "This window or screen could not be captured.";
            assert_eq!(error.message, text);
        }
        Err(error) => panic!("the display disconnected during the test: {error}"),
    }
    engine.stop_all().await;
}

/// Encodes a one-second synthetic clip without desktop capture or a receiver.
#[tokio::test(flavor = "local")]
#[cfg_attr(windows, ignore = "needs Media Foundation and an H.264 encoder")]
#[cfg_attr(target_os = "linux", ignore = "needs ffmpeg and an H.264 encoder")]
async fn file_video_packets_start_with_annex_b_and_parameter_sets() {
    let engine = engine();
    let (to, mut received) = mpsc::channel(64);
    let spec = PipelineSpec {
        paused: false,
        input: video_fixture(),
        video: Some(video()),
        audio: None,
        output: PipelineOutput::Packets {
            to,
            key_frame_every: Duration::from_secs(1),
        },
    };
    let (opened, _) = start(&engine, spec).await;
    let picture = |packet| match packet {
        Some(MediaPacket::Picture(picture)) => picture,
        _ => panic!("expected a video packet"),
    };
    let first = picture(
        tokio::time::timeout(Duration::from_secs(2), received.recv())
            .await
            .unwrap(),
    );
    assert!(first.key);
    // Video pads small pictures to the hardware encoder's minimum size.
    assert_eq!((first.config.width, first.config.height), (128, 128));
    assert_eq!(first.config.sps[0] & 31, 7);
    assert_eq!(first.config.pps[0] & 31, 8);
    let types: Vec<_> = farscreen_video::h264::nal_units(&first.annex_b)
        .map(|nal| nal[0] & 31)
        .collect();
    assert!(
        types.contains(&5),
        "the first sample must contain an IDR: {types:?}"
    );
    opened.handle.player(PlayerAction::Play);
    let next = picture(
        tokio::time::timeout(Duration::from_secs(2), received.recv())
            .await
            .unwrap(),
    );
    assert_eq!(next.config, first.config);
    assert!(next.captured >= first.captured);
    opened.handle.stop().await;
}

/// Checks the offer and candidate that the engine forwards, without contacting any receiver.
#[tokio::test(flavor = "local")]
#[ignore = "needs an H.264 encoder and loopback UDP"]
async fn file_video_rtc_offers_h264_and_only_a_loopback_candidate() {
    let engine = engine();
    let spec = PipelineSpec {
        paused: false,
        input: video_fixture(),
        video: Some(video()),
        audio: None,
        output: PipelineOutput::Rtc,
    };
    let (Opened { handle, mut events }, _) = start(&engine, spec).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let mut offer = false;
    let mut candidate = false;
    loop {
        match tokio::time::timeout_at(deadline, events.next())
            .await
            .unwrap()
            .unwrap()
        {
            PipelineEvent::Signal(RtcSignal::Offer { sdp }) => {
                assert!(sdp.lines().any(|line| line.starts_with("m=video ")));
                assert!(sdp.contains("H264/90000"));
                offer = true;
            }
            PipelineEvent::Signal(RtcSignal::Candidate {
                candidate: line,
                sdp_mid,
                sdp_m_line_index,
            }) => {
                let mut fields = line.split_ascii_whitespace();
                assert_eq!(fields.nth(4), Some("127.0.0.1"));
                let port: u16 = fields.next().unwrap().parse().unwrap();
                assert!((4867..=4869).contains(&port));
                assert!(sdp_mid.is_some());
                assert_eq!(sdp_m_line_index, Some(0));
                candidate = true;
            }
            PipelineEvent::Signal(RtcSignal::EndOfCandidates) => break,
            PipelineEvent::Stopped(error) => panic!("the pipeline stopped: {error:?}"),
            _ => {}
        }
    }
    assert!(offer && candidate);
    handle.stop().await;
}

/// Two equal `Packets` share one encoder. Pausing one leaves the other running, and gives the paused
/// one an encoder of its own that begins with a key frame.
#[tokio::test(flavor = "local")]
#[ignore = "needs a screen and an encoder"]
async fn equal_packets_share_an_encoder() {
    let engine = engine();
    let source = primary();
    let (spec_a, mut a) = packets(&source);
    let (spec_b, mut b) = packets(&source);
    let (first, took_a) = start(&engine, spec_a).await;
    let (second, took_b) = start(&engine, spec_b).await;
    println!("started in {took_a:?} and {took_b:?}");
    let units = engine
        .client
        .inspect(|backend| backend.units())
        .await
        .unwrap();
    assert_eq!(units.len(), 1, "one encoder");
    assert_eq!(units[0].1.len(), 2);

    sleep(2000).await;
    let (pa, ka) = count(&mut a);
    let (pb, kb) = count(&mut b);
    println!("in 2 s: {pa} pictures ({ka} key) and {pb} ({kb} key)");
    assert!(pa >= 10 && pb >= 10);
    assert!(ka >= 1 && kb >= 1);

    first.handle.set_paused(true);
    let units = engine.client.inspect(|backend| backend.units()).await;
    let units: Vec<_> = (units.unwrap().iter())
        .map(|unit| (unit.1.len(), unit.3))
        .collect();
    assert_eq!(units, [(1, false), (1, true)], "members, paused");
    while a.try_recv().is_ok() {}
    sleep(2000).await;
    let alone = a.try_recv().unwrap();
    assert!(matches!(
        alone,
        MediaPacket::Picture(EncodedPicture { key: true, .. })
    ));
    let (pa, _) = count(&mut a);
    let (pb, _) = count(&mut b);
    println!("while A is paused, 2 s: A {pa}, B {pb}");
    assert!(pa >= 5 && pb >= 10);

    first.handle.set_paused(false);
    sleep(1000).await;
    assert!(count(&mut a).0 >= 5);

    let began = Instant::now();
    drop(first);
    drop(second);
    println!("dropping both on the core thread: {:?}", began.elapsed());
    assert!(began.elapsed() < Duration::from_millis(5));
    engine.stop_all().await;
}

/// Beside a live one it would get no picture, and whoever starts it waits for the first.
#[tokio::test(flavor = "local")]
#[ignore = "needs a screen and an encoder"]
async fn what_starts_paused_has_an_encoder_of_its_own() {
    let engine = engine();
    let source = primary();
    let (spec, mut live) = packets(&source);
    let (_first, _) = start(&engine, spec).await;
    let (spec, mut black) = packets(&source);
    let spec = PipelineSpec {
        paused: true,
        ..spec
    };
    let second = tokio::time::timeout(Duration::from_secs(10), engine.start(spec)).await;
    let second = second.unwrap().unwrap();
    let units = engine.client.inspect(|backend| backend.units()).await;
    let paused: Vec<_> = units.unwrap().iter().map(|unit| unit.3).collect();
    assert_eq!(paused, [false, true]);
    second.handle.set_paused(false);
    sleep(1000).await;
    assert!(count(&mut live).0 > 0 && count(&mut black).0 > 0);
    engine.stop_all().await;
}

/// Two WebRTC outputs of one screen have an encoder each (video shares the capture), and
/// pausing one leaves the other running. No viewer connects: the encoders run all the same.
#[tokio::test(flavor = "local")]
#[ignore = "needs a screen and an encoder"]
async fn two_webrtc_outputs_have_two_encoders_and_pause_alone() {
    let engine = engine();
    let source = primary();
    let spec = || PipelineSpec {
        paused: false,
        input: EngineInput::Desktop {
            source_id: source.clone(),
            audio: false,
        },
        video: Some(video()),
        audio: None,
        output: PipelineOutput::Rtc,
    };
    let (first, took_a) = start(&engine, spec()).await;
    let (second, took_b) = start(&engine, spec()).await;
    println!("started in {took_a:?} and {took_b:?}");
    let units = engine
        .client
        .inspect(|backend| backend.units())
        .await
        .unwrap();
    assert_eq!(units.len(), 2, "two encoders");

    first.handle.set_paused(true);
    sleep(500).await;
    let before = engine
        .client
        .inspect(|backend| backend.units())
        .await
        .unwrap();
    sleep(1500).await;
    let after = engine
        .client
        .inspect(|backend| backend.units())
        .await
        .unwrap();
    let frames =
        |list: &[(u64, Vec<u64>, farscreen_video::Stats, bool)], i: usize| list[i].2.frames;
    println!(
        "1.5 s with the first paused: {} pictures ({} repeats) and {} pictures",
        frames(&after, 0) - frames(&before, 0),
        after[0].2.repeated - before[0].2.repeated,
        frames(&after, 1) - frames(&before, 1)
    );
    assert!(after[0].3 && !after[1].3, "only the first is paused");
    assert!(frames(&after, 1) > frames(&before, 1));
    // A paused picture is frozen: video goes on with repeats only.
    let repeats = after[0].2.repeated - before[0].2.repeated;
    assert!(
        repeats + 1 >= frames(&after, 0) - frames(&before, 0),
        "{repeats} repeats"
    );
    drop((first, second));
    engine.stop_all().await;
}

#[derive(Default)]
struct Counts {
    pictures: AtomicU64,
    keys: AtomicU64,
    blocks: AtomicU64,
    frames: AtomicU64,
    gaps: AtomicU64,
    flushes: AtomicU64,
    next: AtomicU64,
}

struct CountingVideo(Arc<Counts>);

impl VideoWriter for CountingVideo {
    fn write(&mut self, picture: EncodedPicture) {
        self.0.pictures.fetch_add(1, Ordering::Relaxed);
        if picture.key {
            self.0.keys.fetch_add(1, Ordering::Relaxed);
            assert!(!picture.config.sps.is_empty());
        }
    }
}

struct CountingSound(Arc<Counts>);

impl PcmWriter for CountingSound {
    fn write(&mut self, block: PcmBlock) {
        let counts = &self.0;
        let frames = block.samples.len() as u64 / 2;
        let next = counts
            .next
            .swap(block.first_frame + frames, Ordering::Relaxed);
        if counts.blocks.fetch_add(1, Ordering::Relaxed) > 0 && next != block.first_frame {
            counts.gaps.fetch_add(1, Ordering::Relaxed);
        }
        counts.frames.fetch_add(frames, Ordering::Relaxed);
    }

    fn flush(&mut self) {
        self.0.flushes.fetch_add(1, Ordering::Relaxed);
    }
}

fn pcm(counts: &Arc<Counts>) -> PcmTarget {
    PcmTarget {
        sample_rate: 48_000,
        block_frames: 480,
        writer: Box::new(CountingSound(counts.clone())),
    }
}

/// Sound of the computer as PCM, and the screen as Mirror with its sound: blocks without gaps,
/// a key frame every second, and `Running` says whether there is sound.
#[tokio::test(flavor = "local")]
#[ignore = "needs a screen, an encoder and a sound device"]
async fn pcm_and_mirror_deliver() {
    let engine = engine();
    let sound = Arc::new(Counts::default());
    let spec = PipelineSpec {
        paused: false,
        input: EngineInput::Audio,
        video: None,
        audio: None,
        output: PipelineOutput::Pcm(pcm(&sound)),
    };
    let (pcm_out, took) = start(&engine, spec).await;
    println!("PCM started in {took:?}");

    let mirror = Arc::new(Counts::default());
    let spec = PipelineSpec {
        paused: false,
        input: EngineInput::Desktop {
            source_id: primary(),
            audio: true,
        },
        video: Some(video()),
        audio: Some(AudioParams {
            bitrate_kbps: 128,
            mute_local: false,
        }),
        output: PipelineOutput::Mirror {
            video: Box::new(CountingVideo(mirror.clone())),
            sound: Some(pcm(&mirror)),
            key_frame_every: Duration::from_secs(1),
        },
    };
    let (mirror_out, took) = start(&engine, spec).await;
    println!("Mirror started in {took:?}");
    sleep(3000).await;
    let frames = sound.frames.load(Ordering::Relaxed);
    println!(
        "3 s: PCM {frames} frames in {} blocks, {} gaps; Mirror {} pictures, {} key, {} sound frames",
        sound.blocks.load(Ordering::Relaxed),
        sound.gaps.load(Ordering::Relaxed),
        mirror.pictures.load(Ordering::Relaxed),
        mirror.keys.load(Ordering::Relaxed),
        mirror.frames.load(Ordering::Relaxed),
    );
    assert!(frames >= 48_000 * 2);
    assert_eq!(sound.gaps.load(Ordering::Relaxed), 0);
    assert!(mirror.keys.load(Ordering::Relaxed) >= 2);
    assert!(mirror.frames.load(Ordering::Relaxed) >= 48_000 * 2);

    // A pause flushes the receiver once.
    mirror_out.handle.set_paused(true);
    sleep(200).await;
    assert_eq!(mirror.flushes.load(Ordering::Relaxed), 1);
    drop((pcm_out, mirror_out));
    engine.stop_all().await;
}

/// A silent file played into `Packets`: it waits paused until main says play, and the end is
/// reported without stopping the pipeline.
#[tokio::test(flavor = "local")]
#[cfg_attr(windows, ignore = "needs the AAC encoder of Windows")]
#[cfg_attr(target_os = "linux", ignore = "needs an AAC encoder")]
async fn a_file_plays_into_packets() {
    let folder = TempFolder::new();
    let path = super::player::quiet(&folder, "quiet", 48_000, 48_000);
    let engine = engine();
    let (to, mut from) = mpsc::channel(256);
    let spec = PipelineSpec {
        paused: false,
        input: EngineInput::File(FileInput {
            path,
            ffmpeg: None,
            has_video: false,
            start_sec: 0.0,
        }),
        video: None,
        audio: Some(AudioParams {
            bitrate_kbps: 128,
            mute_local: false,
        }),
        output: PipelineOutput::Packets {
            to,
            key_frame_every: Duration::from_secs(1),
        },
    };
    let (Opened { handle, mut events }, took) = start(&engine, spec).await;
    println!("file started in {took:?}");
    sleep(300).await;
    // The stream goes on with silence until main says play.
    let waiting = farscreen_core::testing::drain(&mut events);
    let paused = |e: &PipelineEvent| matches!(e, PipelineEvent::Player(status) if status.state == PlaybackState::Paused);
    assert!(waiting.iter().any(paused));
    assert!(
        !waiting
            .iter()
            .any(|e| matches!(e, PipelineEvent::Player(s) if s.state == PlaybackState::Playing))
    );
    while from.try_recv().is_ok() {}
    handle.player(PlayerAction::Play);
    let mut aac = 0;
    let mut ended = false;
    let limit = Instant::now() + Duration::from_secs(5);
    while Instant::now() < limit && !ended {
        while let Ok(MediaPacket::Sound(frame)) = from.try_recv() {
            assert!(!frame.data.is_empty());
            assert!(!matches!(frame.data.as_ref(), [0xff, header, ..] if header & 0xf6 == 0xf0));
            aac += 1;
        }
        for event in farscreen_core::testing::drain(&mut events) {
            match event {
                PipelineEvent::Player(status) => ended |= status.state == PlaybackState::Ended,
                PipelineEvent::Stopped(_) => panic!("the end of a file stops nothing"),
                _ => {}
            }
        }
        sleep(50).await;
    }
    println!("{aac} AAC frames for 1 s");
    assert!(ended);
    // 1 s at 48 kHz is 47 frames of 1024; the end may be cut at a frame.
    assert!(aac >= 40, "{aac}");
    drop(handle);
    engine.stop_all().await;
}

/// Acceptance of WP19: each output runs 60 s. All four at once, from the primary screen and
/// the sound of the computer.
#[tokio::test(flavor = "local")]
#[ignore = "needs a screen, an encoder and a sound device; takes a minute"]
async fn every_output_runs_a_minute() {
    let engine = engine();
    let source = primary();
    let (spec, mut packets_from) = packets(&source);
    let (packets_out, _) = start(&engine, spec).await;
    let rtc = PipelineSpec {
        paused: false,
        input: EngineInput::Desktop {
            source_id: source.clone(),
            audio: true,
        },
        video: Some(video()),
        audio: Some(AudioParams {
            bitrate_kbps: 128,
            mute_local: false,
        }),
        output: PipelineOutput::Rtc,
    };
    let (rtc_out, _) = start(&engine, rtc).await;
    let sound = Arc::new(Counts::default());
    let spec = PipelineSpec {
        paused: false,
        input: EngineInput::Audio,
        video: None,
        audio: None,
        output: PipelineOutput::Pcm(pcm(&sound)),
    };
    let (pcm_out, _) = start(&engine, spec).await;
    let mirror = Arc::new(Counts::default());
    let spec = PipelineSpec {
        paused: false,
        input: EngineInput::Desktop {
            source_id: source,
            audio: false,
        },
        video: Some(video()),
        audio: None,
        output: PipelineOutput::Mirror {
            video: Box::new(CountingVideo(mirror.clone())),
            sound: None,
            key_frame_every: Duration::from_secs(1),
        },
    };
    let (mirror_out, _) = start(&engine, spec).await;
    let mut all = [packets_out, rtc_out, pcm_out, mirror_out];
    let mut pictures = 0;
    let mut worst = 0;
    for second in 0..60 {
        sleep(1000).await;
        let (n, _) = count(&mut packets_from);
        pictures += n;
        if second > 0 {
            worst = worst.max(30 - n.min(30));
        }
        for opened in &mut all {
            assert!(
                !stopped(&mut opened.events),
                "an output stopped after {second} s"
            );
        }
    }
    let units = engine
        .client
        .inspect(|backend| backend.units())
        .await
        .unwrap();
    let rtc_frames = units.iter().map(|u| u.2.frames).collect::<Vec<_>>();
    println!(
        "60 s: Packets {pictures} pictures (worst second {} short of 30), Mirror {} pictures and {} key, \
         PCM {} frames with {} gaps, video units' frames {rtc_frames:?}",
        worst,
        mirror.pictures.load(Ordering::Relaxed),
        mirror.keys.load(Ordering::Relaxed),
        sound.frames.load(Ordering::Relaxed),
        sound.gaps.load(Ordering::Relaxed),
    );
    assert!(pictures >= 25 * 60);
    assert!(mirror.keys.load(Ordering::Relaxed) >= 55);
    assert!(sound.frames.load(Ordering::Relaxed) >= 48_000 * 58);
    drop(all);
    engine.stop_all().await;
}

/// Handles this process has open.
#[cfg(windows)]
fn handle_count() -> u32 {
    use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};
    let mut count = 0;
    // SAFETY: the pseudo handle of this process and a valid out pointer.
    unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut count) }.unwrap();
    count
}

/// Threads of this process.
#[cfg(windows)]
fn thread_count() -> u32 {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    let own = std::process::id();
    let mut entry = THREADENTRY32 {
        dwSize: size_of::<THREADENTRY32>() as u32,
        ..Default::default()
    };
    let mut count = 0;
    // SAFETY: a snapshot of all threads, walked with an entry of the right size, then closed.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0).unwrap();
        let mut more = Thread32First(snapshot, &mut entry).is_ok();
        while more {
            count += u32::from(entry.th32OwnerProcessID == own);
            more = Thread32Next(snapshot, &mut entry).is_ok();
        }
        let _ = CloseHandle(snapshot);
    }
    count
}

#[cfg(windows)]
fn private_bytes() -> usize {
    use windows::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows::Win32::System::Threading::GetCurrentProcess;
    let mut counters = PROCESS_MEMORY_COUNTERS_EX {
        cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        ..Default::default()
    };
    // SAFETY: the size given is that of the struct.
    unsafe {
        GetProcessMemoryInfo(
            GetCurrentProcess(),
            (&raw mut counters).cast::<PROCESS_MEMORY_COUNTERS>(),
            counters.cb,
        )
    }
    .unwrap();
    counters.PrivateUsage
}

/// Files, sockets and events this process has open.
#[cfg(target_os = "linux")]
fn handle_count() -> u32 {
    std::fs::read_dir("/proc/self/fd").unwrap().count() as u32
}

/// Threads of this process.
#[cfg(target_os = "linux")]
fn thread_count() -> u32 {
    std::fs::read_dir("/proc/self/task").unwrap().count() as u32
}

#[cfg(target_os = "linux")]
fn private_bytes() -> usize {
    let text = std::fs::read_to_string("/proc/self/smaps_rollup").unwrap();
    let private = text.lines().filter(|line| line.starts_with("Private_"));
    let sizes = private.map(|line| line.split_whitespace().nth(1).unwrap());
    sizes.map(|kb| kb.parse::<usize>().unwrap() * 1024).sum()
}

/// Acceptance of WP19: 20 restarts do not grow memory. Each start delivers pictures and ends
/// with a standby, as when the computer goes to sleep.
#[tokio::test(flavor = "local")]
#[ignore = "needs a screen and an encoder"]
async fn twenty_restarts_do_not_grow_memory() {
    const ROUNDS: usize = 22;
    let engine = engine();
    let source = primary();
    let mut after = Vec::new();
    let mut handles = Vec::new();
    let mut threads = Vec::new();
    for round in 0..ROUNDS {
        let (spec, mut from) = packets(&source);
        let (opened, _) = start(&engine, spec).await;
        sleep(300).await;
        assert!(count(&mut from).0 > 0, "round {round}");
        drop(opened);
        engine.stop_all().await;
        engine.allow_start();
        after.push(private_bytes());
        // Threads that are given up end a little later.
        sleep(200).await;
        handles.push(handle_count());
        threads.push(thread_count());
    }
    println!("handles by round: {handles:?}");
    println!("threads by round: {threads:?}");
    // Counted, so a thread left behind per restart shows, which memory would not. Handles grow
    // by about 3 per restart (357 to 419 in 22 rounds); video alone, without this crate, did the
    // same in a probe of the review (353 to 368 in 6 rounds), so they are only printed here.
    assert!(
        threads[ROUNDS - 1] <= threads[2] + 3,
        "threads: {threads:?}"
    );
    let mb = |bytes: usize| bytes as f64 / 1_048_576.0;
    let rounds: Vec<_> = after.iter().map(|b| mb(*b).round() as u32).collect();
    println!("private memory by round, MB: {rounds:?}");
    // The first two rounds load the drivers. After that the graphics driver's pools come and go
    // in steps of about 15 MB (52 rounds went up and down between 122 and 155 MB), so the
    // middle of the first ten rounds is compared with the middle of the last ten.
    let median = |list: &[u32]| {
        let mut list = list.to_vec();
        list.sort_unstable();
        list[list.len() / 2]
    };
    let early = median(&rounds[2..12]);
    let late = median(&rounds[ROUNDS - 10..]);
    println!("middle of rounds 3 to 12: {early} MB, of the last ten: {late} MB");
    assert!(late < early + 20, "{early} MB, then {late} MB");
}

/// 3.2: a new input flushes the receiver once, and the frame count goes on without a gap.
/// The sound of the computer first, then a silent file.
#[tokio::test(flavor = "local")]
#[ignore = "needs a sound device"]
async fn a_new_input_flushes_once_and_counts_on() {
    let folder = TempFolder::new();
    let path = super::player::quiet(&folder, "quiet", 48_000, 96_000);
    let engine = engine();
    let sound = Arc::new(Counts::default());
    let spec = PipelineSpec {
        paused: false,
        input: EngineInput::Audio,
        video: None,
        audio: None,
        output: PipelineOutput::Pcm(pcm(&sound)),
    };
    let (Opened { handle, mut events }, _) = start(&engine, spec).await;
    sleep(1000).await;
    let before = sound.frames.load(Ordering::Relaxed);
    handle.update(farscreen_core::PipelineChange {
        input: Some(EngineInput::File(FileInput {
            path,
            ffmpeg: None,
            has_video: false,
            start_sec: 0.0,
        })),
        ..Default::default()
    });
    sleep(500).await;
    handle.player(PlayerAction::Play);
    sleep(1000).await;
    let after = sound.frames.load(Ordering::Relaxed);
    let seen = farscreen_core::testing::drain(&mut events);
    let playing = seen.iter().any(
        |e| matches!(e, PipelineEvent::Player(status) if status.state == PlaybackState::Playing),
    );
    println!(
        "{before} frames before the switch, {after} after, {} flushes, {} gaps",
        sound.flushes.load(Ordering::Relaxed),
        sound.gaps.load(Ordering::Relaxed)
    );
    assert!(playing);
    assert!(!stopped(&mut events));
    assert_eq!(sound.flushes.load(Ordering::Relaxed), 1);
    assert_eq!(sound.gaps.load(Ordering::Relaxed), 0);
    assert!(after > before + 48_000);
    drop(handle);
    engine.stop_all().await;
}

/// Previews of a screen that no pipeline captures: whether video gives any.
#[tokio::test(flavor = "local")]
#[ignore = "needs a screen"]
async fn previews_of_an_idle_screen() {
    let engine = engine();
    let source = primary();
    let mut ready = engine.previews().subscribe();
    engine.set_preview_sources(
        std::slice::from_ref(&source),
        Duration::from_millis(500),
        320,
    );
    sleep(3000).await;
    let idle = farscreen_core::testing::drain(&mut ready).len();
    let (spec, _from) = packets(&source);
    let (opened, _) = start(&engine, spec).await;
    sleep(3000).await;
    let running = farscreen_core::testing::drain(&mut ready).len();
    let (jpeg, version) = engine.preview(&source).unwrap_or_default();
    println!(
        "previews in 3 s: {idle} while idle, {running} while captured; last {} bytes, version {version}",
        jpeg.len()
    );
    assert!(running >= 1);
    assert!(jpeg.starts_with(&[0xff, 0xd8]));
    drop(opened);
    engine.stop_all().await;
}

/// Review of WP19: a paused Mirror goes on with the frozen picture (video's `set_paused`, the
/// TypeScript's frozen snapshot), and a Mirror that loses its picture for a while, here by
/// switching to the computer's sound alone, gets it back with the same writer.
#[tokio::test(flavor = "local")]
#[ignore = "needs a screen and an encoder"]
async fn a_mirror_keeps_its_writer_through_pause_and_a_new_input() {
    let engine = engine();
    let source = primary();
    let counts = Arc::new(Counts::default());
    let desktop = || EngineInput::Desktop {
        source_id: source.clone(),
        audio: false,
    };
    let spec = PipelineSpec {
        paused: false,
        input: desktop(),
        video: Some(video()),
        audio: None,
        output: PipelineOutput::Mirror {
            video: Box::new(CountingVideo(counts.clone())),
            sound: None,
            key_frame_every: Duration::from_secs(10),
        },
    };
    let (Opened { handle, mut events }, _) = start(&engine, spec).await;
    let pictures = || counts.pictures.load(Ordering::Relaxed);
    sleep(1000).await;
    assert!(pictures() > 0);

    handle.set_paused(true);
    sleep(300).await;
    let before = pictures();
    sleep(1000).await;
    let paused = pictures() - before;
    println!("1 s paused: {paused} pictures");
    assert!(
        paused >= 5,
        "a paused mirror goes on with repeats: {paused}"
    );
    handle.set_paused(false);

    handle.update(farscreen_core::PipelineChange {
        input: Some(EngineInput::Audio),
        ..Default::default()
    });
    sleep(500).await;
    handle.update(farscreen_core::PipelineChange {
        input: Some(desktop()),
        ..Default::default()
    });
    sleep(300).await;
    let before = pictures();
    sleep(1500).await;
    let back = pictures() - before;
    println!("1.5 s after the screen came back: {back} pictures");
    assert!(back >= 5, "the picture came back: {back}");
    assert!(!stopped(&mut events));
    drop(handle);
    engine.stop_all().await;
}
