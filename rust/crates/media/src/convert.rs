//! Converting a file with ffmpeg while a receiver downloads it: the plan, the arguments, and an
//! HTTP route that runs one ffmpeg per request and sends its output as it comes.

pub(crate) mod hls;
#[cfg(test)]
mod tests;

use crate::formats::ProbeInfo;
use crate::tools::{
    Pipe, Proc, QUIET, SOFTWARE, Spawner, encoder_args, filter_args, input_args, last_lines,
    read_tail, strings,
};
use bytes::Bytes;
use farscreen_core::{
    Body, ConvertAudio, ConvertContainer, ConvertTarget, HttpHandler, HttpReply, HttpRequest,
    HttpService, Lease, Result,
};
use farscreen_model::MediaKind;
use futures_util::future::LocalBoxFuture;
use http::header::{HeaderName, HeaderValue};
use http::{HeaderMap, Method, StatusCode};
use std::cell::{Cell, RefCell};
use std::io;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;

/// What happens to the sound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AudioPlan {
    Copy,
    Encode,
    None,
}

/// What has to be encoded again to meet a target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConvertPlan {
    pub encode_video: bool,
    pub has_video: bool,
    /// Height limit when encoding; 0 for none.
    pub max_height: u32,
    pub audio: AudioPlan,
    pub audio_channels: u32,
    pub target: ConvertTarget,
    pub mime: &'static str,
}

/// ffprobe's name of a target sound codec.
pub(crate) fn audio_codec(audio: ConvertAudio) -> &'static str {
    match audio {
        ConvertAudio::Aac => "aac",
        ConvertAudio::Ac3 => "ac3",
        ConvertAudio::Eac3 => "eac3",
        ConvertAudio::Mp3 => "mp3",
    }
}

/// Decides what has to be encoded again to meet `target`.
pub(crate) fn plan_conversion(
    info: &ProbeInfo,
    target: ConvertTarget,
    surround_passthrough: bool,
) -> ConvertPlan {
    // Containers without a parser of ours (and no ffprobe) have unknown streams: assume the usual.
    let unknown = info.video.is_none() && info.audio.is_empty();
    let v = info.video.as_ref();
    let has_video = target.h264 && (v.is_some() || (unknown && info.kind == MediaKind::Video));
    let too_tall = v
        .and_then(|v| v.height)
        .is_some_and(|h| target.max_height > 0 && h > target.max_height);
    let encode_video = has_video
        && (v.and_then(|v| v.codec.as_deref()) != Some("h264")
            || v.is_some_and(|v| v.high_bit_depth)
            || too_tall);
    let codec = audio_codec(target.audio);
    let a = info.audio.first();
    let source = a.and_then(|a| a.channels).unwrap_or(2);
    let surround_target = matches!(target.audio, ConvertAudio::Ac3 | ConvertAudio::Eac3);
    let keep_surround =
        surround_passthrough && surround_target && target.max_audio_channels >= 6 && source > 2;
    let wanted = if target.max_audio_channels == 0 {
        2
    } else {
        target.max_audio_channels
    };
    let channels = if keep_surround {
        source.min(6)
    } else {
        source.min(2).min(wanted)
    };
    let mut audio = if unknown {
        AudioPlan::Encode
    } else {
        AudioPlan::None
    };
    if let Some(a) = a {
        let same = a.codec.as_deref() == Some(codec);
        let fits = source <= target.max_audio_channels && (source <= 2 || keep_surround);
        audio = if same && fits {
            AudioPlan::Copy
        } else {
            AudioPlan::Encode
        };
    }
    let mime = match target.container {
        ConvertContainer::Mp3 => "audio/mpeg",
        ConvertContainer::MpegTs => "video/mp2t",
        ConvertContainer::Mp4 if has_video => "video/mp4",
        ConvertContainer::Mp4 => "audio/mp4",
    };
    ConvertPlan {
        encode_video,
        has_video,
        max_height: target.max_height,
        audio,
        audio_channels: channels.max(1),
        target,
        mime,
    }
}

fn audio_args(plan: &ConvertPlan) -> Vec<String> {
    match plan.audio {
        AudioPlan::None => return strings(["-an"]),
        AudioPlan::Copy => return strings(["-c:a", "copy"]),
        AudioPlan::Encode => {}
    }
    let channels = plan.audio_channels.to_string();
    let surround = plan.audio_channels > 2;
    let (codec, rate, rate_hz) = match plan.target.audio {
        ConvertAudio::Mp3 => {
            let stereo = plan.audio_channels.min(2).to_string();
            let mut args = strings(["-c:a", "libmp3lame", "-b:a", "256k", "-ac"]);
            args.extend([stereo, "-ar".into(), "44100".into()]);
            return args;
        }
        ConvertAudio::Ac3 => ("ac3", if surround { "640k" } else { "192k" }, "48000"),
        ConvertAudio::Eac3 => ("eac3", if surround { "640k" } else { "192k" }, "48000"),
        ConvertAudio::Aac => ("aac", if surround { "384k" } else { "192k" }, "48000"),
    };
    let mut args = strings(["-c:a", codec, "-b:a", rate, "-ac"]);
    args.extend([channels, "-ar".into(), rate_hz.into()]);
    args
}

/// The whole ffmpeg argument list. `-ss` goes before the input (fast seek; output times start at
/// 0). A copied stream starts at the key frame at or before `-ss`, an encoded one exactly there;
/// left alone, one of them would begin seconds after the other. `output` replaces the container
/// options and `pipe:1` (HLS written to files).
pub(crate) fn ffmpeg_args(
    path: &Path,
    info: &ProbeInfo,
    plan: &ConvertPlan,
    start_sec: f64,
    encoder: Option<&str>,
    output: Option<Vec<String>>,
) -> io::Result<Vec<String>> {
    let mut args = strings(QUIET);
    let seeking = start_sec > 0.5;
    let copy_video = plan.has_video && !plan.encode_video;
    if seeking {
        // Copied video can only start at that key frame: encoded sound starts there too.
        if copy_video {
            args.push("-noaccurate_seek".into());
        }
        args.push("-ss".into());
        args.push(format!("{start_sec:.3}"));
    }
    args.extend(input_args(path)?);
    if plan.has_video {
        args.push("-map".into());
        args.push(match info.video.as_ref().and_then(|v| v.index) {
            Some(i) => format!("0:{i}"),
            None => "0:v:0".into(),
        });
    }
    if plan.audio != AudioPlan::None {
        args.push("-map".into());
        args.push(match info.audio.first().and_then(|a| a.index) {
            Some(i) => format!("0:{i}"),
            None => "0:a:0?".into(),
        });
    }
    args.extend(strings([
        "-sn",
        "-dn",
        "-map_metadata",
        "-1",
        "-map_chapters",
        "-1",
    ]));
    if !plan.has_video {
        args.push("-vn".into());
    } else if !plan.encode_video {
        args.extend(strings(["-c:v", "copy"]));
    } else {
        let height = info.video.as_ref().and_then(|v| v.height).unwrap_or(0);
        let scale = (plan.max_height > 0 && height > plan.max_height)
            .then(|| format!("scale=-2:'min({},ih)'", plan.max_height));
        let encoder = encoder.unwrap_or(SOFTWARE);
        args.extend(filter_args(encoder, scale));
        let fps = info.video.as_ref().and_then(|v| v.fps).unwrap_or(30.0);
        args.extend(encoder_args(encoder, fps));
    }
    args.extend(audio_args(plan));
    // Encoded (or no) video starts exactly at -ss: drop the copied sound before it.
    if seeking && !copy_video && plan.audio == AudioPlan::Copy {
        args.extend(strings(["-copypriorss", "0"]));
    }
    if let Some(output) = output {
        args.extend(output);
        return Ok(args);
    }
    match plan.target.container {
        ConvertContainer::Mp4 => {
            // The MP4 muxer needs the first AC-3 or E-AC-3 packet before it writes the moov.
            let surround = plan.audio != AudioPlan::None
                && matches!(plan.target.audio, ConvertAudio::Ac3 | ConvertAudio::Eac3);
            let delay = if surround { "delay_moov+" } else { "" };
            args.push("-movflags".into());
            args.push(format!(
                "+frag_keyframe+empty_moov+{delay}default_base_moof"
            ));
            args.extend(strings(["-f", "mp4", "pipe:1"]));
        }
        ConvertContainer::MpegTs => args.extend(strings(["-f", "mpegts", "pipe:1"])),
        ConvertContainer::Mp3 => args.extend(strings(["-f", "mp3", "pipe:1"])),
    }
    Ok(args)
}

// ---- answers --------------------------------------------------------------------------------------

/// A short text answer.
pub(crate) fn text_reply(status: StatusCode, text: &str) -> HttpReply {
    let mut reply = HttpReply::new(status, Body::Full(Bytes::from(format!("{text}\n"))));
    set(
        &mut reply.headers,
        "content-type",
        "text/plain; charset=utf-8",
    );
    set(&mut reply.headers, "cache-control", "no-store");
    reply
}

/// The answer to `OPTIONS`.
pub(crate) fn options_reply() -> HttpReply {
    let mut reply = HttpReply::new(StatusCode::NO_CONTENT, Body::Empty);
    set(&mut reply.headers, "allow", "GET, HEAD, OPTIONS");
    set(&mut reply.headers, "access-control-allow-origin", "*");
    set(&mut reply.headers, "access-control-allow-headers", "Range");
    reply
}

/// Sets a header whose value is known to be valid.
pub(crate) fn set(headers: &mut HeaderMap, name: &'static str, value: &str) {
    if let Ok(value) = HeaderValue::from_str(value) {
        headers.insert(HeaderName::from_static(name), value);
    }
}

/// The first byte of a `Range: bytes=N-` header.
fn range_start(headers: &HeaderMap) -> Option<u64> {
    let value = headers.get(http::header::RANGE)?.to_str().ok()?;
    let digits: String = value
        .strip_prefix("bytes=")?
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().ok()
}

// ---- the converted stream -------------------------------------------------------------------------

/// What a converted stream is made from.
pub(crate) struct StreamOptions {
    pub spawner: Spawner,
    pub ffmpeg: PathBuf,
    /// Arguments for one attempt with this encoder; `None` when no video is encoded.
    pub args: Rc<dyn Fn(Option<&'static str>) -> io::Result<Vec<String>>>,
    /// Encoders to try in order; `[None]` when no video is encoded.
    pub encoders: Rc<dyn Fn() -> Vec<Option<&'static str>>>,
    /// An encoder failed before it made anything: it is not used again.
    pub encoder_failed: Rc<dyn Fn(&'static str)>,
    pub mime: String,
    pub headers: HeaderMap,
    pub first_byte: Duration,
}

struct StreamInner {
    options: StreamOptions,
    /// The conversion of the newest request; TVs open a URL more than once.
    running: RefCell<Option<Running>>,
    disposed: Cell<bool>,
}

/// The ffmpeg of a body that is out; the body owns it and this slot lends it for stopping.
type ProcSlot = Rc<RefCell<Option<Proc>>>;

/// The newest request's conversion.
struct Running {
    token: CancellationToken,
    proc: Weak<RefCell<Option<Proc>>>,
}

impl Running {
    /// Ends it now. A receiver that stopped reading leaves the server waiting on its socket, and
    /// the body is not polled then, so its ffmpeg is killed here and not when the body notices.
    fn stop(self) {
        self.token.cancel();
        if let Some(slot) = self.proc.upgrade() {
            let proc = slot.borrow_mut().take();
            drop(proc);
        }
    }
}

/// One converted rendition, served at its route until it is dropped.
pub(crate) struct ConvertedStream {
    inner: Rc<StreamInner>,
    _route: Lease,
}

impl ConvertedStream {
    /// Serves the conversion under `prefix`.
    pub(crate) fn new(http: &dyn HttpService, prefix: &str, options: StreamOptions) -> Self {
        let inner = Rc::new(StreamInner {
            options,
            running: RefCell::new(None),
            disposed: Cell::new(false),
        });
        let handler: HttpHandler = {
            let inner = inner.clone();
            Rc::new(move |request| Box::pin(handle(inner.clone(), request)))
        };
        Self {
            _route: http.route(prefix, handler),
            inner,
        }
    }
}

impl Drop for ConvertedStream {
    fn drop(&mut self) {
        self.inner.disposed.set(true);
        let running = self.inner.running.borrow_mut().take();
        if let Some(running) = running {
            running.stop();
        }
    }
}

impl StreamInner {
    fn headers(&self) -> HeaderMap {
        let mut headers = HeaderMap::new();
        set(&mut headers, "content-type", &self.options.mime);
        set(&mut headers, "accept-ranges", "none");
        set(&mut headers, "cache-control", "no-store");
        set(&mut headers, "access-control-allow-origin", "*");
        for (name, value) in &self.options.headers {
            headers.insert(name, value.clone());
        }
        headers
    }
}

async fn handle(inner: Rc<StreamInner>, request: HttpRequest) -> Result<HttpReply> {
    if inner.disposed.get() {
        return Ok(text_reply(StatusCode::NOT_FOUND, "Not found"));
    }
    if request.method == Method::OPTIONS {
        return Ok(options_reply());
    }
    if request.method == Method::HEAD {
        let mut reply = HttpReply::new(StatusCode::OK, Body::Empty);
        reply.headers = inner.headers();
        return Ok(reply);
    }
    if request.method != Method::GET {
        return Ok(text_reply(
            StatusCode::METHOD_NOT_ALLOWED,
            "Method not allowed",
        ));
    }
    if range_start(&request.headers).is_some_and(|start| start > 0) {
        // A player resuming in the middle would get a fresh conversion, not the rest. Refuse and
        // leave the running conversion alone.
        let mut reply = HttpReply::new(StatusCode::RANGE_NOT_SATISFIABLE, Body::Empty);
        set(&mut reply.headers, "content-range", "bytes */*");
        set(&mut reply.headers, "cache-control", "no-store");
        set(&mut reply.headers, "access-control-allow-origin", "*");
        set(&mut reply.headers, "connection", "close");
        return Ok(reply);
    }
    // The newest request is the one that plays.
    let token = CancellationToken::new();
    let newest = Running {
        token: token.clone(),
        proc: Weak::new(),
    };
    if let Some(old) = inner.running.replace(Some(newest)) {
        old.stop();
    }
    let encoders = (inner.options.encoders)();
    let mut i = 0;
    loop {
        let encoder = encoders.get(i).copied().flatten();
        let more = i + 1 < encoders.len();
        match attempt(&inner, encoder, &token).await {
            Attempt::Started(reply, slot) => {
                // The first bytes and a cancel can be ready in the same poll. Replaced or released
                // meanwhile: nothing could stop this ffmpeg later, so it ends here.
                if token.is_cancelled() {
                    let proc = slot.borrow_mut().take();
                    drop(proc);
                    return Ok(text_reply(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "Replaced by a newer request",
                    ));
                }
                if let Some(running) = inner.running.borrow_mut().as_mut() {
                    running.proc = Rc::downgrade(&slot);
                }
                return Ok(reply);
            }
            Attempt::Failed { detail, code } => {
                if let Some(encoder) = encoder.filter(|e| *e != SOFTWARE && more) {
                    let next = encoders[i + 1].unwrap_or(SOFTWARE);
                    tracing::warn!("encoder {encoder} failed ({detail}); trying {next}");
                    (inner.options.encoder_failed)(encoder);
                    i += 1;
                    continue;
                }
                tracing::warn!("ffmpeg stopped with code {code:?}: {detail}");
                return Ok(text_reply(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Conversion failed",
                ));
            }
            Attempt::Answer(reply) => return Ok(reply),
        }
    }
}

enum Attempt {
    Started(HttpReply, ProcSlot),
    /// It ended before it made anything.
    Failed {
        detail: String,
        code: Option<i32>,
    },
    Answer(HttpReply),
}

async fn attempt(
    inner: &StreamInner,
    encoder: Option<&'static str>,
    token: &CancellationToken,
) -> Attempt {
    let options = &inner.options;
    let failed = || text_reply(StatusCode::INTERNAL_SERVER_ERROR, "Conversion failed");
    let args = match (options.args)(encoder) {
        Ok(args) => args,
        Err(e) => {
            tracing::warn!("ffmpeg arguments: {e}");
            return Attempt::Answer(failed());
        }
    };
    let mut proc = match (options.spawner)(&options.ffmpeg, &args) {
        Ok(proc) => proc,
        Err(e) => {
            tracing::warn!("ffmpeg could not start: {e}");
            return Attempt::Answer(failed());
        }
    };
    tracing::debug!("ffmpeg {:?} converts", proc.id());
    let Some(mut stdout) = proc.stdout.take() else {
        return Attempt::Answer(failed());
    };
    let mut pump = Pump::new(&mut proc);
    let mut chunk = vec![0; 64 * 1024];
    let first = tokio::select! {
        read = stdout.read(&mut chunk) => read.unwrap_or(0),
        // Never completes: it only reads stderr meanwhile.
        () = pump.drain() => 0,
        () = tokio::time::sleep(options.first_byte) => {
            tracing::warn!("ffmpeg produced nothing in time; stopping it");
            return Attempt::Answer(text_reply(StatusCode::GATEWAY_TIMEOUT, "Conversion timed out"));
        }
        () = token.cancelled() => {
            return Attempt::Answer(text_reply(StatusCode::SERVICE_UNAVAILABLE, "Replaced by a newer request"));
        }
    };
    if first == 0 {
        pump.finish().await;
        let code = proc.wait().await;
        if code == Some(0) {
            return Attempt::Answer(text_reply(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Conversion produced nothing",
            ));
        }
        let detail = last_lines(&pump.tail.borrow(), 3);
        return Attempt::Failed { detail, code };
    }
    chunk.truncate(first);
    let mut reply = HttpReply::new(StatusCode::OK, Body::Empty);
    reply.headers = inner.headers();
    let slot: ProcSlot = Rc::new(RefCell::new(Some(proc)));
    let state = Live {
        proc: slot.clone(),
        stdout,
        tail: pump.tail.clone(),
        errors: pump.into_future(),
        token: token.clone(),
        first: Some(Bytes::from(chunk)),
        ended: false,
    };
    reply.body = Body::Live(Box::pin(futures_util::stream::unfold(state, Live::next)));
    Attempt::Started(reply, slot)
}

/// Reads stderr into a tail while something else waits.
pub(crate) struct Pump {
    errors: Option<LocalBoxFuture<'static, ()>>,
    pub(crate) tail: Rc<RefCell<Vec<u8>>>,
}

impl Pump {
    pub(crate) fn new(proc: &mut Proc) -> Self {
        let tail = Rc::new(RefCell::new(Vec::new()));
        let stderr: Option<Pipe> = proc.stderr.take();
        let into = tail.clone();
        Self {
            errors: Some(Box::pin(async move { read_tail(stderr, &into).await })),
            tail,
        }
    }

    /// Reads stderr; never completes, so it can sit in a `select!`.
    pub(crate) async fn drain(&mut self) {
        if let Some(errors) = &mut self.errors {
            errors.await;
            self.errors = None;
        }
        std::future::pending::<()>().await;
    }

    /// Reads stderr to its end.
    pub(crate) async fn finish(&mut self) {
        if let Some(errors) = self.errors.take() {
            errors.await;
        }
    }

    fn into_future(self) -> Option<LocalBoxFuture<'static, ()>> {
        self.errors
    }
}

/// The body of a running conversion. Dropping it (the client hung up) kills ffmpeg.
struct Live {
    /// Empty once the stream was replaced or released.
    proc: ProcSlot,
    stdout: Pipe,
    errors: Option<LocalBoxFuture<'static, ()>>,
    tail: Rc<RefCell<Vec<u8>>>,
    token: CancellationToken,
    first: Option<Bytes>,
    ended: bool,
}

impl Live {
    async fn next(mut self) -> Option<(io::Result<Bytes>, Self)> {
        if let Some(first) = self.first.take() {
            return Some((Ok(first), self));
        }
        if self.ended {
            return None;
        }
        let mut chunk = vec![0; 64 * 1024];
        let read = loop {
            let errors = async {
                match &mut self.errors {
                    Some(errors) => errors.await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                read = self.stdout.read(&mut chunk) => break read,
                () = errors => self.errors = None,
                () = self.token.cancelled() => {
                    let proc = self.proc.borrow_mut().take();
                    drop(proc);
                    return None;
                }
            }
        };
        match read {
            Ok(0) | Err(_) => {
                self.ended = true;
                if let Some(errors) = self.errors.take() {
                    errors.await;
                }
                // Gone: it was stopped because a newer request came or the stream was released.
                let taken = self.proc.borrow_mut().take();
                let mut proc = taken?;
                let code = proc.wait().await;
                if code == Some(0) {
                    return None;
                }
                let detail = last_lines(&self.tail.borrow(), 3);
                tracing::warn!("ffmpeg stopped with code {code:?}: {detail}");
                // Cuts the connection, so the receiver does not take the file as complete.
                Some((Err(io::Error::other("the conversion failed")), self))
            }
            Ok(n) => {
                chunk.truncate(n);
                Some((Ok(Bytes::from(chunk)), self))
            }
        }
    }
}
