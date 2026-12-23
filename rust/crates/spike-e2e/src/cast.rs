//! Screen and sound of this computer, sent to one page at a time.

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use farscreen_rtc::audio::{SoundSource, SystemAudio};
use farscreen_rtc::rtc::h264::H264Framing;
use farscreen_rtc::rtc::{
    MediaSender, RtcEvent, RtcOptions, RtcPeer, RtcSignal, RtcState, RtcStats, VideoFrame,
    local_addresses,
};
use farscreen_rtc::sound::SoundTrack;
use farscreen_video::{
    AccessUnit, CaptureTarget, EncoderChoice, Pacing, Pipeline, PipelineSpec, Profile, RateControl,
    Stats, Timestamp, VideoEngine, VideoEvent, VideoParams,
};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::sync::mpsc;

#[cfg(windows)]
use crate::awake::KeepAwake;
use crate::rate::RateAdapter;
use crate::slow_link::SlowLink;

const AUDIO_KBPS: u32 = 128;
/// How long capture goes on without a page. Reloads and short breaks then cost no new encoder:
/// opening one takes over a second and leaks a few handles inside the Intel driver.
const LINGER: Duration = Duration::from_secs(30);

pub type ToPage = mpsc::UnboundedSender<Value>;

#[derive(Debug, Clone)]
pub struct CastOptions {
    pub source: CaptureTarget,
    pub video: VideoParams,
    pub encoder: EncoderChoice,
    pub sound: bool,
    pub lip_sync: bool,
    /// Send through a relay whose speed can be limited.
    pub slow_link: bool,
}

struct Session {
    id: String,
    peer: RtcPeer,
    link: Option<SlowLink>,
    sound: Option<SoundTrack>,
    rate: RateAdapter,
    stats: Option<RtcStats>,
    #[cfg(windows)]
    _awake: Option<KeepAwake>,
}

/// Puts capture times on the clock of the connection. Both count the performance counter, so one
/// pair of readings is enough, and converted times keep their order.
#[derive(Clone, Copy)]
struct Clock {
    instant: Instant,
    timestamp: Timestamp,
}

impl Clock {
    fn new() -> Self {
        Self {
            timestamp: Timestamp::now(),
            instant: Instant::now(),
        }
    }

    fn instant(self, time: Timestamp) -> Instant {
        self.instant + time.since(self.timestamp)
    }
}

/// What the video callback needs. It runs on the encoder's thread.
struct Outlet {
    media: Mutex<Option<MediaSender>>,
    clock: Clock,
    refused: AtomicU64,
}

impl Outlet {
    fn frame(&self, unit: &AccessUnit) {
        if let Some(media) = &*self.media.lock() {
            let taken = media.video(VideoFrame {
                data: unit.annex_b().to_vec(),
                framing: H264Framing::AnnexB,
                key: unit.key,
                captured: self.clock.instant(unit.time),
            });
            self.refused.fetch_add(u64::from(!taken), Ordering::Relaxed);
        }
    }
}

pub struct Cast {
    options: CastOptions,
    engine: VideoEngine,
    audio: SystemAudio,
    outlet: Arc<Outlet>,
    pipeline: Mutex<Option<Pipeline>>,
    session: Mutex<Option<Session>>,
    count: AtomicU64,
    /// How often the pictures had to wait for the network.
    holds: AtomicU64,
    /// Speed limit of the slow link, 0 for none.
    pub limit_kbps: Arc<AtomicU32>,
}

impl Cast {
    pub fn new(options: CastOptions) -> Result<Arc<Self>> {
        Ok(Arc::new(Self {
            options,
            engine: VideoEngine::new(),
            audio: SystemAudio::new(SoundSource::Programs, None)?,
            outlet: Arc::new(Outlet {
                media: Mutex::new(None),
                clock: Clock::new(),
                refused: AtomicU64::new(0),
            }),
            pipeline: Mutex::new(None),
            session: Mutex::new(None),
            count: AtomicU64::new(0),
            holds: AtomicU64::new(0),
            limit_kbps: Arc::new(AtomicU32::new(0)),
        }))
    }

    /// Connects to a page that just said hello and returns the id of the session. Needs a tokio
    /// runtime.
    pub fn start(self: &Arc<Self>, to_page: &ToPage) -> Result<String> {
        let number = self.count.fetch_add(1, Ordering::Relaxed) + 1;
        let id = format!("session-{number}");
        // The old connection goes first, or its last signals could follow the new start message.
        self.drop_session();
        self.run_pipeline()?;
        let _ = to_page.send(json!({
            "t": "rtc.start", "sessionId": id, "audio": self.options.sound, "video": true,
        }));
        let ceiling = self.options.video.bitrate_kbps;
        let mut options = RtcOptions {
            video_kbps: ceiling,
            audio_kbps: AUDIO_KBPS,
            ports: Some(4822..=4899),
            lip_sync: self.options.lip_sync,
            ..RtcOptions::default()
        };
        options.media.audio = self.options.sound;
        let link = match self.options.slow_link {
            true => Some(SlowLink::start(own_address()?, self.limit_kbps.clone())?),
            false => None,
        };
        let (events, mut inbox) = mpsc::unbounded_channel();
        let peer = RtcPeer::start(options, move |event| {
            let _ = events.send(event);
        })?;
        let media = peer.media();
        let sound = match self.options.sound {
            true => {
                let media = media.clone();
                Some(SoundTrack::start(&self.audio, media, AUDIO_KBPS, false)?)
            }
            false => None,
        };
        let rate = RateAdapter::new(ceiling, AUDIO_KBPS);
        self.set_bitrate(rate.current());
        *self.session.lock() = Some(Session {
            id: id.clone(),
            peer,
            link,
            sound,
            rate,
            stats: None,
            #[cfg(windows)]
            _awake: KeepAwake::start()
                .inspect_err(|err| tracing::warn!(%err, "the display may go to sleep"))
                .ok(),
        });
        *self.outlet.media.lock() = Some(media);
        let (cast, session_id, to_page) = (self.clone(), id.clone(), to_page.clone());
        tokio::spawn(async move {
            while let Some(event) = inbox.recv().await {
                cast.handle(event, &session_id, &to_page);
            }
        });
        Ok(id)
    }

    /// The page has gone. The pipeline stays a while for the next one.
    pub fn end(self: &Arc<Self>, id: &str) {
        // A reloaded page may have taken over already.
        if self.session.lock().as_ref().is_none_or(|s| s.id != id) {
            return;
        }
        self.drop_session();
        let (cast, count) = (self.clone(), self.count.load(Ordering::Relaxed));
        tokio::spawn(async move {
            tokio::time::sleep(LINGER).await;
            if cast.count.load(Ordering::Relaxed) == count {
                // Closing an encoder blocks for a moment.
                let _ = tokio::task::spawn_blocking(move || cast.stop_pipeline()).await;
            }
        });
    }

    pub fn close(&self) {
        self.drop_session();
        self.stop_pipeline();
    }

    /// A signal from the page.
    pub fn signal(&self, id: &str, signal: RtcSignal) {
        if let Some(session) = self.session.lock().as_ref().filter(|s| s.id == id) {
            let signal = match &session.link {
                Some(link) => link.to_sender(signal),
                None => Some(signal),
            };
            if let Some(signal) = signal {
                session.peer.signal(signal);
            }
        }
    }

    pub fn restart_ice(&self) {
        if let Some(session) = &*self.session.lock() {
            session.peer.restart_ice();
        }
    }

    pub fn video_stats(&self) -> Option<Stats> {
        self.pipeline.lock().as_ref().map(Pipeline::stats)
    }

    /// Everything about the connection that is worth a look once a second.
    pub fn report(&self) -> Value {
        let session = self.session.lock();
        let Some(session) = &*session else {
            return Value::Null;
        };
        let sound = session.sound.as_ref().map(|sound| {
            let health = sound.health();
            json!({
                "gaps": health.gaps, "skips": health.skips, "ppm": health.correction_ppm.round(),
            })
        });
        json!({
            "session": session.id,
            "encoderKbps": session.rate.current(),
            "stats": session.stats,
            "sound": sound,
            "holds": self.holds.load(Ordering::Relaxed),
            "refused": self.outlet.refused.load(Ordering::Relaxed),
        })
    }

    fn handle(&self, event: RtcEvent, id: &str, to_page: &ToPage) {
        match event {
            RtcEvent::Signal(signal) => {
                let signal = match self.session.lock().as_ref().filter(|s| s.id == id) {
                    Some(Session { link: Some(l), .. }) => l.to_page(signal),
                    _ => Some(signal),
                };
                if let Some(signal) = signal {
                    let _ = to_page
                        .send(json!({ "t": "rtc.signal", "sessionId": id, "signal": signal }));
                }
            }
            RtcEvent::State(state) => {
                print(json!({ "session": id, "state": state }));
                if state != RtcState::Connected
                    && let Some(session) = self.session.lock().as_mut().filter(|s| s.id == id)
                {
                    session.stats = None;
                }
            }
            RtcEvent::KeyFrame(reason) => {
                print(json!({ "session": id, "keyFrame": reason }));
                if let Some(pipeline) = &*self.pipeline.lock() {
                    pipeline.request_key_frame();
                }
            }
            RtcEvent::Backlog(backlog) => {
                if self.session.lock().as_ref().is_some_and(|s| s.id == id)
                    && let Some(pipeline) = &*self.pipeline.lock()
                {
                    pipeline.set_held(backlog);
                    self.holds.fetch_add(u64::from(backlog), Ordering::Relaxed);
                }
            }
            RtcEvent::Bandwidth { kbps } => self.adapt(id, |session| session.rate.estimate(kbps)),
            RtcEvent::Stats(stats) => self.adapt(id, |session| session.stats = Some(stats)),
        }
    }

    /// Notes something about the session and changes the bitrate if it is time to. The
    /// connection itself keeps the ceiling as its goal: if it only looked for the bandwidth that
    /// is used now, the estimate could never rise again.
    fn adapt(&self, id: &str, note: impl FnOnce(&mut Session)) {
        let kbps = {
            let mut session = self.session.lock();
            let Some(session) = session.as_mut().filter(|s| s.id == id) else {
                return;
            };
            note(session);
            session.rate.poll(Instant::now())
        };
        if let Some(kbps) = kbps {
            self.set_bitrate(kbps);
        }
    }

    fn set_bitrate(&self, kbps: u32) {
        if let Some(pipeline) = &*self.pipeline.lock() {
            // Only the bitrate may differ: a new frame rate would open another encoder.
            pipeline.configure(VideoParams {
                bitrate_kbps: kbps,
                ..self.options.video
            });
        }
    }

    fn run_pipeline(&self) -> Result<()> {
        let mut slot = self.pipeline.lock();
        if slot.is_some() {
            return Ok(());
        }
        let spec = PipelineSpec {
            source: Some(self.options.source.into()),
            video: self.options.video,
            pacing: Pacing::Live,
            profile: Profile::ConstrainedBaseline,
            rate_control: RateControl::Steady,
            key_frame_interval: None,
            encoder: self.options.encoder.clone(),
        };
        let outlet = self.outlet.clone();
        *slot = Some(self.engine.start(spec, move |event| match event {
            VideoEvent::Frame(unit) => {
                if let Some(config) = &unit.config {
                    tracing::debug!(codec = config.codec(), info = ?config.info, "key frame");
                }
                outlet.frame(&unit);
            }
            VideoEvent::Started {
                encoder,
                width,
                height,
            } => print(json!({ "encoder": encoder.name, "width": width, "height": height })),
            VideoEvent::SourceClosed => print(json!({ "source": "closed" })),
            #[cfg(target_os = "linux")]
            VideoEvent::SourceShared(..) => {}
            VideoEvent::Failed(err) => print(json!({ "failed": err.to_string() })),
        })?);
        Ok(())
    }

    fn stop_pipeline(&self) {
        let pipeline = self.pipeline.lock().take();
        if let Some(pipeline) = pipeline {
            pipeline.stop();
            print(json!({ "encoder": null }));
        }
    }

    fn drop_session(&self) {
        *self.outlet.media.lock() = None;
        // Closing waits for the connection's thread, so the lock must be free by then.
        let old = self.session.lock().take();
        drop(old);
        // Nobody else will let go of the pictures that this connection held back.
        if let Some(pipeline) = &*self.pipeline.lock() {
            pipeline.set_held(false);
        }
    }
}

fn own_address() -> Result<Ipv4Addr> {
    let addresses = local_addresses()?;
    Ok(addresses.first().context("no network address")?.ip)
}

pub fn print(line: Value) {
    println!("{line}");
}
