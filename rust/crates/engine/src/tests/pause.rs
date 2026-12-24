//! Pauses of pipelines that show the same as others, on a desktop of their own like `linux.rs`.

use std::sync::Arc;
use std::time::Duration;

use farscreen_core::{
    EngineClient, H264Config, MediaPacket, PipelineChange, PipelineSpec, VideoParams,
};
use tokio::sync::mpsc;

use super::linux::window::Window;
use super::linux::{collect, lightness};
use super::real::{engine, packets, sleep, start, video};

const LIGHT: u32 = 0xc0_c0_c0;
const DARK: u32 = 0x20_20_20;

/// What a pipeline has sent. All of it, as nothing can be decoded without the key frame before it.
struct Sent {
    from: mpsc::Receiver<MediaPacket>,
    h264: Vec<u8>,
    formats: Vec<Arc<H264Config>>,
    looked_at: usize,
}

impl Sent {
    fn new(from: mpsc::Receiver<MediaPacket>) -> Self {
        Self {
            from,
            h264: Vec::new(),
            formats: Vec::new(),
            looked_at: 0,
        }
    }

    /// The lightness of the pictures since the last look.
    fn look(&mut self) -> Vec<u8> {
        let (h264, _, pictures) = collect(&mut self.from);
        self.h264.extend(h264);
        self.formats.extend(pictures.into_iter().map(|p| p.config));
        self.formats.dedup();
        let new = lightness(self.h264.clone()).split_off(self.looked_at);
        self.looked_at += new.len();
        new
    }

    /// The darkest and the lightest of them.
    fn range(&mut self) -> (u8, u8) {
        let new = self.look();
        assert!(new.len() >= 5, "{} pictures", new.len());
        (*new.iter().min().unwrap(), *new.iter().max().unwrap())
    }
}

/// Whatever others do that show the same: nobody who is paused gets a picture from after the pause, and
/// nobody who is live has to do without.
#[tokio::test(flavor = "local")]
#[ignore = "needs a desktop, see the top of linux.rs"]
async fn a_pause_beside_others_keeps_its_picture() {
    let mut window = Window::open(100, 100, 640, 360, LIGHT);
    let engine = engine();
    let (spec, from) = packets(&window.source());
    let mut a = Sent::new(from);
    let (first, _) = start(&engine, spec).await;
    let (spec, from) = packets(&window.source());
    let mut b = Sent::new(from);
    let (second, _) = start(&engine, spec).await;
    sleep(500).await;
    // Too little for a new size of a running stream, so the pause is no reason for one either.
    window.resize(600, 340);
    window.fill(LIGHT);
    sleep(500).await;
    first.handle.set_paused(true);
    // Until the control thread has done it.
    engine.client.inspect(|_| ()).await.unwrap();
    a.look();
    window.fill(DARK);
    sleep(1500).await;
    let ((darkest, _), (live, _)) = (a.range(), b.range());
    assert!(darkest > 150, "{darkest}: from after the pause");
    assert!(live < 60, "{live}: the live one stands still");

    // One that comes now, one that pauses later, and the end of the last live one.
    let (spec, from) = packets(&window.source());
    let mut c = Sent::new(from);
    let (last, _) = start(&engine, spec).await;
    second.handle.set_paused(true);
    engine.client.inspect(|_| ()).await.unwrap();
    b.look();
    window.fill(LIGHT);
    sleep(1000).await;
    assert!(c.range().1 > 150);
    drop(last);
    sleep(1000).await;
    let ((_, lightest), (darkest, _)) = (b.range(), a.range());
    assert!(lightest < 60, "{lightest}: from after the second pause");
    assert!(darkest > 150, "{darkest}: from after the first pause");

    window.fill(DARK);
    first.handle.set_paused(false);
    sleep(1000).await;
    let (darkest, _) = a.range();
    assert!(darkest < 60, "{darkest}: it does not go on");
    // Another one would make a Chromecast load the stream again.
    assert_eq!((a.formats.len(), b.formats.len()), (1, 1));
    engine.stop_all().await;
}

/// The quality is changed in the meantime. A new encoder for that would know only what the screen shows now.
#[tokio::test(flavor = "local")]
#[ignore = "needs a desktop, see the top of linux.rs"]
async fn a_paused_picture_stays_when_the_quality_changes() {
    let window = Window::open(100, 100, 640, 360, LIGHT);
    let engine = engine();
    let (spec, from) = packets(&window.source());
    let mut sent = Sent::new(from);
    let (pipeline, _) = start(&engine, spec).await;
    sleep(500).await;
    pipeline.handle.set_paused(true);
    engine.client.inspect(|_| ()).await.unwrap();
    sent.look();
    window.fill(DARK);
    let slower = VideoParams {
        bitrate_kbps: 1000,
        ..video()
    };
    let smaller = VideoParams {
        max_width: 320,
        max_height: 180,
        ..slower
    };
    for (params, formats) in [(slower, 1), (smaller, 2)] {
        pipeline.handle.update(PipelineChange {
            video: Some(Some(params)),
            ..PipelineChange::default()
        });
        sleep(1000).await;
        let (darkest, _) = sent.range();
        assert!(darkest > 150, "{darkest}: the picture of the pause is gone");
        assert_eq!(sent.formats.len(), formats);
    }
    pipeline.handle.set_paused(false);
    // Whoever comes now and wants what this one had before gets that, and not the smaller picture.
    let (spec, from) = packets(&window.source());
    let mut live = Sent::new(from);
    let (_live, _) = start(&engine, spec).await;
    sleep(1000).await;
    sent.look();
    sleep(500).await;
    assert!(sent.range().1 < 60, "it does not go on");
    live.look();
    let widths = |sent: &Sent| sent.formats.iter().map(|f| f.width).collect::<Vec<_>>();
    assert_eq!((widths(&sent), widths(&live)), (vec![640, 320], vec![640]));
    engine.stop_all().await;
}

/// The paused one begins first, and the live one before anything was sent. Neither may wait for the other,
/// or get what is meant for it.
#[tokio::test(flavor = "local")]
#[ignore = "needs a desktop, see the top of linux.rs"]
async fn a_paused_and_a_live_one_start_together() {
    let window = Window::open(100, 100, 640, 360, LIGHT);
    let engine = engine();
    let (spec, from) = packets(&window.source());
    let mut black = Sent::new(from);
    let paused = engine.start(PipelineSpec {
        paused: true,
        ..spec
    });
    let (spec, from) = packets(&window.source());
    let mut live = Sent::new(from);
    let running = engine.start(spec);
    let both = async { tokio::try_join!(paused, running).unwrap() };
    let both = tokio::time::timeout(Duration::from_secs(10), both).await;
    let (_paused, running) = both.unwrap();
    sleep(1000).await;
    drop(running);
    sleep(1000).await;
    let (_, lightest) = black.range();
    assert!(lightest < 30, "{lightest}: nothing was to be seen");
    // Encoders start with a coarse picture.
    let (_, lightest) = live.range();
    assert!(lightest > 150, "{lightest}");
    engine.stop_all().await;
}
