//! How a file gets to a receiver: as it is, converted by ffmpeg while it plays, or played here and
//! sent live. Also finding ffmpeg for the library and the H.264 encoders it can use.

#[cfg(test)]
mod tests;

use crate::convert::hls::{
    HLS_MIME, HlsConversion, HlsOptions, Segments, clean_stale_conversions, convert_root,
    process_alive,
};
use crate::convert::{
    AudioPlan, ConvertPlan, ConvertedStream, StreamOptions, ffmpeg_args, options_reply,
    plan_conversion, set, text_reply,
};
use crate::formats::{ProbeInfo, SubtitleStream, VideoStream, by_extension, extension_of};
use crate::library::{Decodable, DecodeProbe, Decoded, Entry, Ffprobe};
use crate::source::{ByteSource, FileSource};
use crate::subtitles::{MAX_SUBTITLE_BYTES, Sidecar, shift_vtt, to_vtt};
use crate::tools::{
    Detected, QUIET, SOFTWARE, Spawner, Toolbox, detect, input_args, last_lines, probe_encoders,
    run, strings,
};
use bytes::Bytes;
use farscreen_core::{
    Body, ConvertContainer, DlnaFeatures, FileInput, HttpHandler, HttpReply, HttpRequest,
    HttpService, Lease, LoadRequest, LoadSubtitle, MediaSupport, PreparedMedia, PublishOptions,
    ReceiverDriver, Result, Store, Want, blocking, ids, spawn_logged,
};
use farscreen_model::{MediaItem, MediaKind, Receiver, ReceiverFamily, ToolsInfo};
use futures_util::FutureExt;
use futures_util::future::{LocalBoxFuture, Shared};
use http::header::{HeaderName, HeaderValue};
use http::{HeaderMap, Method, StatusCode};
use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// Offered with every reason that ffmpeg would fix.
#[cfg(windows)]
pub(crate) const FFMPEG_HINT: &str = "Install ffmpeg (for example with \"winget install --id Gyan.FFmpeg -e\") so Farscreen can convert it while it plays.";
/// Offered with every reason that ffmpeg would fix.
#[cfg(target_os = "linux")]
pub(crate) const FFMPEG_HINT: &str = "Install ffmpeg with the package manager of this computer so Farscreen can convert it while it plays.";
const SETTING_HINT: &str = "Turn on \"Convert files a device cannot play\" in Settings so Farscreen can convert it with ffmpeg.";
const NO_ENCODER: &str = "The ffmpeg on this computer cannot encode H.264 video.";
/// Longest a delivery waits for the one-time encoder probe.
const ENCODER_WAIT: Duration = Duration::from_secs(12);
const FIRST_BYTE: Duration = Duration::from_secs(30);
const SUB_EXTRACT_LIMIT: Duration = Duration::from_secs(120);
const MAX_EXTRACTED_SUB: usize = 20 * 1024 * 1024;
const MAX_ART_BYTES: u64 = 4 * 1024 * 1024;

type Probe<T> = Shared<LocalBoxFuture<'static, T>>;
/// What one delivery holds; dropping it withdraws URLs and ends conversions.
type Held = RefCell<Option<Vec<Box<dyn Any>>>>;
type Bundle = Rc<Held>;

/// Package 15's part of a library: tools, encoders and the deliveries that are out.
pub(crate) struct Delivery {
    toolbox: Toolbox,
    detected: RefCell<Detected>,
    detecting: RefCell<Option<Probe<ToolsInfo>>>,
    encoders: RefCell<Option<Probe<Vec<&'static str>>>>,
    broken: Rc<RefCell<HashSet<&'static str>>>,
    prepared: RefCell<Vec<Weak<Held>>>,
    cleaned: Cell<bool>,
    closed: Cell<bool>,
    /// How long a converted stream may take for its first bytes.
    pub(crate) first_byte: Cell<Duration>,
    /// Where conversions for receivers that need ranges write their files.
    pub(crate) convert_root: RefCell<PathBuf>,
}

/// What `prepare` needs from the library, gathered in its seam.
pub(crate) struct Ask {
    pub http: Rc<dyn HttpService>,
    pub store: Rc<dyn Store>,
    pub decode_probe: DecodeProbe,
    pub entry: Option<Entry>,
    /// The subtitle track the user picked.
    pub subtitle: Option<String>,
    pub tools: ToolsInfo,
}

impl Delivery {
    /// A library's part; it looks for nothing yet.
    pub(crate) fn new() -> Rc<Self> {
        Rc::new(Self {
            toolbox: Toolbox::for_library(),
            detected: RefCell::new(Detected::default()),
            detecting: RefCell::new(None),
            encoders: RefCell::new(None),
            broken: Rc::default(),
            prepared: RefCell::new(Vec::new()),
            cleaned: Cell::new(false),
            closed: Cell::new(false),
            first_byte: Cell::new(FIRST_BYTE),
            convert_root: RefCell::new(convert_root()),
        })
    }

    /// Ends every delivery that is out and refuses new work.
    pub(crate) fn close(&self) {
        self.closed.set(true);
        for bundle in self.prepared.take() {
            if let Some(bundle) = bundle.upgrade() {
                bundle.borrow_mut().take();
            }
        }
    }

    /// Deliveries not yet released (tests, diagnostics).
    #[cfg(test)]
    pub(crate) fn active(&self) -> usize {
        let prepared = self.prepared.borrow();
        prepared
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|b| b.borrow().is_some())
            .count()
    }

    /// Looks for ffmpeg; calls that come meanwhile share the search. `apply` hands the result to
    /// the library, `after` runs once it is applied.
    pub(crate) fn refresh(
        self: &Rc<Self>,
        current: ToolsInfo,
        apply: Rc<dyn Fn(ToolsInfo, Option<Ffprobe>)>,
        after: Rc<dyn Fn()>,
    ) -> LocalBoxFuture<'static, ToolsInfo> {
        if self.closed.get() {
            return Box::pin(std::future::ready(current));
        }
        let existing = self.detecting.borrow().clone();
        if let Some(detecting) = existing {
            return Box::pin(detecting);
        }
        let me = self.clone();
        let search: Probe<ToolsInfo> = async move {
            me.clean_stale_once();
            let candidates = (me.toolbox.candidates)().await;
            let found = detect(&me.toolbox.spawner, candidates).await;
            let tools = if me.closed.get() {
                current
            } else {
                me.found(&current, found, &apply)
            };
            after();
            me.detecting.borrow_mut().take();
            tools
        }
        .boxed_local()
        .shared();
        *self.detecting.borrow_mut() = Some(search.clone());
        Box::pin(search)
    }

    fn found(
        self: &Rc<Self>,
        before: &ToolsInfo,
        found: Detected,
        apply: &Rc<dyn Fn(ToolsInfo, Option<Ffprobe>)>,
    ) -> ToolsInfo {
        let text = |p: &Option<PathBuf>| p.as_ref().and_then(|p| p.to_str()).map(str::to_owned);
        let tools = ToolsInfo {
            ffmpeg_path: text(&found.ffmpeg),
            ffmpeg_version: found.version.clone(),
            ffprobe_path: text(&found.ffprobe),
        };
        if before.ffmpeg_path != tools.ffmpeg_path {
            self.encoders.borrow_mut().take();
            self.broken.borrow_mut().clear();
            match &tools.ffmpeg_version {
                Some(version) if tools.ffmpeg_path.is_some() => {
                    tracing::info!("ffmpeg {version} found");
                }
                _ if before.ffmpeg_path.is_some() => {
                    tracing::info!("ffmpeg is no longer available")
                }
                _ => {}
            }
        }
        let ffprobe = found.ffprobe.clone().map(|file| -> Ffprobe {
            let spawner = self.toolbox.spawner.clone();
            Rc::new(move |path: PathBuf| {
                let (spawner, file) = (spawner.clone(), file.clone());
                Box::pin(async move { crate::tools::ffprobe(&spawner, &file, &path).await })
            })
        });
        let has_ffmpeg = found.ffmpeg.is_some();
        *self.detected.borrow_mut() = found;
        apply(tools.clone(), ffprobe);
        if has_ffmpeg {
            // Probed in the background now, so the first conversion does not wait for it.
            let probe = self.encoder_probe();
            spawn_logged("probing H.264 encoders", probe.map(|_| Ok(())));
        }
        tools
    }

    /// Conversion folders of an earlier run that ended without cleaning up.
    fn clean_stale_once(&self) {
        if self.cleaned.replace(true) {
            return;
        }
        let root = self.convert_root.borrow().clone();
        spawn_logged("removing leftover conversions", async move {
            let removed = blocking(move || Ok(clean_stale_conversions(&root, &process_alive)));
            let removed = removed.await?;
            if removed > 0 {
                tracing::info!("removed {removed} leftover conversion folder(s)");
            }
            Ok(())
        });
    }

    /// The encoders that work here, best first, probed once per ffmpeg.
    fn encoder_probe(&self) -> Probe<Vec<&'static str>> {
        let mut slot = self.encoders.borrow_mut();
        if let Some(probe) = &*slot {
            return probe.clone();
        }
        let detected = self.detected.borrow();
        let (spawner, ffmpeg) = (self.toolbox.spawner.clone(), detected.ffmpeg.clone());
        let listed = detected.encoders.clone();
        let probe = async move {
            let Some(ffmpeg) = ffmpeg else {
                return Vec::new();
            };
            let list = probe_encoders(&spawner, &ffmpeg, &listed).await;
            match list.first() {
                Some(first) => tracing::info!("video encoder: {first}"),
                None => tracing::info!("ffmpeg has no working H.264 encoder"),
            }
            list
        }
        .boxed_local()
        .shared();
        *slot = Some(probe.clone());
        probe
    }

    /// Encoders without waiting longer than a receiver would: software while the probe is busy.
    async fn encoders_soon(&self) -> Vec<&'static str> {
        let probe = self.encoder_probe();
        let list = match tokio::time::timeout(ENCODER_WAIT, probe).await {
            Ok(list) => list,
            Err(_) if self.detected.borrow().encoders.contains(SOFTWARE) => vec![SOFTWARE],
            Err(_) => Vec::new(),
        };
        let broken = self.broken.borrow();
        list.into_iter().filter(|e| !broken.contains(e)).collect()
    }

    /// Why ffmpeg cannot help now; `None` when it can.
    async fn converter_problem(&self, ask: &Ask, encode_video: bool) -> Option<&'static str> {
        if ask.tools.ffmpeg_path.is_none() {
            return Some(FFMPEG_HINT);
        }
        if !ask.store.settings().convert_unsupported_media {
            return Some(SETTING_HINT);
        }
        if encode_video && self.encoders_soon().await.is_empty() {
            return Some(NO_ENCODER);
        }
        None
    }

    /// Why ffmpeg cannot decode what Farscreen plays itself; `None` when it can. Where Windows decodes,
    /// ffmpeg is one more converter, and the setting switches it off too.
    #[cfg(windows)]
    async fn decoder_problem(&self, ask: &Ask) -> Option<&'static str> {
        self.converter_problem(ask, false).await
    }

    /// Why ffmpeg cannot decode what Farscreen plays itself; `None` when it can. It is the only decoder
    /// here, and the setting is about converting for devices.
    #[cfg(target_os = "linux")]
    #[expect(clippy::unused_async, reason = "Windows waits here")]
    async fn decoder_problem(&self, ask: &Ask) -> Option<&'static str> {
        ask.tools.ffmpeg_path.is_none().then_some(FFMPEG_HINT)
    }

    /// Keeps what a delivery holds; the lease releases it, and so does closing the library.
    fn lease(&self, held: Vec<Box<dyn Any>>) -> Lease {
        let bundle: Bundle = Rc::new(RefCell::new(Some(held)));
        let mut prepared = self.prepared.borrow_mut();
        prepared.retain(|b| b.strong_count() > 0);
        prepared.push(Rc::downgrade(&bundle));
        Lease::new(move || drop(bundle.borrow_mut().take()))
    }

    fn spawner(&self) -> Spawner {
        self.toolbox.spawner.clone()
    }

    /// Waits for a search for ffmpeg that is under way.
    async fn detected(&self) {
        let detecting = self.detecting.borrow().clone();
        if let Some(detecting) = detecting {
            detecting.await;
        }
    }
}

// ---- deciding --------------------------------------------------------------------------------------

/// Decides how `item` reaches `receiver` and makes what is needed.
pub(crate) async fn prepare(
    delivery: Rc<Delivery>,
    mut ask: Ask,
    item: MediaItem,
    receiver: Receiver,
    driver: Rc<dyn ReceiverDriver>,
    start_sec: f64,
) -> Result<PreparedMedia> {
    let closing = || PreparedMedia::Unsupported {
        reason: "Farscreen is closing.".into(),
    };
    if delivery.closed.get() {
        return Ok(closing());
    }
    if delivery.detecting.borrow().is_some() {
        delivery.detected().await;
        ask.tools = delivery.current_tools();
    }
    let start = if start_sec.is_finite() && start_sec > 0.0 {
        start_sec
    } else {
        0.0
    };
    let info = ask
        .entry
        .as_ref()
        .map_or_else(|| info_from_item(&item), |e| e.info.clone());
    let path = PathBuf::from(&item.path);
    let exists = {
        let path = path.clone();
        blocking(move || Ok(std::fs::metadata(&path).is_ok_and(|m| m.is_file())))
    };
    if !exists.await.unwrap_or(false) {
        let reason = format!(
            "\"{}\" is no longer available on this computer.",
            item.title
        );
        return Ok(PreparedMedia::Unsupported { reason });
    }
    if delivery.closed.get() {
        return Ok(closing());
    }
    let image = item.kind == MediaKind::Image;
    let job = Job {
        delivery: &delivery,
        ask: &ask,
        item: &item,
        receiver: &receiver,
        host: receiver.host.parse().ok(),
        path: &path,
        info: &info,
    };
    match driver.media_support(&receiver, &item) {
        MediaSupport::Unsupported { reason } => Ok(PreparedMedia::Unsupported { reason }),
        MediaSupport::Direct { mime } => job.direct(&mime, start).await,
        // Real-time sinks (AirPlay speakers) never load a URL: the file plays here, sent live.
        MediaSupport::Live { reason } if image => Ok(PreparedMedia::Unsupported { reason }),
        MediaSupport::Live { reason } => job.recapture(&*driver, &reason, start).await,
        MediaSupport::Convert { reason, .. } if image => Ok(PreparedMedia::Unsupported { reason }),
        MediaSupport::Convert { reason, target } => {
            if ask.tools.ffmpeg_path.is_some() && ask.store.settings().convert_unsupported_media {
                let surround = ask.store.settings().surround_passthrough;
                let plan = plan_conversion(&info, target, surround);
                let encoders = if plan.encode_video {
                    delivery.encoders_soon().await
                } else {
                    Vec::new()
                };
                if !plan.encode_video || !encoders.is_empty() {
                    return job.converted(plan, encoders, start).await;
                }
            }
            job.recapture(&*driver, &reason, start).await
        }
    }
}

impl Delivery {
    fn current_tools(&self) -> ToolsInfo {
        let detected = self.detected.borrow();
        let text = |p: &Option<PathBuf>| p.as_ref().and_then(|p| p.to_str()).map(str::to_owned);
        ToolsInfo {
            ffmpeg_path: text(&detected.ffmpeg),
            ffmpeg_version: detected.version.clone(),
            ffprobe_path: text(&detected.ffprobe),
        }
    }
}

/// One `prepare` call.
struct Job<'a> {
    delivery: &'a Rc<Delivery>,
    ask: &'a Ask,
    item: &'a MediaItem,
    receiver: &'a Receiver,
    host: Option<IpAddr>,
    path: &'a Path,
    info: &'a ProbeInfo,
}

impl Job<'_> {
    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.ask.http.base_url_for(self.host))
    }

    async fn direct(&self, mime: &str, start: f64) -> Result<PreparedMedia> {
        let mut held: Vec<Box<dyn Any>> = Vec::new();
        let image = self.item.kind == MediaKind::Image;
        let subs = self.subtitles(0.0, &mut held).await;
        let mut headers = HeaderMap::new();
        if self.receiver.family == ReceiverFamily::Dlna {
            let features = DlnaFeatures {
                seekable: true,
                image,
                ..DlnaFeatures::default()
            };
            set_any(&mut headers, "contentfeatures.dlna.org", &features.header());
            let mode = if image { "Interactive" } else { "Streaming" };
            set_any(&mut headers, "transfermode.dlna.org", mode);
            if let Some(active) = subs.1.and_then(|i| subs.0.get(i)) {
                set_any(&mut headers, "captioninfo.sec", &active.url);
            }
        }
        let options = PublishOptions {
            mime: mime.into(),
            name: Some(self.item.name.clone()),
            headers,
        };
        let file = self.ask.http.publish_file(self.path, options);
        let url = self.url(&file.path);
        held.push(Box::new(file));
        let art_url = if image {
            None
        } else {
            self.art(&mut held).await
        };
        let item = self.item;
        let request = LoadRequest {
            url,
            mime: mime.into(),
            kind: item.kind,
            live: false,
            title: item.title.clone(),
            duration_sec: item.duration_sec.filter(|d| *d > 0.0),
            start_sec: (!image).then_some(start),
            size_bytes: Some(item.size_bytes),
            seekable: true,
            active_subtitle: subs.1,
            subtitles: subs.0,
            art_url,
            width: item.width.filter(|_| item.height.is_some()),
            height: item.height.filter(|_| item.width.is_some()),
        };
        let lease = self.delivery.lease(held);
        Ok(PreparedMedia::Url {
            request,
            converted: false,
            lease,
        })
    }

    async fn converted(
        &self,
        plan: ConvertPlan,
        encoders: Vec<&'static str>,
        start: f64,
    ) -> Result<PreparedMedia> {
        let Some(ffmpeg) = self.ask.tools.ffmpeg_path.as_ref().map(PathBuf::from) else {
            let reason = FFMPEG_HINT.to_owned();
            return Ok(PreparedMedia::Unsupported { reason });
        };
        let delivery = self.delivery;
        let mut held: Vec<Box<dyn Any>> = Vec::new();
        let mut headers = HeaderMap::new();
        if self.receiver.family == ReceiverFamily::Dlna {
            let features = DlnaFeatures {
                converted: true,
                ..DlnaFeatures::default()
            };
            set_any(&mut headers, "contentfeatures.dlna.org", &features.header());
            set_any(&mut headers, "transfermode.dlna.org", "Streaming");
        }
        let prefix = format!("/media/{}/", ids::random_id(18));
        let ext = match plan.target.container {
            ConvertContainer::Mp3 => "mp3",
            ConvertContainer::MpegTs => "ts",
            ConvertContainer::Mp4 => "mp4",
        };
        let broken = delivery.broken.clone();
        let encoder_list: Rc<dyn Fn() -> Vec<Option<&'static str>>> = {
            let (broken, encode) = (broken.clone(), plan.encode_video);
            Rc::new(move || {
                if !encode {
                    return vec![None];
                }
                let broken = broken.borrow();
                encoders
                    .iter()
                    .filter(|e| !broken.contains(*e))
                    .map(|e| Some(*e))
                    .collect()
            })
        };
        let encoder_failed: Rc<dyn Fn(&'static str)> = Rc::new(move |e| {
            broken.borrow_mut().insert(e);
        });
        let (path, info, args_plan) = (self.path.to_owned(), self.info.clone(), plan.clone());
        let (url, mime) = if plan.target.needs_ranges {
            // Receivers that read with ranges get HLS written to files (convert/hls.rs).
            let args = move |encoder: Option<&'static str>, output: Vec<String>| {
                ffmpeg_args(&path, &info, &args_plan, start, encoder, Some(output))
            };
            let segments = if plan.target.container == ConvertContainer::MpegTs {
                Segments::MpegTs
            } else {
                Segments::Fmp4
            };
            let options = HlsOptions {
                spawner: delivery.spawner(),
                ffmpeg,
                args: Rc::new(args),
                encoders: encoder_list,
                encoder_failed,
                segments,
                first_segment: delivery.first_byte.get(),
                http: self.ask.http.clone(),
                headers,
                host: self.host,
                root: delivery.convert_root.borrow().clone(),
            };
            let hls = match HlsConversion::new(&prefix, options) {
                Ok(hls) => hls,
                Err(e) => {
                    tracing::warn!("no folder for the conversion: {e}");
                    let reason = "The conversion could not start.".to_owned();
                    return Ok(PreparedMedia::Unsupported { reason });
                }
            };
            held.push(Box::new(hls));
            (
                self.url(&format!("{prefix}index.m3u8")),
                HLS_MIME.to_owned(),
            )
        } else {
            let args = move |encoder: Option<&'static str>| {
                ffmpeg_args(&path, &info, &args_plan, start, encoder, None)
            };
            let options = StreamOptions {
                spawner: delivery.spawner(),
                ffmpeg,
                args: Rc::new(args),
                encoders: encoder_list,
                encoder_failed,
                mime: plan.mime.into(),
                headers,
                first_byte: delivery.first_byte.get(),
            };
            held.push(Box::new(ConvertedStream::new(
                &*self.ask.http,
                &prefix,
                options,
            )));
            (
                self.url(&format!("{prefix}stream.{ext}")),
                plan.mime.to_owned(),
            )
        };
        let video = self.item.kind == MediaKind::Video && plan.has_video;
        let subs = if video {
            self.subtitles(start, &mut held).await
        } else {
            (Vec::new(), None)
        };
        let art_url = self.art(&mut held).await;
        let item = self.item;
        let remaining = item.duration_sec.map(|d| (d - start).max(0.0));
        let scaled = plan.encode_video
            && plan.max_height > 0
            && item.height.is_some_and(|h| h > plan.max_height);
        let size = item
            .width
            .zip(item.height)
            .filter(|_| plan.has_video && !scaled);
        let request = LoadRequest {
            url,
            mime,
            kind: if plan.has_video {
                MediaKind::Video
            } else {
                MediaKind::Audio
            },
            live: false,
            title: item.title.clone(),
            duration_sec: remaining.filter(|d| *d > 0.0),
            start_sec: None,
            size_bytes: None,
            seekable: false,
            active_subtitle: subs.1,
            subtitles: subs.0,
            art_url,
            width: size.map(|s| s.0),
            height: size.map(|s| s.1),
        };
        let video_note = match (plan.encode_video, plan.has_video) {
            (true, _) => "encoded",
            (false, true) => "copied",
            (false, false) => "none",
        };
        let audio_note = match plan.audio {
            AudioPlan::Copy => "copy",
            AudioPlan::Encode => "encode",
            AudioPlan::None => "none",
        };
        tracing::info!(
            "converting \"{}\" for {} ({ext}, video {video_note}, audio {audio_note})",
            item.name,
            self.receiver.name
        );
        let lease = delivery.lease(held);
        Ok(PreparedMedia::Url {
            request,
            converted: true,
            lease,
        })
    }

    /// The engine plays the file here and sends it live. Windows decodes what it can; ffmpeg
    /// decodes the rest when it is there.
    async fn recapture(
        &self,
        driver: &dyn ReceiverDriver,
        reason: &str,
        start: f64,
    ) -> Result<PreparedMedia> {
        let info = self.info;
        let want = Want {
            video: info.kind == MediaKind::Video && info.video.is_some(),
            audio: !info.audio.is_empty(),
        };
        let with = |problem: &str| PreparedMedia::Unsupported {
            reason: format!("{reason} {problem}"),
        };
        if driver.live_formats(self.receiver, want).is_empty() {
            let problem = self.delivery.converter_problem(self.ask, false).await;
            return Ok(problem.map_or_else(|| unsupported(reason), with));
        }
        let decoded = {
            let (probe, path) = (self.ask.decode_probe.clone(), self.path.to_owned());
            blocking(move || Ok(probe(&path))).await.ok().flatten()
        };
        let playable = windows_can_play(decoded, info);
        let has_video = info.kind == MediaKind::Video
            && (info.video.is_some() || decoded.is_some_and(|d| d.picture == Decodable::Ready));
        let mut input = FileInput {
            path: self.path.to_owned(),
            ffmpeg: None,
            has_video,
            start_sec: start,
        };
        if playable {
            tracing::info!(
                "\"{}\" is played by Farscreen and sent live to {}",
                self.item.name,
                self.receiver.name
            );
            return Ok(PreparedMedia::Recapture { input });
        }
        if let Some(problem) = self.delivery.decoder_problem(self.ask).await {
            return Ok(with(problem));
        }
        input.ffmpeg = self.ask.tools.ffmpeg_path.as_ref().map(PathBuf::from);
        tracing::info!(
            "\"{}\" is decoded by ffmpeg, played by Farscreen and sent live to {}",
            self.item.name,
            self.receiver.name
        );
        Ok(PreparedMedia::Recapture { input })
    }

    /// Publishes every subtitle track as WebVTT, shifted by `offset` for converted streams, when
    /// the receiver shows them. Otherwise tracks would be published for nothing.
    async fn subtitles(
        &self,
        offset: f64,
        held: &mut Vec<Box<dyn Any>>,
    ) -> (Vec<LoadSubtitle>, Option<usize>) {
        let mut list = Vec::new();
        let mut active = None;
        let item = self.item;
        let shows = self.receiver.capabilities.subtitles == Some(true);
        let Some(entry) = self.ask.entry.as_ref().filter(|_| shows) else {
            return (list, None);
        };
        if item.kind != MediaKind::Video {
            return (list, None);
        }
        let embedded = entry.info.text_subtitles();
        for track in &item.subtitles {
            let Some(kind) = track.id.get(item.id.len() + 1..) else {
                continue;
            };
            let Some(n) = kind.get(1..).and_then(|n| n.parse::<usize>().ok()) else {
                continue;
            };
            let url = if kind.starts_with('s') {
                let Some(sidecar) = entry.sidecars.get(n).cloned() else {
                    continue;
                };
                let vtt = blocking(move || Ok(read_sidecar(&sidecar, offset))).await;
                let Ok(Some(vtt)) = vtt else {
                    tracing::warn!("a subtitle file could not be read");
                    continue;
                };
                let options = PublishOptions {
                    mime: "text/vtt".into(),
                    name: Some("subtitles.vtt".into()),
                    headers: HeaderMap::new(),
                };
                let file = self.ask.http.publish_bytes(Bytes::from(vtt), options);
                let url = self.url(&file.path);
                held.push(Box::new(file));
                url
            } else if kind.starts_with('e')
                && let Some(ffmpeg) = &self.ask.tools.ffmpeg_path
                && let Some(stream) = embedded.get(n)
            {
                let route = format!("/sub/{}.vtt", ids::random_id(18));
                let extract = Extraction {
                    spawner: self.delivery.spawner(),
                    ffmpeg: PathBuf::from(ffmpeg),
                    path: self.path.to_owned(),
                    stream: (*stream).clone(),
                    offset,
                };
                held.push(Box::new(embedded_route(&*self.ask.http, &route, extract)));
                self.url(&route)
            } else {
                continue;
            };
            if self.ask.subtitle.as_deref() == Some(track.id.as_str()) {
                active = Some(list.len());
            }
            list.push(LoadSubtitle {
                url,
                label: track.label.clone(),
                language: track.language.clone(),
            });
        }
        (list, active)
    }

    /// Cover art inside the file, or a picture next to it.
    async fn art(&self, held: &mut Vec<Box<dyn Any>>) -> Option<String> {
        let entry = self.ask.entry.as_ref()?;
        if let Some(cover) = entry.info.cover.clone()
            && cover.length > 0
            && cover.length <= MAX_ART_BYTES
        {
            let path = self.path.to_owned();
            let read = blocking(move || {
                let data = FileSource::open(&path)
                    .and_then(|src| src.read(cover.offset, cover.length))
                    .ok();
                Ok(data.filter(|d| d.len() as u64 == cover.length))
            });
            if let Ok(Some(data)) = read.await {
                let name = if cover.mime == "image/png" {
                    "cover.png"
                } else {
                    "cover.jpg"
                };
                let options = PublishOptions {
                    mime: cover.mime.into(),
                    name: Some(name.into()),
                    headers: HeaderMap::new(),
                };
                let file = self.ask.http.publish_bytes(Bytes::from(data), options);
                let url = self.url(&file.path);
                held.push(Box::new(file));
                return Some(url);
            }
        }
        let art = entry.art.as_ref()?;
        let ext = extension_of(&art.to_string_lossy());
        let mime = if ext == "png" {
            "image/png"
        } else {
            "image/jpeg"
        };
        let options = PublishOptions {
            mime: mime.into(),
            name: None,
            headers: HeaderMap::new(),
        };
        let file = self.ask.http.publish_file(art, options);
        let url = self.url(&file.path);
        held.push(Box::new(file));
        Some(url)
    }
}

fn unsupported(reason: &str) -> PreparedMedia {
    PreparedMedia::Unsupported {
        reason: reason.to_owned(),
    }
}

/// Sets a header whose name is lower case and known to be valid.
fn set_any(headers: &mut HeaderMap, name: &'static str, value: &str) {
    if let Ok(value) = HeaderValue::from_str(value) {
        headers.insert(HeaderName::from_static(name), value);
    }
}

/// Whether Windows decodes every track that matters. On Linux codec decodes no files, so the answer
/// is always no and ffmpeg does it. Media Foundation does not list tracks it
/// does not know (FFV1 in MKV), so our own parse says which tracks there are (section 5.3).
pub(crate) fn windows_can_play(decoded: Option<Decoded>, info: &ProbeInfo) -> bool {
    let Some(decoded) = decoded else {
        return false;
    };
    let unknown = info.video.is_none() && info.audio.is_empty();
    let needs_picture = info.kind == MediaKind::Video;
    let needs_sound = !info.audio.is_empty() || (unknown && info.kind == MediaKind::Audio);
    let picture = !needs_picture || decoded.picture == Decodable::Ready;
    let sound = !needs_sound || decoded.sound == Decodable::Ready;
    let any = decoded.picture == Decodable::Ready || decoded.sound == Decodable::Ready;
    picture && sound && any
}

/// Probe info for an item that left the queue while a receiver still wants it.
fn info_from_item(item: &MediaItem) -> ProbeInfo {
    let by_ext = by_extension(&extension_of(&item.path));
    let container = by_ext.map_or(crate::formats::Container::Mp4, |e| e.container);
    let mut info = ProbeInfo::empty(container, item.kind, item.mime.clone());
    info.duration_sec = item.duration_sec;
    if item.kind == MediaKind::Video {
        info.video = Some(VideoStream {
            codec: item.video_codec.clone(),
            width: item.width,
            height: item.height,
            ..VideoStream::default()
        });
    }
    if let Some(codec) = &item.audio_codec {
        info.audio.push(crate::formats::AudioStream {
            codec: Some(codec.clone()),
            channels: item.audio_channels,
            ..Default::default()
        });
    }
    info
}

/// A subtitle file as WebVTT; `None` when it is not a usable file.
fn read_sidecar(sidecar: &Sidecar, offset: f64) -> Option<String> {
    let meta = std::fs::metadata(&sidecar.path).ok()?;
    if !meta.is_file() || meta.len() > MAX_SUBTITLE_BYTES {
        return None;
    }
    let data = FileSource::open(&sidecar.path)
        .and_then(|src| src.read(0, meta.len()))
        .ok()?;
    Some(to_vtt(&data, sidecar.format, offset))
}

/// An embedded subtitle track, extracted by ffmpeg the first time a receiver asks.
struct Extraction {
    spawner: Spawner,
    ffmpeg: PathBuf,
    path: PathBuf,
    stream: SubtitleStream,
    offset: f64,
}

impl Extraction {
    /// The track as WebVTT; an empty one when it fails or `stop` comes first. Ending early drops
    /// the run, which kills ffmpeg.
    async fn run(self, stop: CancellationToken) -> String {
        tokio::select! {
            text = self.extract() => text,
            () = stop.cancelled() => "WEBVTT\n".into(),
        }
    }

    async fn extract(self) -> String {
        // Extracted at the file's own times and shifted here: an input -ss lands on a key frame,
        // and ffmpeg then moves the cues to start at the first one, not by the offset (measured).
        let mut args = strings(QUIET);
        let Ok(input) = input_args(&self.path) else {
            return "WEBVTT\n".into();
        };
        args.extend(input);
        args.push("-map".into());
        args.push(match self.stream.index {
            Some(i) => format!("0:{i}"),
            None => "0:s:0".into(),
        });
        args.extend(strings(["-c:s", "webvtt", "-f", "webvtt", "pipe:1"]));
        let r = run(
            &self.spawner,
            &self.ffmpeg,
            &args,
            SUB_EXTRACT_LIMIT,
            MAX_EXTRACTED_SUB,
        )
        .await;
        let out = String::from_utf8_lossy(&r.stdout);
        if r.code != Some(0) || !out.starts_with("WEBVTT") {
            let why = if r.timed_out {
                "timed out".to_owned()
            } else if r.failed {
                "ffmpeg could not run".to_owned()
            } else {
                last_lines(r.stderr.as_bytes(), 1)
            };
            tracing::warn!("embedded subtitles could not be extracted: {why}");
            return "WEBVTT\n".into();
        }
        shift_vtt(&out, self.offset)
    }
}

/// Serves an embedded track at `route`. Dropping the lease withdraws it and ends an extraction,
/// also one a request is still waiting for.
fn embedded_route(http: &dyn HttpService, route: &str, extract: Extraction) -> Lease {
    let stop = CancellationToken::new();
    let text: Probe<String> = extract.run(stop.clone()).boxed_local().shared();
    let handler: HttpHandler = Rc::new(move |request: HttpRequest| {
        let text = text.clone();
        Box::pin(async move {
            if request.method == Method::OPTIONS {
                return Ok(options_reply());
            }
            if request.method != Method::GET && request.method != Method::HEAD {
                return Ok(text_reply(
                    StatusCode::METHOD_NOT_ALLOWED,
                    "Method not allowed",
                ));
            }
            let body = text.await;
            let body = if request.method == Method::HEAD {
                Body::Empty
            } else {
                Body::Full(Bytes::from(body))
            };
            let mut reply = HttpReply::new(StatusCode::OK, body);
            set(
                &mut reply.headers,
                "content-type",
                "text/vtt; charset=utf-8",
            );
            set(&mut reply.headers, "cache-control", "no-store");
            set(&mut reply.headers, "access-control-allow-origin", "*");
            Ok(reply)
        })
    });
    http.route(route, handler)
        .and(Lease::new(move || stop.cancel()))
}
