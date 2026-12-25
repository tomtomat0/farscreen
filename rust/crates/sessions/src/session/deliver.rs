//! The delivery of the newest wish: a live picture or sound, or the current item of the queue.
//! A newer wish drops this future; what it acquired goes with it.

use super::{Delivery, Kind, KindHandles, MediaProgress, Msg, OnDrop, Session, failure};
use crate::plan::{LivePlan, PlanArgs, PlanSource, mirror_video, plan_live, same_shape};
use crate::queue::{Outcome, current_position};
use crate::shared::Holder;
use farscreen_core::{
    ANSWER_LIMIT, EngineCapabilities, EngineInput, LiveFormat, LoadRequest, MirrorFormat,
    MirrorLink, PipelineChange, PipelineOutput, PipelineSpec, PlayerAction, PreparedMedia,
    ReceiverConnection, Result, Task, Want, ids, spawn_logged, within,
};
use farscreen_model::{
    ErrorCode, FarscreenError, LatencyClass, MediaKind, PlaybackState, PlaybackStatus,
    PortalSource, Receiver, SessionState, SourceSpec, TransportKind,
};
use std::net::IpAddr;
use std::rc::Rc;
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::time::Instant;

/// Key frames at least this often, so that a receiver that lost data recovers by itself.
const MIRROR_KEY_FRAME: Duration = Duration::from_secs(10);

/// A failed start of a capture, in the words of the session: a window that vanished is gone.
fn start_error(error: FarscreenError, plan: &LivePlan) -> FarscreenError {
    let EngineInput::Desktop { source_id, .. } = &plan.input else {
        return error;
    };
    if !matches!(error.code, ErrorCode::Closed | ErrorCode::SourceGone) {
        return error;
    }
    if PortalSource::of(source_id).is_some() {
        // It was never there: the text says why the desktop did not share anything.
        return error;
    }
    let what = if source_id.starts_with("window:") {
        "window"
    } else {
        "screen"
    };
    let text = format!("The {what} is no longer there.");
    FarscreenError::new(ErrorCode::SourceGone, text).with_source(error)
}

impl Session {
    /// One request to the receiver, with a time limit.
    pub(super) async fn request<T>(&self, task: Task<Result<T>>) -> Result<T> {
        let name = self.name();
        within(self.svc.timeouts.request, task, || {
            failure(
                ErrorCode::Unreachable,
                format!("{name} did not answer in time."),
            )
        })
        .await
    }

    /// What the receiver should get for a live source.
    pub(super) fn plan(
        &self,
        source: &PlanSource,
        receiver: &Receiver,
        capabilities: &EngineCapabilities,
    ) -> Result<LivePlan> {
        let driver = self.svc.drivers.get(receiver.family).clone();
        let settings = self.svc.base.store.settings();
        let live = self.svc.live.clone();
        let pick =
            move |formats: &[LiveFormat], can: &EngineCapabilities| live.pick_format(formats, can);
        plan_live(&PlanArgs {
            source,
            receiver,
            driver: &*driver,
            settings: &settings,
            capabilities,
            pick_format: &pick,
        })
    }

    /// Works towards the newest wish on an open connection.
    pub(super) async fn work(self: Rc<Self>) -> Result<()> {
        let Some(receiver) = self.receiver() else {
            let text = "The receiver is no longer available.";
            return Err(failure(ErrorCode::Unreachable, text));
        };
        match self.plan_source() {
            None => self.deliver_media(&receiver).await?,
            Some(source) => self.deliver_live(&receiver, source, None).await?,
        }
        let attempts = {
            let mut st = self.st.borrow_mut();
            st.ever_active = true;
            st.drop_still();
            let plan = st.delivery.as_ref().and_then(|d| d.kind.plan());
            st.only_sound = plan.is_some_and(|p| p.video.is_none());
            // Unless the user has wished for something else meanwhile, or has yet to answer the
            // desktop.
            if !st.apply && !st.asked {
                st.wish_shown = true;
                st.before = None;
                if std::mem::take(&mut st.unpause) {
                    st.paused = false;
                }
            }
            if st.attempts > 0 {
                st.timers.healthy = Some(Instant::now() + self.svc.timeouts.healthy);
            }
            st.attempts
        };
        tracing::debug!("{}: delivered after {attempts} retries", self.receiver_id);
        if let Err(error) = self.sync_pause(false).await {
            tracing::debug!("{}: cannot pause after loading: {error}", self.receiver_id);
        }
        self.show_state();
        Ok(())
    }

    async fn capabilities(&self) -> Result<EngineCapabilities> {
        let engine = self.svc.engine.clone();
        within(
            self.svc.timeouts.engine_ready,
            async move { Ok(engine.capabilities().await) },
            || failure(ErrorCode::Internal, "The capture engine did not start."),
        )
        .await
    }

    async fn deliver_live(
        self: &Rc<Self>,
        receiver: &Receiver,
        source: PlanSource,
        media: Option<u64>,
    ) -> Result<()> {
        let capabilities = self.capabilities().await?;
        loop {
            let plan = self.plan(&source, receiver, &capabilities)?;
            if media.is_none() {
                self.st.borrow_mut().media = None;
            }
            let (same, old_picture) = {
                let st = self.st.borrow();
                let d = st.delivery.as_ref();
                // It gets a stream of its own, which starts black. Not when it goes on anyway.
                let old = st.starts_paused() && d.is_some_and(Delivery::has_old_picture);
                let same = d
                    .and_then(|d| d.kind.plan())
                    .is_some_and(|p| p.key == plan.key);
                let reload = d.is_some_and(Delivery::must_load);
                let same =
                    (same && !old && media.is_none() && d.is_some_and(|d| d.media.is_none()))
                        .then_some((reload, d.map_or(0, |d| d.id)));
                (same, old)
            };
            if let Some((reload, id)) = same {
                if reload {
                    self.load_stream(receiver, id).await?;
                }
                return Ok(());
            }
            if !old_picture && self.switch_in_place(receiver, &plan, media).await? {
                return Ok(());
            }
            if media.is_none()
                && !old_picture
                && let Some((reload, id)) = self.stays_still(&plan)
            {
                if reload {
                    self.load_stream(receiver, id).await?;
                }
                return Ok(());
            }
            let conn = self.conn()?;
            if matches!(
                plan.format,
                LiveFormat::Http { .. } | LiveFormat::Hls { .. }
            ) {
                return self.deliver_stream(receiver, plan, media).await;
            }
            if self.release_delivery()
                && let Err(error) = self.request(conn.stop()).await
            {
                tracing::debug!(
                    "{}: stop before a real-time session failed: {error}",
                    self.receiver_id
                );
            }
            self.waits_for_picture(&plan);
            let realtime = match plan.format {
                LiveFormat::WebRtc => {
                    self.open_rtc(&*conn, plan.clone(), media).await?;
                    TransportKind::Webrtc
                }
                LiveFormat::Pcm {
                    sample_rate,
                    block_frames,
                } => {
                    self.open_pcm(&*conn, plan.clone(), sample_rate, block_frames, media)
                        .await?;
                    TransportKind::Pcm
                }
                LiveFormat::AirplayMirror { .. } => {
                    match self.open_mirror(&*conn, plan.clone(), media).await {
                        Ok(()) => TransportKind::AirplayMirror,
                        Err(error) => {
                            // A driver stops offering mirroring after a failed start: go on with
                            // its next format. A vanished window is for the manager.
                            if error.code == ErrorCode::SourceGone {
                                return Err(error);
                            }
                            let next = self.plan(&source, receiver, &capabilities)?;
                            if matches!(next.format, LiveFormat::AirplayMirror { .. }) {
                                return Err(error);
                            }
                            tracing::info!(
                                "{}: screen mirroring did not start, using the next format: {error}",
                                self.receiver_id
                            );
                            continue;
                        }
                    }
                }
                LiveFormat::Http { .. } | LiveFormat::Hls { .. } => {
                    return self.deliver_stream(receiver, plan, media).await;
                }
            };
            let mut st = self.st.borrow_mut();
            st.transport = Some(realtime);
            st.latency = Some(match realtime {
                TransportKind::Webrtc | TransportKind::AirplayMirror => LatencyClass::Realtime,
                _ => receiver.capabilities.live_latency,
            });
            return Ok(());
        }
    }

    /// The sound alone has ended, or the receiver has just come back, and the desktop may ask before there is
    /// a picture: nothing is sent until then.
    fn waits_for_picture(&self, plan: &LivePlan) {
        let waits = {
            let st = self.st.borrow();
            let shown = matches!(st.state, SessionState::Active | SessionState::Paused);
            let ended = shown && st.before == Some(SourceSpec::Audio);
            let back = st.state == SessionState::Reconnecting && st.before.is_some();
            st.delivery.is_none() && plan.portal().is_some() && (ended || back)
        };
        if waits {
            self.set(SessionState::Connecting, None);
        }
    }

    /// Whether what the user has paused is still the wished source. Another pipeline for it would only have
    /// what is on the screen now, so what the settings change waits until sending goes on. Returns what the
    /// receiver has to load again, if so.
    fn stays_still(&self, plan: &LivePlan) -> Option<(bool, u64)> {
        let st = self.st.borrow();
        let d = st.delivery.as_ref().filter(|d| d.frozen)?;
        let current = d.kind.plan().filter(|_| d.media.is_none())?;
        (st.starts_paused() && st.same_source(current, plan)).then_some((d.must_load(), d.id))
    }

    /// Changes what a running delivery sends without setting it up again.
    async fn switch_in_place(
        self: &Rc<Self>,
        receiver: &Receiver,
        plan: &LivePlan,
        media: Option<u64>,
    ) -> Result<bool> {
        let (id, reload) = {
            let mut st = self.st.borrow_mut();
            let Some(d) = st.delivery.as_mut() else {
                return Ok(false);
            };
            let Some(current) = d.kind.plan() else {
                return Ok(false);
            };
            if !same_shape(current, plan) {
                return Ok(false);
            }
            let change = PipelineChange {
                input: Some(plan.input.clone()),
                video: Some(plan.video),
                audio: Some(plan.audio),
            };
            let mut asked =
                (current.source_id() != plan.source_id()).then_some(plan.portal().is_some());
            match &mut d.kind {
                Kind::Stream { lease, plan: p, .. } => {
                    // A stream for a file belongs to its receiver alone, others may be shared:
                    // never mix them.
                    if d.media.is_some() != media.is_some() || !lease.retarget(plan) {
                        return Ok(false);
                    }
                    *p = plan.clone();
                    // Another receiver may have switched it before, and the answer may be there.
                    asked = Some(lease.asked());
                }
                Kind::Mirror {
                    pipeline,
                    format,
                    plan: p,
                    ..
                } => {
                    pipeline.update(PipelineChange {
                        video: Some(plan.video.map(|v| mirror_video(v, *format))),
                        ..change
                    });
                    *p = plan.clone();
                }
                Kind::Rtc {
                    pipeline, plan: p, ..
                }
                | Kind::Pcm {
                    pipeline, plan: p, ..
                } => {
                    pipeline.update(change);
                    *p = plan.clone();
                }
                Kind::Url { .. } => return Ok(false),
            }
            d.media = media;
            let (id, reload) = (d.id, d.must_load());
            if let Some(asked) = asked {
                st.asked = asked;
            }
            (id, reload)
        };
        if media.is_some() {
            self.start_player(id);
        }
        if reload {
            self.load_stream(receiver, id).await?;
        }
        Ok(true)
    }

    /// A live stream that the receiver fetches.
    async fn deliver_stream(
        self: &Rc<Self>,
        receiver: &Receiver,
        plan: LivePlan,
        media: Option<u64>,
    ) -> Result<()> {
        // The picture at which the user has paused, before one from another pipeline.
        let still = match media {
            None => self.take_still(&plan),
            Some(_) => None,
        };
        let kept = still.is_some();
        let next = match still {
            Some(still) => still,
            None => self.open_stream(plan, media).await?,
        };
        let id = next.id;
        let is_hls = (next.kind.plan()).is_some_and(|p| matches!(p.format, LiveFormat::Hls { .. }));
        // Loading replaces whatever the receiver plays; only other kinds of sessions end first.
        let realtime = (self.st.borrow().delivery.as_ref()).is_some_and(|d| d.kind.is_realtime());
        if realtime {
            self.release_delivery();
        }
        let old = self.st.borrow_mut().pending.replace(next);
        if let Some(old) = old {
            self.dispose(old);
        }
        let pending = OnDrop(Some(|| self.drop_pending(id)));
        self.load_stream(receiver, id).await?;
        pending.disarm();
        let next = self.st.borrow_mut().pending.take();
        match next {
            // The desktop may still ask what it shall show next.
            Some(next) if kept => self.replace(next),
            Some(next) => self.install(next),
            None => {}
        }
        if media.is_some() {
            self.start_player(id);
        }
        let mut st = self.st.borrow_mut();
        st.transport = Some(match is_hls {
            true => TransportKind::Hls,
            false => TransportKind::LiveHttp,
        });
        // HLS waits for whole segments, whatever else the receiver could do.
        st.latency = Some(match is_hls {
            true => LatencyClass::Seconds,
            false => receiver.capabilities.live_latency,
        });
        Ok(())
    }

    /// What was kept for the receiver, if it is still paused and `plan` is for the same source.
    fn take_still(&self, plan: &LivePlan) -> Option<Delivery> {
        let mut st = self.st.borrow_mut();
        let shows = |d: &Delivery| match &d.kind {
            Kind::Stream { lease, .. } => st.same_source(&lease.plan(), plan),
            _ => false,
        };
        if (st.still.as_ref()).is_some_and(|d| st.is_paused_at(d) && shows(d)) {
            return st.still.take();
        }
        // It is what the receiver goes back to if the user declines `plan`.
        if st.asked || st.before.is_none() {
            st.drop_still();
        }
        None
    }

    /// A stream for `plan`, shared with others that want the same.
    async fn open_stream(self: &Rc<Self>, plan: LivePlan, media: Option<u64>) -> Result<Delivery> {
        let me = Rc::downgrade(self);
        let holder = Holder {
            id: self.number,
            wanted: Rc::new(move || me.upgrade().and_then(|me| me.wanted_key())),
        };
        self.waits_for_picture(&plan);
        let paused = media.is_none() && self.st.borrow().starts_paused();
        let acquiring = self.svc.streams.acquire(plan.clone(), holder, paused);
        let lease = within(self.start_limit(&plan), acquiring, || {
            failure(ErrorCode::Internal, "The live stream could not be started.")
        })
        .await
        .map_err(|e| start_error(e, &plan))?;
        let id = self.svc.next_number();
        let events = lease
            .events()
            .forward(&self.mailbox, move |e| Msg::Stream(id, e));
        Ok(Delivery {
            id,
            media,
            frozen: paused,
            kind: Kind::Stream {
                plan,
                lease,
                played: false,
                paused_by_receiver: false,
                fetched: false,
                cut_off: false,
                old_picture: false,
            },
            forward: vec![events],
            rtc_wait: None,
        })
    }

    fn drop_pending(&self, id: u64) {
        let pending = {
            let mut st = self.st.borrow_mut();
            match st.pending.as_ref() {
                Some(d) if d.id == id && st.is_paused_at(d) => {
                    // For the next try.
                    st.still = st.pending.take();
                    return;
                }
                Some(d) if d.id == id => st.pending.take(),
                _ => None,
            }
        };
        if let Some(pending) = pending {
            self.dispose(pending);
        }
    }

    /// Tells the receiver to fetch the stream of the delivery `id`, pending or installed.
    pub(super) async fn load_stream(self: &Rc<Self>, receiver: &Receiver, id: u64) -> Result<()> {
        let conn = self.conn()?;
        let (stream, title) = {
            let mut st = self.st.borrow_mut();
            let title = (st.media.as_ref()).map(|m| m.item.title.clone());
            let st = &mut *st;
            let d = [st.delivery.as_mut(), st.pending.as_mut()]
                .into_iter()
                .flatten()
                .find(|d| d.id == id);
            let stream = match d.map(|d| &mut d.kind) {
                Some(Kind::Stream {
                    lease,
                    played,
                    fetched,
                    cut_off,
                    ..
                }) => {
                    *played = false;
                    *fetched = false;
                    *cut_off = false;
                    lease.stream()
                }
                _ => None,
            };
            (stream, title)
        };
        let Some(stream) = stream else {
            return Err(failure(ErrorCode::Internal, "The live stream stopped."));
        };
        let host = receiver.host.parse::<IpAddr>().ok();
        let request = LoadRequest {
            url: stream.url_for(host),
            mime: stream.mime(),
            kind: if stream.has_video() {
                MediaKind::Video
            } else {
                MediaKind::Audio
            },
            live: true,
            title: title.unwrap_or_else(|| self.svc.base.device_name()),
            duration_sec: None,
            start_sec: None,
            size_bytes: None,
            seekable: false,
            subtitles: Vec::new(),
            active_subtitle: None,
            art_url: None,
            width: None,
            height: None,
        };
        let conn = conn.clone();
        self.request(conn.load(request)).await?;
        self.st.borrow_mut().timers.fetch = Some((Instant::now() + self.svc.timeouts.fetch, id));
        self.wake();
        Ok(())
    }

    /// A peer connection to a browser page.
    async fn open_rtc(
        self: &Rc<Self>,
        conn: &dyn ReceiverConnection,
        plan: LivePlan,
        media: Option<u64>,
    ) -> Result<()> {
        let name = self.name();
        if !conn.features().rtc {
            let text = format!("{name} cannot receive a real-time picture.");
            return Err(failure(ErrorCode::Unsupported, text));
        }
        let want = Want {
            video: plan.video.is_some(),
            audio: plan.audio.is_some(),
        };
        // A new id per attempt keeps late signals of an older peer connection apart.
        let channel = self.request(conn.open_rtc(ids::random_id(9), want)).await?;
        let handle = channel.handle.clone();
        let close_channel = OnDrop(Some(move || handle.close()));
        let paused = media.is_none() && self.st.borrow().starts_paused();
        let spec = PipelineSpec {
            input: plan.input.clone(),
            video: plan.video,
            audio: plan.audio,
            output: PipelineOutput::Rtc,
            paused,
        };
        let pipeline = self.start_pipeline(spec, &plan).await?;
        let id = self.svc.next_number();
        let (told, connected) = oneshot::channel();
        // Signals that came early wait in the channel's stream until now.
        let forward = vec![
            (pipeline.events).forward(&self.mailbox, move |e| Msg::Pipeline(id, e)),
            (channel.events).forward(&self.mailbox, move |e| Msg::Channel(id, e)),
        ];
        self.install(Delivery {
            id,
            media,
            frozen: paused,
            kind: Kind::Rtc {
                plan,
                pipeline: pipeline.handle,
                channel: channel.handle,
            },
            forward,
            rtc_wait: Some(told),
        });
        close_channel.disarm();
        let installed = OnDrop(Some(|| {
            if self.installed(id).is_some() {
                self.release_delivery();
            }
        }));
        let lost = self.lost();
        let waiting = async move { connected.await.unwrap_or(Err(lost)) };
        within(self.svc.timeouts.rtc_connect, waiting, || {
            let text = format!(
                "{name} did not open the direct connection. Check that both devices are on the \
                 same network."
            );
            failure(ErrorCode::Unreachable, text)
        })
        .await?;
        installed.disarm();
        if media.is_some() {
            self.start_player(id);
        }
        Ok(())
    }

    /// Where the desktop asks what to share, the user gets time to answer on top.
    fn start_limit(&self, plan: &LivePlan) -> Duration {
        let asks = matches!(&plan.input, EngineInput::Desktop { source_id, .. }
            if PortalSource::of(source_id).is_some());
        let answer = if asks { ANSWER_LIMIT } else { Duration::ZERO };
        self.svc.timeouts.capture_start + answer
    }

    async fn start_pipeline(
        &self,
        spec: PipelineSpec,
        plan: &LivePlan,
    ) -> Result<farscreen_core::Opened<dyn farscreen_core::Pipeline, farscreen_core::PipelineEvent>>
    {
        within(self.start_limit(plan), self.svc.engine.start(spec), || {
            failure(ErrorCode::Internal, "The capture did not start.")
        })
        .await
        .map_err(|e| start_error(e, plan))
    }

    /// Live sound to an AirPlay speaker.
    async fn open_pcm(
        self: &Rc<Self>,
        conn: &dyn ReceiverConnection,
        plan: LivePlan,
        sample_rate: u32,
        block_frames: u32,
        media: Option<u64>,
    ) -> Result<()> {
        if !conn.features().pcm {
            let text = format!("{} cannot receive live sound.", self.name());
            return Err(failure(ErrorCode::Unsupported, text));
        }
        let link = self
            .request(conn.open_pcm(sample_rate, block_frames))
            .await?;
        let sink = link.sink.clone();
        let close_sink = OnDrop(Some(move || close_later(sink)));
        let paused = media.is_none() && self.st.borrow().starts_paused();
        let spec = PipelineSpec {
            input: plan.input.clone(),
            video: None,
            audio: plan.audio,
            output: PipelineOutput::Pcm(link.sound),
            paused,
        };
        let pipeline = self.start_pipeline(spec, &plan).await?;
        close_sink.disarm();
        let id = self.svc.next_number();
        let forward = vec![(pipeline.events).forward(&self.mailbox, move |e| Msg::Pipeline(id, e))];
        self.install(Delivery {
            id,
            media,
            frozen: paused,
            kind: Kind::Pcm {
                plan,
                pipeline: pipeline.handle,
                sink: link.sink,
            },
            forward,
            rtc_wait: None,
        });
        if media.is_some() {
            self.start_player(id);
        }
        Ok(())
    }

    /// AirPlay screen mirroring: one pipeline for the picture and, if the receiver took it,
    /// the sound.
    async fn open_mirror(
        self: &Rc<Self>,
        conn: &dyn ReceiverConnection,
        plan: LivePlan,
        media: Option<u64>,
    ) -> Result<()> {
        let name = self.name();
        if !conn.features().mirror {
            let text = format!("{name} cannot mirror this screen.");
            return Err(failure(ErrorCode::Unsupported, text));
        }
        let Some(video) = plan.video else {
            return Err(failure(ErrorCode::Internal, "Mirroring needs a picture."));
        };
        let want = MirrorFormat {
            width: video.max_width,
            height: video.max_height,
            fps: video.max_fps,
            max_video_kbps: video.bitrate_kbps,
        };
        let opening = conn.open_mirror(want, plan.audio.is_some());
        let link = within(self.svc.timeouts.prepare, opening, || {
            failure(
                ErrorCode::Unreachable,
                format!("{name} did not start mirroring."),
            )
        })
        .await?;
        let MirrorLink {
            format,
            video: writer,
            sound,
            sink,
            events: wanted,
        } = link;
        let with_sound = sound.is_some();
        let closing = sink.clone();
        let close_sink = OnDrop(Some(move || close_later(closing)));
        let paused = media.is_none() && self.st.borrow().starts_paused();
        let spec = PipelineSpec {
            input: plan.input.clone(),
            video: Some(mirror_video(video, format)),
            audio: plan.audio.filter(|_| with_sound),
            output: PipelineOutput::Mirror {
                video: writer,
                sound,
                key_frame_every: MIRROR_KEY_FRAME,
            },
            paused,
        };
        let pipeline = self.start_pipeline(spec, &plan).await?;
        close_sink.disarm();
        let id = self.svc.next_number();
        let forward = vec![
            (pipeline.events).forward(&self.mailbox, move |e| Msg::Pipeline(id, e)),
            wanted.forward(&self.mailbox, move |e| match e {
                Some(_) => Msg::KeyFrame(id),
                None => Msg::Wake,
            }),
        ];
        self.install(Delivery {
            id,
            media,
            frozen: paused,
            kind: Kind::Mirror {
                plan,
                pipeline: pipeline.handle,
                sink,
                format,
                with_sound,
            },
            forward,
            rtc_wait: None,
        });
        if media.is_some() {
            self.start_player(id);
        }
        Ok(())
    }

    // ---- the queue ------------------------------------------------------------------------------

    /// A re-captured file has to follow changes of quality and the like, too.
    fn settings_changed(&self, receiver: &Receiver) -> bool {
        let (input, key) = {
            let st = self.st.borrow();
            let Some(plan) = st.delivery.as_ref().and_then(|d| d.kind.plan()) else {
                return false;
            };
            let EngineInput::File(input) = &plan.input else {
                return false;
            };
            (input.clone(), plan.key.clone())
        };
        let Some(capabilities) = self.svc.engine.known_capabilities() else {
            return false;
        };
        let plan = self.plan(&PlanSource::File(input), receiver, &capabilities);
        plan.is_ok_and(|plan| plan.key != key)
    }

    async fn deliver_media(self: &Rc<Self>, receiver: &Receiver) -> Result<()> {
        let host = self.host();
        let current = host.as_ref().and_then(|h| h.current_media());
        let conn = self.conn()?;
        let Some(current) = current else {
            let had = {
                let mut st = self.st.borrow_mut();
                st.media = None;
                st.resume_at = None;
                st.delivery.is_some()
            };
            self.release_delivery();
            self.st.borrow_mut().transport = None;
            if had {
                self.request(conn.stop()).await?;
            }
            return Ok(());
        };
        let serial = current.serial;
        let (skip, remember) = {
            let mut st = self.st.borrow_mut();
            if st.resume_at.is_some_and(|(s, _)| s != serial) {
                // It belongs to an earlier item.
                st.resume_at = None;
            }
            let cut_off = st.delivery.as_ref().is_some_and(Delivery::must_load);
            let fresh = st.resume_at.is_none() && !cut_off;
            let shown =
                |m: &MediaProgress| st.delivery.as_ref().is_some_and(|d| d.media == Some(m.id));
            let same = st.media.as_ref().filter(|m| m.serial == serial);
            let skip = same.filter(|_| fresh).map(|m| match m.outcome {
                // Played to its end or stopped at the receiver: a reconnect must not start it
                // again.
                Outcome::Finished | Outcome::Stopped => Some(true),
                Outcome::Running if shown(m) => None,
                _ => Some(false),
            });
            let remember = same.is_some_and(shown) && st.resume_at.is_none();
            (skip, remember)
        };
        match skip {
            Some(Some(true)) => return Ok(()),
            Some(None) if !self.settings_changed(receiver) => return Ok(()),
            _ => {}
        }
        if remember {
            self.remember_position();
        }
        let resume = self.st.borrow_mut().resume_at.take();
        let start = match resume {
            Some((_, at)) => at,
            None => host.as_ref().map_or(0.0, |h| h.media_position()),
        }
        .max(0.0);
        let item = current.item;
        let progress = self.svc.next_number();
        self.st.borrow_mut().media = Some(MediaProgress {
            id: progress,
            serial,
            item: item.clone(),
            status: PlaybackStatus {
                state: PlaybackState::Loading,
                position_sec: start,
                duration_sec: item.duration_sec,
                at: self.svc.now(),
                error: None,
            },
            outcome: Outcome::Running,
            offset_sec: 0.0,
            armed: false,
            loaded_at: None,
        });
        self.changed();
        let driver = self.svc.drivers.get(receiver.family).clone();
        let preparing = self.svc.media.prepare(&item, receiver, driver, start);
        let title = item.title.clone();
        let prepared = within(self.svc.timeouts.prepare, preparing, || {
            let text = format!("\"{title}\" could not be prepared in time.");
            failure(ErrorCode::Internal, text)
        })
        .await?;
        let (request, converted, lease) = match prepared {
            PreparedMedia::Unsupported { reason } => {
                return Err(failure(ErrorCode::Unsupported, reason));
            }
            PreparedMedia::Recapture { input } => {
                // Played here and sent live. The engine seeks by itself.
                return self
                    .deliver_live(receiver, PlanSource::File(input), Some(progress))
                    .await;
            }
            PreparedMedia::Url {
                request,
                converted,
                lease,
            } => (request, converted, lease),
        };
        // Converted streams begin at the start position but count from zero.
        let offset = if converted && !request.seekable {
            start
        } else {
            0.0
        };
        if let Some(m) = self.st.borrow_mut().media.as_mut() {
            m.offset_sec = offset;
        }
        let realtime = (self.st.borrow().delivery.as_ref()).is_some_and(|d| d.kind.is_realtime());
        if realtime {
            self.release_delivery();
        }
        self.request(conn.load(request.clone())).await?;
        let id = self.svc.next_number();
        self.install(Delivery {
            id,
            media: Some(progress),
            frozen: false,
            kind: Kind::Url {
                request,
                _lease: lease,
            },
            forward: Vec::new(),
            rtc_wait: None,
        });
        let now = self.svc.now();
        let mut st = self.st.borrow_mut();
        st.transport = Some(TransportKind::MediaUrl);
        st.latency = None;
        if let Some(m) = st.media.as_mut() {
            m.loaded_at = Some(now);
            if item.kind == MediaKind::Image {
                m.status = PlaybackStatus {
                    state: PlaybackState::Playing,
                    position_sec: 0.0,
                    duration_sec: None,
                    at: now,
                    error: None,
                };
            }
        }
        Ok(())
    }

    /// Starts the engine's player for a re-captured file, once the receiver is attached. The
    /// player waits on its first picture; it goes to the start position, then plays unless the
    /// queue is paused.
    fn start_player(&self, id: u64) {
        let now = self.svc.now();
        let (handles, position) = {
            let mut st = self.st.borrow_mut();
            let st = &mut *st;
            let Some(d) = st.delivery.as_ref().filter(|d| d.id == id) else {
                return;
            };
            let Some(m) = st.media.as_mut().filter(|m| Some(m.id) == d.media) else {
                return;
            };
            m.loaded_at = Some(now);
            let position = (m.status.position_sec - m.offset_sec).max(0.0);
            (KindHandles::of(&d.kind), position)
        };
        handles.player(PlayerAction::Seek(position));
        if !self.media_paused() {
            handles.player(PlayerAction::Play);
        }
    }

    pub(super) fn media_paused(&self) -> bool {
        let queue = self.host().and_then(|h| h.current_media());
        self.st.borrow().paused || queue.is_some_and(|c| c.paused)
    }

    /// Makes what is delivered follow the wanted pause. `changed`: the wish changed, so act even
    /// when nothing seems to be paused.
    pub(super) async fn sync_pause(self: &Rc<Self>, changed: bool) -> Result<()> {
        enum Act {
            Nothing,
            Media,
            Rtc,
            Pipeline,
            /// The delivery that is paused only from now on, if so.
            PauseReceiver(Option<u64>),
            Reload(u64),
            Lease,
        }
        let queue_paused = self
            .host()
            .and_then(|h| h.current_media())
            .is_some_and(|c| c.paused);
        let conn = self.conn().ok();
        let (paused, act, handles) = {
            let mut st = self.st.borrow_mut();
            let own = st.paused;
            let Some(d) = st.delivery.as_mut() else {
                return Ok(());
            };
            let paused = own || (d.media.is_some() && queue_paused);
            if !paused && !changed && !d.frozen {
                return Ok(());
            }
            d.frozen = paused;
            let handles = KindHandles::of(&d.kind);
            let act = if d.media.is_some() {
                Act::Media
            } else {
                match &mut d.kind {
                    Kind::Rtc { .. } => Act::Rtc,
                    Kind::Pcm { .. } | Kind::Mirror { .. } => Act::Pipeline,
                    Kind::Stream {
                        lease,
                        paused_by_receiver,
                        old_picture,
                        ..
                    } => {
                        if paused && (*paused_by_receiver || !lease.sole()) && conn.is_some() {
                            // Others watch the same stream: freeze only this receiver. That stays so when
                            // they leave, as the stream would stand still at a later picture.
                            let first = !std::mem::replace(paused_by_receiver, true);
                            Act::PauseReceiver(first.then_some(d.id))
                        } else if !paused && *paused_by_receiver {
                            // Its buffer is outdated by now, so start over at the live edge.
                            (*paused_by_receiver, *old_picture) = (false, false);
                            Act::Reload(d.id)
                        } else {
                            Act::Lease
                        }
                    }
                    Kind::Url { .. } => Act::Nothing,
                }
            };
            (paused, act, handles)
        };
        match act {
            Act::Nothing => {}
            Act::Media => self.pause_media(paused).await?,
            Act::Rtc => {
                if let Some(pipeline) = handles.pipeline() {
                    pipeline.set_paused(paused);
                }
                if let Some(channel) = &handles.channel {
                    channel.set_paused(paused);
                }
            }
            Act::Pipeline => {
                if let Some(pipeline) = handles.pipeline() {
                    pipeline.set_paused(paused);
                }
            }
            Act::PauseReceiver(first) => {
                if let Some(conn) = conn
                    && let Err(error) = self.request(conn.pause()).await
                {
                    if let Some(id) = first {
                        self.goes_on(id, &error);
                    }
                    return Err(error);
                }
            }
            Act::Reload(id) => {
                if let Some(receiver) = self.receiver() {
                    self.load_stream(&receiver, id).await?;
                }
            }
            Act::Lease => {
                let st = self.st.borrow();
                if let Some(Kind::Stream { lease, .. }) = st.delivery.as_ref().map(|d| &d.kind) {
                    lease.set_paused(paused);
                }
            }
        }
        Ok(())
    }

    /// The receiver did not pause, so it still plays the live stream: nothing may treat it as paused, or it
    /// would be left without a stream at the next change of the format.
    fn goes_on(&self, id: u64, error: &FarscreenError) {
        let mut st = self.st.borrow_mut();
        let Some(d) = st.delivery.as_mut().filter(|d| d.id == id) else {
            return;
        };
        let Kind::Stream {
            paused_by_receiver, ..
        } = &mut d.kind
        else {
            return;
        };
        *paused_by_receiver = false;
        d.frozen = false;
        let must_load = d.must_load();
        // Where the connection is gone, it comes back as the user wanted it.
        if error.code != ErrorCode::Closed {
            (st.paused, st.unpause) = (false, false);
        }
        drop(st);
        self.show_if_running();
        if must_load {
            self.apply();
        }
    }

    async fn pause_media(self: &Rc<Self>, paused: bool) -> Result<()> {
        let (handles, url, image) = {
            let st = self.st.borrow();
            let (Some(d), Some(m)) = (&st.delivery, &st.media) else {
                return Ok(());
            };
            if d.media != Some(m.id) || m.outcome != Outcome::Running {
                return Ok(());
            }
            let url = matches!(d.kind, Kind::Url { .. });
            (
                KindHandles::of(&d.kind),
                url,
                m.item.kind == MediaKind::Image,
            )
        };
        if url {
            let Ok(conn) = self.conn() else { return Ok(()) };
            if image {
                return Ok(());
            }
            let task = if paused { conn.pause() } else { conn.play() };
            self.request(task).await?;
        } else {
            handles.player(if paused {
                PlayerAction::Pause
            } else {
                PlayerAction::Play
            });
        }
        // Shown at once; the receiver's next report confirms or corrects it.
        let now = self.svc.now();
        if let Some(m) = self.st.borrow_mut().media.as_mut() {
            m.status.position_sec = current_position(&m.status, now);
            m.status.state = if paused {
                PlaybackState::Paused
            } else {
                PlaybackState::Playing
            };
            m.status.at = now;
        }
        self.changed();
        Ok(())
    }

    /// Whether the session plays the queue.
    pub fn plays_queue(&self) -> bool {
        self.desired() == SourceSpec::Media
    }
}

/// Closes a sink that nobody waits for.
fn close_later(sink: Rc<dyn farscreen_core::MediaSink>) {
    spawn_logged("closing a stream to a receiver", async move {
        sink.close().await;
        Ok(())
    });
}
