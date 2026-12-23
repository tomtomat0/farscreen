//! Converted media for receivers that read files with byte ranges (AirPlay video: Apple's player
//! refuses an endless answer without a length and ranges).
//!
//! A converted file only has its final length once ffmpeg is done, and a film takes minutes. So
//! ffmpeg writes an EVENT playlist of short segments into a private temporary folder. Each segment
//! is complete when it appears (`temp_file`), so it is published as an ordinary file with ranges.
//! The playlist grows until ffmpeg adds `#EXT-X-ENDLIST`. Like the piped conversion it starts at
//! the start position and is not seekable: a seek prepares the file again.

use super::{Pump, options_reply, set, text_reply};
use crate::tools::{SOFTWARE, Spawner};
use bytes::Bytes;
use farscreen_core::{
    Body, HttpHandler, HttpReply, HttpRequest, HttpService, Lease, PublishOptions, Published,
    Result, ids, spawn_logged,
};
use http::{HeaderMap, Method, StatusCode};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;
use tokio::task::JoinHandle;
use tokio::time::Instant;

/// The MIME type of a playlist.
pub(crate) const HLS_MIME: &str = "application/vnd.apple.mpegurl";
/// Segments that must exist before the playlist is handed out, unless the conversion ended.
const MIN_SEGMENTS: usize = 2;
const SEGMENT_SEC: u32 = 4;
const POLL: Duration = Duration::from_millis(200);
const PLAYLIST: &str = "index.m3u8";

/// Parent of every conversion folder; each running Farscreen owns `<pid>-<random>` folders.
#[cfg(windows)]
pub(crate) fn convert_root() -> PathBuf {
    std::env::temp_dir().join("farscreen-convert")
}

/// Parent of every conversion folder; each running Farscreen owns `<pid>-<random>` folders. In
/// the user's cache: `/tmp` belongs to all users and is often in memory, too small for a film.
#[cfg(target_os = "linux")]
pub(crate) fn convert_root() -> PathBuf {
    root_in(&|key| std::env::var_os(key))
}

#[cfg(target_os = "linux")]
pub(crate) fn root_in(env: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> PathBuf {
    let cache = env("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| Some(PathBuf::from(env("HOME")?).join(".cache")));
    // ffmpeg takes text, and reads a % in the names of segments as a place for their number.
    let usable = |p: &PathBuf| p.is_absolute() && p.to_str().is_some_and(|t| !t.contains('%'));
    cache
        .filter(usable)
        .map_or_else(shared_root, |cache| cache.join("farscreen").join("convert"))
}

/// The place in `/tmp`. Everybody may write there, so it has a name of its own for every user, and
/// [`is_private`] looks at it before each use.
#[cfg(target_os = "linux")]
fn shared_root() -> PathBuf {
    let user = user().map(|user| user.to_string()).unwrap_or_default();
    std::env::temp_dir().join(format!("farscreen-convert-{user}"))
}

/// The user this program runs as.
#[cfg(target_os = "linux")]
fn user() -> io::Result<u32> {
    std::fs::metadata("/proc/self").map(|me| std::os::unix::fs::MetadataExt::uid(&me))
}

/// Whether this is a real folder of this user that nobody else can use. Somebody who can may put other
/// files, or a link to elsewhere, in the place of what ffmpeg writes.
#[cfg(target_os = "linux")]
pub(crate) fn is_private(folder: &Path) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt as _;
    let found = std::fs::symlink_metadata(folder)?;
    Ok(found.is_dir() && found.uid() == user()? && found.mode() & 0o077 == 0)
}

/// Makes the folder of a conversion below `root`, on Linux for its owner only.
fn make_folder(root: &Path, name: &str) -> io::Result<PathBuf> {
    let mut folder = std::fs::DirBuilder::new();
    folder.recursive(true);
    #[cfg(target_os = "linux")]
    {
        std::os::unix::fs::DirBuilderExt::mode(&mut folder, 0o700);
        folder.create(root)?;
        if root == shared_root() && !is_private(root)? {
            let text = format!("{} is not a folder of this user alone", root.display());
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, text));
        }
    }
    let dir = root.join(name);
    folder.create(&dir)?;
    Ok(dir)
}

/// The process id of a folder this code made, `<pid>-<random>`.
fn folder_pid(name: &str) -> Option<u32> {
    let (pid, rest) = name.split_once('-')?;
    let ours = !pid.is_empty()
        && pid.bytes().all(|b| b.is_ascii_digit())
        && !rest.is_empty()
        && rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    ours.then(|| pid.parse().ok()).flatten()
}

/// Removes folders that earlier runs left behind (crash, power loss). Folders of a process that
/// still runs are kept: they may belong to a second Farscreen. Blocks on the file system.
pub(crate) fn clean_stale_conversions(root: &Path, alive: &dyn Fn(u32) -> bool) -> usize {
    #[cfg(target_os = "linux")]
    if root == shared_root() && !is_private(root).unwrap_or(false) {
        return 0;
    }
    let Ok(entries) = std::fs::read_dir(root) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.filter_map(std::result::Result::ok).take(10_000) {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(folder_pid) else {
            continue;
        };
        if pid == std::process::id() || (pid > 0 && alive(pid)) {
            continue;
        }
        // In use or protected: next time.
        if std::fs::remove_dir_all(entry.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Whether a process runs, for [`clean_stale_conversions`].
pub(crate) use crate::tools::job::process_alive;

/// The kind of segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Segments {
    Fmp4,
    MpegTs,
}

/// Output options that make ffmpeg write HLS into `folder`.
pub(crate) fn hls_output_args(folder: &Path, segments: Segments) -> Vec<String> {
    let ext = match segments {
        Segments::Fmp4 => "m4s",
        Segments::MpegTs => "ts",
    };
    // Forward slashes: the hls muxer finds the folder of the playlist (for init.mp4) only by '/'.
    // With backslashes it wrote init.mp4 into the working directory (ffmpeg 9.1).
    // On Linux a backslash is a part of a name.
    let dir = folder.to_string_lossy();
    let dir = if cfg!(windows) {
        dir.replace('\\', "/")
    } else {
        dir.into_owned()
    };
    let dir = dir.trim_end_matches('/');
    let mut args: Vec<String> = ["-f", "hls", "-hls_time"].map(str::to_owned).into();
    args.push(SEGMENT_SEC.to_string());
    for arg in [
        "-hls_list_size",
        "0",
        "-hls_playlist_type",
        "event",
        "-hls_segment_type",
    ] {
        args.push(arg.into());
    }
    args.push(
        if segments == Segments::Fmp4 {
            "fmp4"
        } else {
            "mpegts"
        }
        .into(),
    );
    if segments == Segments::Fmp4 {
        args.extend(["-hls_fmp4_init_filename".into(), "init.mp4".into()]);
    }
    // temp_file: segments appear under their final name only once complete.
    args.extend(["-hls_flags".into(), "temp_file+independent_segments".into()]);
    args.push("-hls_segment_filename".into());
    args.push(format!("{dir}/seg-%05d.{ext}"));
    args.push(format!("{dir}/{PLAYLIST}"));
    args
}

/// Arguments for one attempt: encoder and output options in, the whole list out.
pub(crate) type HlsArgs = Rc<dyn Fn(Option<&'static str>, Vec<String>) -> io::Result<Vec<String>>>;

/// What an HLS conversion is made from.
pub(crate) struct HlsOptions {
    pub spawner: Spawner,
    pub ffmpeg: PathBuf,
    /// The whole argument list for one attempt, writing with the given output options.
    pub args: HlsArgs,
    pub encoders: Rc<dyn Fn() -> Vec<Option<&'static str>>>,
    pub encoder_failed: Rc<dyn Fn(&'static str)>,
    pub segments: Segments,
    /// How long a playlist request waits for the first segments.
    pub first_segment: Duration,
    pub http: Rc<dyn HttpService>,
    /// Sent with every segment.
    pub headers: HeaderMap,
    /// The receiver, for the absolute segment URLs in the playlist.
    pub host: Option<IpAddr>,
    /// Where the conversion folder is made.
    pub root: PathBuf,
}

struct HlsInner {
    options: HlsOptions,
    prefix: String,
    dir: PathBuf,
    published: RefCell<HashMap<String, Published>>,
    finished: Cell<bool>,
    failed: Cell<bool>,
    disposed: Cell<bool>,
}

/// One conversion into a temporary folder, served as a playlist at `<prefix>index.m3u8`.
pub(crate) struct HlsConversion {
    inner: Rc<HlsInner>,
    task: JoinHandle<()>,
    _route: Lease,
}

impl HlsConversion {
    /// Makes the folder and starts ffmpeg.
    pub(crate) fn new(prefix: &str, options: HlsOptions) -> io::Result<Self> {
        let name = format!("{}-{}", std::process::id(), ids::random_id(9));
        let dir = make_folder(&options.root, &name)?;
        let http = options.http.clone();
        let inner = Rc::new(HlsInner {
            options,
            prefix: prefix.to_owned(),
            dir,
            published: RefCell::new(HashMap::new()),
            finished: Cell::new(false),
            failed: Cell::new(false),
            disposed: Cell::new(false),
        });
        let handler: HttpHandler = {
            let inner = inner.clone();
            Rc::new(move |request| Box::pin(handle(inner.clone(), request)))
        };
        Ok(Self {
            task: tokio::task::spawn_local(convert(inner.clone())),
            _route: http.route(prefix, handler),
            inner,
        })
    }

    /// The folder ffmpeg writes into (tests).
    #[cfg(test)]
    pub(crate) fn dir(&self) -> &Path {
        &self.inner.dir
    }
}

impl Drop for HlsConversion {
    /// Stops ffmpeg, withdraws every URL and deletes the folder.
    fn drop(&mut self) {
        self.inner.disposed.set(true);
        self.task.abort();
        self.inner.published.borrow_mut().clear();
        // Without a runtime (dropped after it, at exit) the folder stays for the next start,
        // which removes folders whose process no longer runs; spawning here would panic.
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        let dir = self.inner.dir.clone();
        spawn_logged("removing a conversion folder", async move {
            // ffmpeg may hold a file for a moment after it was killed; Windows refuses then.
            for attempt in 0..6u64 {
                match tokio::fs::remove_dir_all(&dir).await {
                    Err(e) if e.kind() != io::ErrorKind::NotFound && attempt < 5 => {
                        tokio::time::sleep(Duration::from_millis(500 * (attempt + 1))).await;
                    }
                    _ => break,
                }
            }
            Ok(())
        });
    }
}

/// Runs ffmpeg, trying the next encoder when a hardware one fails before the first segment.
async fn convert(inner: Rc<HlsInner>) {
    let options = &inner.options;
    let encoders = (options.encoders)();
    let mut i = 0;
    loop {
        let encoder = encoders.get(i).copied().flatten();
        clear_dir(&inner.dir).await;
        let output = super::hls::hls_output_args(&inner.dir, options.segments);
        let spawned = (options.args)(encoder, output)
            .and_then(|args| (options.spawner)(&options.ffmpeg, &args));
        let mut proc = match spawned {
            Ok(proc) => proc,
            Err(e) => {
                tracing::warn!("ffmpeg could not start: {e}");
                inner.failed.set(true);
                return;
            }
        };
        let mut pump = Pump::new(&mut proc);
        if let Some(mut stdout) = proc.stdout.take() {
            let mut sink = tokio::io::sink();
            let _ = tokio::join!(tokio::io::copy(&mut stdout, &mut sink), pump.finish());
        }
        pump.finish().await;
        let code = proc.wait().await;
        if inner.disposed.get() {
            return;
        }
        if code == Some(0) {
            inner.finished.set(true);
            return;
        }
        let detail = crate::tools::last_lines(&pump.tail.borrow(), 3);
        let more = i + 1 < encoders.len();
        let hardware = encoder.filter(|e| *e != SOFTWARE && more);
        if let Some(encoder) = hardware
            && segment_count(&inner.dir).await == 0
        {
            let next = encoders[i + 1].unwrap_or(SOFTWARE);
            tracing::warn!("encoder {encoder} failed ({detail}); trying {next}");
            (options.encoder_failed)(encoder);
            i += 1;
            continue;
        }
        tracing::warn!("ffmpeg stopped with code {code:?}: {detail}");
        inner.failed.set(true);
        return;
    }
}

async fn handle(inner: Rc<HlsInner>, request: HttpRequest) -> Result<HttpReply> {
    if request.method == Method::OPTIONS {
        return Ok(options_reply());
    }
    if request.method != Method::GET && request.method != Method::HEAD {
        return Ok(text_reply(
            StatusCode::METHOD_NOT_ALLOWED,
            "Method not allowed",
        ));
    }
    let name = request.uri.path().strip_prefix(inner.prefix.as_str());
    if inner.disposed.get() || name != Some(PLAYLIST) {
        return Ok(text_reply(StatusCode::NOT_FOUND, "Not found"));
    }
    let Some(playlist) = wait_for_playlist(&inner).await else {
        let gone = inner.failed.get() || inner.disposed.get();
        let status = if gone {
            StatusCode::INTERNAL_SERVER_ERROR
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        };
        let mut reply = text_reply(status, "The conversion has not produced anything yet.");
        set(&mut reply.headers, "retry-after", "1");
        return Ok(reply);
    };
    let body = rewrite(&inner, &playlist);
    let mut reply = HttpReply::new(StatusCode::OK, Body::Full(Bytes::from(body)));
    if request.method == Method::HEAD {
        reply.body = Body::Empty;
    }
    set(&mut reply.headers, "content-type", HLS_MIME);
    set(&mut reply.headers, "cache-control", "no-cache, no-store");
    set(&mut reply.headers, "access-control-allow-origin", "*");
    Ok(reply)
}

/// The playlist once it lists enough segments or the conversion ended; `None` after the limit.
async fn wait_for_playlist(inner: &HlsInner) -> Option<String> {
    let deadline = Instant::now() + inner.options.first_segment;
    loop {
        let text = tokio::fs::read_to_string(inner.dir.join(PLAYLIST))
            .await
            .ok();
        let over = inner.finished.get() || inner.failed.get() || inner.disposed.get();
        if let Some(text) = text
            && (segment_lines(&text) >= MIN_SEGMENTS || over)
        {
            // A conversion that broke off still ends cleanly at what was converted.
            if inner.failed.get() && !text.contains("#EXT-X-ENDLIST") {
                return Some(format!("{}\n#EXT-X-ENDLIST\n", text.trim_end()));
            }
            return Some(text);
        }
        if over || Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(POLL).await;
    }
}

fn segment_lines(playlist: &str) -> usize {
    playlist
        .lines()
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .count()
}

/// Relative names become the published URLs (with ranges) of the finished files. Anything that
/// is not a plain file name of the folder stays as it is and is never published.
fn rewrite(inner: &HlsInner, playlist: &str) -> String {
    let url = |name: &str| -> Option<String> {
        let plain = !name.is_empty()
            && name.len() <= 64
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.' || b == b'-')
            && !name.starts_with('.')
            && !name.ends_with(".tmp");
        if !plain {
            return None;
        }
        let options = &inner.options;
        let mut published = inner.published.borrow_mut();
        let file = published.entry(name.to_owned()).or_insert_with(|| {
            let mime = if name.ends_with(".ts") {
                "video/mp2t"
            } else {
                "video/mp4"
            };
            let publish = PublishOptions {
                mime: mime.into(),
                name: Some(name.into()),
                headers: options.headers.clone(),
            };
            options.http.publish_file(&inner.dir.join(name), publish)
        });
        Some(format!(
            "{}{}",
            options.http.base_url_for(options.host),
            file.path
        ))
    };
    let lines: Vec<String> = playlist
        .lines()
        .map(|line| {
            if let Some(rest) = line.strip_prefix("#EXT-X-MAP:")
                && let Some((before, after)) = rest.split_once("URI=\"")
                && let Some((name, tail)) = after.split_once('"')
                && let Some(url) = url(name)
            {
                return format!("#EXT-X-MAP:{before}URI=\"{url}\"{tail}");
            }
            if line.is_empty() || line.starts_with('#') {
                return line.to_owned();
            }
            url(line.trim()).unwrap_or_else(|| line.to_owned())
        })
        .collect();
    lines.join("\n") + "\n"
}

async fn segment_count(dir: &Path) -> usize {
    let dir = dir.to_owned();
    let count = farscreen_core::blocking(move || {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return Ok(0);
        };
        let segment = |name: &str| {
            let Some(rest) = name.strip_prefix("seg-") else {
                return false;
            };
            let (digits, ext) = rest.split_once('.').unwrap_or((rest, ""));
            !digits.is_empty()
                && digits.bytes().all(|b| b.is_ascii_digit())
                && matches!(ext, "m4s" | "ts")
        };
        Ok(entries
            .filter_map(std::result::Result::ok)
            .filter(|e| e.file_name().to_str().is_some_and(segment))
            .filter(|e| e.metadata().is_ok_and(|m| m.len() > 0))
            .count())
    });
    count.await.unwrap_or(0)
}

async fn clear_dir(dir: &Path) {
    let dir = dir.to_owned();
    let cleared = farscreen_core::blocking(move || {
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.filter_map(std::result::Result::ok) {
                let path = entry.path();
                let _ = if path.is_dir() {
                    std::fs::remove_dir_all(path)
                } else {
                    std::fs::remove_file(path)
                };
            }
        }
        Ok(())
    });
    let _ = cleared.await;
}
