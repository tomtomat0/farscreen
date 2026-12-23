//! Optional ffmpeg and ffprobe: finding them, running them with time and output limits inside a
//! job object (on Linux: a process group with a parent death signal) that ends them with us, and
//! picking a working H.264 encoder once.

pub(crate) mod decode;
#[cfg(test)]
pub(crate) mod fake;
#[cfg(target_os = "linux")]
#[path = "tools/job/linux.rs"]
pub(crate) mod job;
#[cfg(windows)]
#[path = "tools/job/windows.rs"]
pub(crate) mod job;
#[cfg(test)]
mod tests;

use farscreen_core::Task;
use futures_util::future::LocalBoxFuture;
use serde_json::Value;
use std::cell::RefCell;
use std::collections::HashSet;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::process::Stdio;
use std::rc::Rc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};

/// Options every run on a user file starts with.
pub(crate) const QUIET: [&str; 4] = ["-hide_banner", "-loglevel", "error", "-nostdin"];
/// Input options: a file may only open files, so a crafted playlist or `concat` list cannot
/// reach the network.
pub(crate) const FILE_ONLY: [&str; 2] = ["-protocol_whitelist", "file"];
const VERSION_LIMIT: Duration = Duration::from_secs(5);
const ENCODER_PROBE_LIMIT: Duration = Duration::from_secs(10);
const FFPROBE_LIMIT: Duration = Duration::from_secs(15);
const STDERR_TAIL: usize = 4096;
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// The input argument for a local file. The `file:` protocol keeps a name like `concat:a|b` or
/// `-i` from being read as anything but a file name.
pub(crate) fn file_input(path: &Path) -> io::Result<String> {
    let text = path
        .to_str()
        .filter(|s| path.is_absolute() && !s.contains('\0'))
        .ok_or_else(|| io::Error::other("not a usable local file name"))?;
    Ok(format!("file:{text}"))
}

/// `-protocol_whitelist file -i file:<path>`.
pub(crate) fn input_args(path: &Path) -> io::Result<Vec<String>> {
    let mut args = strings(FILE_ONLY);
    args.push("-i".into());
    args.push(file_input(path)?);
    Ok(args)
}

/// Owned arguments; there is never a shell in between.
pub(crate) fn strings<const N: usize>(args: [&str; N]) -> Vec<String> {
    args.into_iter().map(str::to_owned).collect()
}

// ---- processes ----------------------------------------------------------------------------------

/// A pipe of a child.
pub(crate) type Pipe = Box<dyn AsyncRead + Unpin>;

/// The part of a child that the media code uses; tests script it.
pub(crate) trait ToolChild {
    /// The exit code; `None` when it was killed or could not be waited for.
    fn wait(&mut self) -> LocalBoxFuture<'_, Option<i32>>;
    /// Ends it (and what it started) now.
    fn kill(&mut self);
    /// The process id, for diagnostics.
    fn id(&self) -> Option<u32>;
}

/// A started tool. Dropping it kills it.
pub(crate) struct Proc {
    pub(crate) stdout: Option<Pipe>,
    pub(crate) stderr: Option<Pipe>,
    child: Box<dyn ToolChild>,
}

impl Proc {
    pub(crate) fn new(stdout: Pipe, stderr: Pipe, child: Box<dyn ToolChild>) -> Self {
        Self {
            stdout: Some(stdout),
            stderr: Some(stderr),
            child,
        }
    }

    /// Waits for the end; read the pipes meanwhile, or a chatty tool blocks.
    pub(crate) async fn wait(&mut self) -> Option<i32> {
        self.child.wait().await
    }

    pub(crate) fn id(&self) -> Option<u32> {
        self.child.id()
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        self.child.kill();
    }
}

/// Starts a tool. Tests pass a scripted one.
pub(crate) type Spawner = Rc<dyn Fn(&Path, &[String]) -> io::Result<Proc>>;

struct SystemChild {
    child: tokio::process::Child,
    #[cfg(windows)]
    job: Option<job::Job>,
}

impl ToolChild for SystemChild {
    fn wait(&mut self) -> LocalBoxFuture<'_, Option<i32>> {
        Box::pin(async move { self.child.wait().await.ok().and_then(|s| s.code()) })
    }

    fn kill(&mut self) {
        // There is an id until the child was waited for, so it cannot be somebody else's.
        #[cfg(target_os = "linux")]
        if let Some(pid) = self.child.id() {
            job::kill_group(pid);
        }
        let _ = self.child.start_kill();
        #[cfg(windows)]
        if let Some(job) = &self.job {
            job.terminate();
        }
    }

    fn id(&self) -> Option<u32> {
        self.child.id()
    }
}

/// Starts an absolute program without a window and without stdin, in a job object of its own
/// that ends it when it is dropped and when this process ends in any way. On Linux a process group
/// and a parent death signal do that. Must be called inside the runtime.
pub(crate) fn spawn_system(file: &Path, args: &[String]) -> io::Result<Proc> {
    if !file.is_absolute() {
        return Err(io::Error::other(
            "tools are started by their full path only",
        ));
    }
    let mut command = tokio::process::Command::new(file);
    command
        .args(args)
        .env_remove("FFREPORT")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);
    #[cfg(windows)]
    let mut child = command.spawn()?;
    #[cfg(target_os = "linux")]
    let mut child = {
        job::tie(command.as_std_mut());
        let runtime = tokio::runtime::Handle::try_current().map_err(io::Error::other)?;
        job::on_starter(move || {
            // The pipes and the wait for the end belong to the runtime of the caller.
            let _entered = runtime.enter();
            command.spawn()
        })?
    };
    #[cfg(windows)]
    let job = {
        let joined = job::Job::new().and_then(|job| {
            let handle = child
                .raw_handle()
                .ok_or_else(|| io::Error::other("the child is gone"))?;
            job.assign(handle)?;
            Ok(job)
        });
        match joined {
            Ok(job) => Some(job),
            Err(e) => {
                tracing::warn!("ffmpeg runs outside a job object: {e}");
                None
            }
        }
    };
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("no stdout"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| io::Error::other("no stderr"))?;
    Ok(Proc::new(
        Box::new(stdout),
        Box::new(stderr),
        Box::new(SystemChild {
            child,
            #[cfg(windows)]
            job,
        }),
    ))
}

/// What a run gave.
#[derive(Debug, Default)]
pub(crate) struct RunResult {
    /// `None` when it did not end by itself.
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    /// The last few kB of stderr.
    pub stderr: String,
    pub timed_out: bool,
    /// It could not start, or wrote more than allowed.
    pub failed: bool,
}

/// Keeps the last [`STDERR_TAIL`] bytes of a pipe until it ends.
pub(crate) async fn read_tail(pipe: Option<Pipe>, tail: &RefCell<Vec<u8>>) {
    let Some(mut pipe) = pipe else { return };
    let mut chunk = [0; 4096];
    while let Ok(n) = pipe.read(&mut chunk).await {
        if n == 0 {
            return;
        }
        let mut tail = tail.borrow_mut();
        tail.extend_from_slice(&chunk[..n]);
        let extra = tail.len().saturating_sub(STDERR_TAIL);
        tail.drain(..extra);
    }
}

/// The last lines of a stderr tail, for the log.
pub(crate) fn last_lines(tail: &[u8], lines: usize) -> String {
    let text = String::from_utf8_lossy(tail);
    let all: Vec<&str> = text.trim().lines().collect();
    all[all.len().saturating_sub(lines)..].join(" | ")
}

/// Runs a tool to its end. Never fails: a tool that does not start, runs past `limit` or writes
/// more than `cap` bytes is killed and reported in the result.
pub(crate) async fn run(
    spawner: &Spawner,
    file: &Path,
    args: &[String],
    limit: Duration,
    cap: usize,
) -> RunResult {
    let Ok(mut proc) = spawner(file, args) else {
        return RunResult {
            failed: true,
            ..RunResult::default()
        };
    };
    let tail = RefCell::new(Vec::new());
    let (stdout, stderr) = (proc.stdout.take(), proc.stderr.take());
    let work = async {
        let mut errors = pin!(read_tail(stderr, &tail));
        let mut errors_done = false;
        let mut out = Vec::new();
        if let Some(stdout) = stdout {
            let mut limited = stdout.take(cap as u64 + 1);
            let mut reading = pin!(limited.read_to_end(&mut out));
            loop {
                tokio::select! {
                    _ = &mut reading => break,
                    () = &mut errors, if !errors_done => errors_done = true,
                }
            }
        }
        if out.len() > cap {
            return (None, out, true);
        }
        if !errors_done {
            errors.await;
        }
        (proc.wait().await, out, false)
    };
    let result = tokio::time::timeout(limit, work).await;
    let stderr = String::from_utf8_lossy(&tail.borrow()).into_owned();
    match result {
        Ok((code, stdout, overflow)) => RunResult {
            code: if overflow { None } else { code },
            stdout: if overflow { Vec::new() } else { stdout },
            stderr,
            timed_out: false,
            failed: overflow,
        },
        Err(_) => RunResult {
            stderr,
            timed_out: true,
            ..RunResult::default()
        },
    }
}

/// Runs ffprobe on a file; its JSON or `None`. The JSON is untrusted: `apply_ffprobe` checks it.
pub(crate) async fn ffprobe(spawner: &Spawner, ffprobe: &Path, path: &Path) -> Option<Value> {
    let mut args = strings(["-v", "error", "-hide_banner", "-print_format", "json"]);
    args.extend(strings(["-show_format", "-show_streams"]));
    args.extend(input_args(path).ok()?);
    let r = run(spawner, ffprobe, &args, FFPROBE_LIMIT, 8 * 1024 * 1024).await;
    if r.code != Some(0) {
        tracing::debug!("ffprobe failed: {}", last_lines(r.stderr.as_bytes(), 1));
        return None;
    }
    let value: Value = serde_json::from_slice(&r.stdout).ok()?;
    value.is_object().then_some(value)
}

// ---- locating -----------------------------------------------------------------------------------

/// Existing ffmpeg and ffprobe files, best first.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Candidates {
    pub ffmpeg: Vec<PathBuf>,
    pub ffprobe: Vec<PathBuf>,
}

/// Where tools come from and how they are started; tests replace both.
#[derive(Clone)]
pub(crate) struct Toolbox {
    pub spawner: Spawner,
    pub candidates: Rc<dyn Fn() -> Task<Candidates>>,
}

impl Toolbox {
    /// The real tools of this computer.
    #[cfg_attr(test, allow(dead_code, reason = "tests use the fake"))]
    pub(crate) fn system() -> Self {
        Self {
            spawner: Rc::new(spawn_system),
            candidates: Rc::new(|| {
                Box::pin(async {
                    let env = |key: &str| std::env::var_os(key);
                    let found =
                        farscreen_core::blocking(move || Ok(find_candidates(&env, cfg!(windows))));
                    found.await.unwrap_or_default()
                })
            }),
        }
    }

    /// What a new library uses: the system's tools, in tests what the test put in place.
    pub(crate) fn for_library() -> Self {
        #[cfg(test)]
        {
            fake::installed()
        }
        #[cfg(not(test))]
        {
            Self::system()
        }
    }
}

/// WinGet package folders: `Packages\Gyan.FFmpeg*\ffmpeg-*\bin`, at most 8 of each.
fn winget_bins(packages: &Path, dirs: &mut Vec<PathBuf>) {
    let starting = |path: &Path, prefix: &str| -> Vec<PathBuf> {
        let Ok(entries) = path.read_dir() else {
            return Vec::new();
        };
        let mut names: Vec<_> = entries
            .filter_map(Result::ok)
            .take(10_000)
            .filter(|e| {
                let name = e.file_name().to_string_lossy().to_ascii_lowercase();
                name.starts_with(prefix)
            })
            .map(|e| e.path())
            .collect();
        names.sort();
        names.truncate(8);
        names
    };
    for package in starting(packages, "gyan.ffmpeg") {
        dirs.extend(
            starting(&package, "ffmpeg-")
                .into_iter()
                .map(|d| d.join("bin")),
        );
    }
}

/// Folders searched for ffmpeg, in order, without repeats.
fn search_directories(env: &dyn Fn(&str) -> Option<OsString>, windows: bool) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(custom) = env("FARSCREEN_FFMPEG").filter(|c| !c.is_empty()) {
        let custom = PathBuf::from(custom);
        dirs.push(if custom.is_file() {
            custom.parent().map_or(custom.clone(), Path::to_path_buf)
        } else {
            custom
        });
    }
    if let Some(path) = env("PATH") {
        let delimiter = if windows { ';' } else { ':' };
        match path.to_str().filter(|_| windows) {
            Some(text) => dirs.extend(
                text.split(delimiter)
                    .map(|d| d.trim().trim_matches('"'))
                    .filter(|d| !d.is_empty())
                    .map(PathBuf::from),
            ),
            None => dirs.extend(std::env::split_paths(&path).filter(|p| !p.as_os_str().is_empty())),
        }
    }
    if windows {
        if let Some(local) = env("LOCALAPPDATA") {
            let root = PathBuf::from(local).join("Microsoft").join("WinGet");
            dirs.push(root.join("Links"));
            winget_bins(&root.join("Packages"), &mut dirs);
        }
        if let Some(programs) = env("ProgramFiles").or_else(|| env("PROGRAMFILES")) {
            let programs = PathBuf::from(programs);
            dirs.push(programs.join("WinGet").join("Links"));
            winget_bins(&programs.join("WinGet").join("Packages"), &mut dirs);
            dirs.push(programs.join("ffmpeg").join("bin"));
        }
        dirs.push(PathBuf::from(r"C:\ffmpeg\bin"));
        if let Some(home) = env("USERPROFILE") {
            dirs.push(PathBuf::from(home).join("scoop").join("shims"));
        }
        if let Some(data) = env("ProgramData").or_else(|| env("PROGRAMDATA")) {
            dirs.push(PathBuf::from(data).join("chocolatey").join("bin"));
        }
    } else {
        dirs.extend(["/usr/local/bin", "/opt/homebrew/bin", "/usr/bin"].map(PathBuf::from));
        if let Some(home) = env("HOME") {
            dirs.push(PathBuf::from(home).join(".local").join("bin"));
        }
        // An ffmpeg in a snap sees neither /tmp nor hidden folders, so it is the last choice.
        let snaps = PathBuf::from("/snap/bin");
        dirs.retain(|d| *d != snaps);
        dirs.push(snaps);
    }
    let mut seen = HashSet::new();
    dirs.retain(|d| seen.insert(d.clone()));
    dirs
}

/// Existing ffmpeg and ffprobe files, best first. Blocks on the file system.
pub(crate) fn find_candidates(env: &dyn Fn(&str) -> Option<OsString>, windows: bool) -> Candidates {
    let exe = if windows { ".exe" } else { "" };
    let mut out = Candidates::default();
    if let Some(custom) = env("FARSCREEN_FFMPEG").map(PathBuf::from) {
        let name = custom.to_string_lossy().to_ascii_lowercase();
        if custom.is_file() && (name.ends_with("ffmpeg") || name.ends_with("ffmpeg.exe")) {
            out.ffmpeg.push(custom);
        }
    }
    for dir in search_directories(env, windows) {
        let ffmpeg = dir.join(format!("ffmpeg{exe}"));
        let ffprobe = dir.join(format!("ffprobe{exe}"));
        if ffmpeg.is_absolute() && ffmpeg.is_file() && !out.ffmpeg.contains(&ffmpeg) {
            out.ffmpeg.push(ffmpeg);
        }
        if ffprobe.is_absolute() && ffprobe.is_file() && !out.ffprobe.contains(&ffprobe) {
            out.ffprobe.push(ffprobe);
        }
    }
    out
}

/// What detection found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Detected {
    pub ffmpeg: Option<PathBuf>,
    pub version: Option<String>,
    pub ffprobe: Option<PathBuf>,
    /// Encoder names ffmpeg lists.
    pub encoders: HashSet<String>,
}

async fn version(spawner: &Spawner, file: &Path, name: &str) -> Option<String> {
    let args = strings(["-hide_banner", "-version"]);
    let r = run(spawner, file, &args, VERSION_LIMIT, 256 * 1024).await;
    let text = String::from_utf8_lossy(&r.stdout);
    let rest = text.strip_prefix(name)?.strip_prefix(" version ")?;
    if r.code != Some(0) {
        return None;
    }
    let word = rest.split_whitespace().next().unwrap_or("unknown");
    Some(word.chars().take(64).collect())
}

/// The first ffmpeg that answers `-version` like one, its encoders, and an ffprobe, preferring
/// the one next to that ffmpeg. At most six of each are tried.
pub(crate) async fn detect(spawner: &Spawner, mut candidates: Candidates) -> Detected {
    let mut out = Detected::default();
    for file in candidates.ffmpeg.iter().take(6) {
        if let Some(found) = version(spawner, file, "ffmpeg").await {
            out.ffmpeg = Some(file.clone());
            out.version = Some(found);
            break;
        }
    }
    if let Some(ffmpeg) = &out.ffmpeg {
        let dir = ffmpeg.parent();
        candidates.ffprobe.sort_by_key(|p| p.parent() != dir);
        let args = strings(["-hide_banner", "-encoders"]);
        let r = run(spawner, ffmpeg, &args, VERSION_LIMIT, 1024 * 1024).await;
        if r.code == Some(0) {
            out.encoders = parse_encoders(&String::from_utf8_lossy(&r.stdout));
        }
    }
    for file in candidates.ffprobe.iter().take(6) {
        if version(spawner, file, "ffprobe").await.is_some() {
            out.ffprobe = Some(file.clone());
            break;
        }
    }
    out
}

/// Encoder names from `ffmpeg -encoders`: the second column after the `------` line.
pub(crate) fn parse_encoders(text: &str) -> HashSet<String> {
    let lines: Vec<&str> = text.lines().collect();
    let start = lines
        .iter()
        .position(|l| l.trim().starts_with("------"))
        .map_or(0, |i| i + 1);
    let mut out = HashSet::new();
    for line in &lines[start..] {
        let mut fields = line.split_whitespace();
        let (Some(flags), Some(name)) = (fields.next(), fields.next()) else {
            continue;
        };
        if flags.len() == 6 && flags.bytes().all(|c| b"VASFXBD.".contains(&c)) {
            out.insert(name.to_owned());
        }
    }
    out
}

// ---- H.264 encoders -----------------------------------------------------------------------------

/// H.264 encoders, hardware first.
#[cfg(windows)]
pub(crate) const ENCODER_ORDER: [&str; 5] =
    ["h264_nvenc", "h264_qsv", "h264_amf", "h264_mf", "libx264"];
/// H.264 encoders, hardware first. The ffmpeg that Fedora ships has no libx264, but libopenh264.
#[cfg(target_os = "linux")]
pub(crate) const ENCODER_ORDER: [&str; 6] = [
    "h264_nvenc",
    "h264_qsv",
    VAAPI,
    "h264_amf",
    "libx264",
    "libopenh264",
];
/// The software encoder, the last resort.
pub(crate) const SOFTWARE: &str = "libx264";
/// Intel and AMD on Linux. It takes pictures from the memory of the graphics card only.
const VAAPI: &str = "h264_vaapi";

/// The `-vf` option of an encode: `scale`, and what the encoder itself needs before it.
pub(crate) fn filter_args(encoder: &str, scale: Option<String>) -> Vec<String> {
    let upload = (encoder == VAAPI).then(|| "format=nv12,hwupload".to_owned());
    let filters: Vec<String> = scale.into_iter().chain(upload).collect();
    if filters.is_empty() {
        return Vec::new();
    }
    vec!["-vf".into(), filters.join(",")]
}

/// Video arguments for an encoder: 8-bit 4:2:0, a key frame every two seconds. The level is left
/// to the encoder: x264 picks the lowest that fits, where a fixed 4.1 mislabelled 1080p60.
pub(crate) fn encoder_args(encoder: &str, fps: f64) -> Vec<String> {
    let fps = if fps > 0.0 && fps < 200.0 { fps } else { 30.0 };
    let gop = ((fps * 2.0).round().max(2.0) as u32).to_string();
    let mut args = match encoder {
        "h264_nvenc" => strings([
            "-c:v",
            "h264_nvenc",
            "-preset",
            "p4",
            "-rc",
            "vbr",
            "-cq",
            "23",
            "-b:v",
            "0",
            "-maxrate",
            "8M",
            "-bufsize",
            "16M",
            "-profile:v",
            "high",
            "-pix_fmt",
            "yuv420p",
        ]),
        "h264_qsv" => strings([
            "-c:v",
            "h264_qsv",
            "-preset",
            "veryfast",
            "-global_quality",
            "23",
            "-look_ahead",
            "0",
            "-profile:v",
            "high",
            "-pix_fmt",
            "nv12",
        ]),
        "h264_amf" => strings([
            "-c:v",
            "h264_amf",
            "-usage",
            "transcoding",
            "-quality",
            "balanced",
            "-rc",
            "vbr_peak",
            "-b:v",
            "6M",
            "-maxrate",
            "8M",
            "-profile:v",
            "high",
            "-pix_fmt",
            "nv12",
        ]),
        "h264_mf" => strings([
            "-c:v",
            "h264_mf",
            "-hw_encoding",
            "1",
            "-b:v",
            "6M",
            "-pix_fmt",
            "nv12",
        ]),
        // The device is the first that works; its name is left to ffmpeg.
        VAAPI => strings([
            "-init_hw_device",
            "vaapi=va",
            "-filter_hw_device",
            "va",
            "-c:v",
            "h264_vaapi",
            "-b:v",
            "6M",
            "-maxrate",
            "8M",
            "-profile:v",
            "high",
        ]),
        "libopenh264" => strings([
            "-c:v",
            "libopenh264",
            "-b:v",
            "6M",
            "-maxrate",
            "8M",
            "-pix_fmt",
            "yuv420p",
        ]),
        _ => strings([
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-crf",
            "21",
            "-maxrate",
            "8M",
            "-bufsize",
            "16M",
            "-pix_fmt",
            "yuv420p",
            "-profile:v",
            "high",
        ]),
    };
    let x264 = args.get(1).is_some_and(|name| name == SOFTWARE);
    args.push("-g".into());
    args.push(gop);
    if x264 {
        args.extend(strings(["-sc_threshold", "0"]));
    }
    args
}

/// Tries the listed encoders in order with a tiny synthetic encode and stops at the first that
/// works. The encoders to use, best first: that one, then software as the fallback.
pub(crate) async fn probe_encoders(
    spawner: &Spawner,
    ffmpeg: &Path,
    listed: &HashSet<String>,
) -> Vec<&'static str> {
    for encoder in ENCODER_ORDER {
        if !listed.contains(encoder) {
            continue;
        }
        let mut args = strings(QUIET);
        args.extend(strings([
            "-f",
            "lavfi",
            "-i",
            "color=c=black:s=1280x720:r=30",
        ]));
        args.extend(strings(["-frames:v", "10"]));
        args.extend(filter_args(encoder, None));
        args.extend(encoder_args(encoder, 30.0));
        args.extend(strings(["-f", "null", "-"]));
        let r = run(spawner, ffmpeg, &args, ENCODER_PROBE_LIMIT, 64 * 1024).await;
        if r.code == Some(0) {
            return if encoder == SOFTWARE || !listed.contains(SOFTWARE) {
                vec![encoder]
            } else {
                vec![encoder, SOFTWARE]
            };
        }
    }
    Vec::new()
}
