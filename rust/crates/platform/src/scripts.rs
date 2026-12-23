//! Short Windows PowerShell 5.1 scripts (never pwsh) without a console window, with a hard limit
//! and bounded output. Scripts travel as `-EncodedCommand`, so no quoting can break them. Every
//! child belongs to a job object that ends it when we end.

use crate::job::Job;
use crate::windows_calls::system_root;
use farscreen_core::Task;
use serde_json::Value;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

const MAX_OUTPUT: usize = 1024 * 1024;
const MAX_ERRORS: usize = 4096;
/// Names of monitors and networks can be outside ASCII; the console code page would mangle them.
const UTF8_OUTPUT: &str = "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8\n";
/// No console window for the child.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ScriptResult {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
}

/// Runs PowerShell scripts. Never fails: a child that cannot start gives `code: None`.
pub(crate) trait ScriptRunner {
    fn run(&self, script: String, limit: Duration) -> Task<ScriptResult>;
    /// Ends every script that still runs (shutdown).
    fn end_all(&self);
}

/// Single-quoted PowerShell literal. PowerShell also ends such a literal at the curly single
/// quotes U+2018 to U+201B, so each of those is doubled as well.
pub(crate) fn ps_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        if matches!(c, '\'' | '\u{2018}'..='\u{201b}') {
            out.push(c);
        }
        out.push(c);
    }
    out.push('\'');
    out
}

/// The argument of `-EncodedCommand`: base64 of the UTF-16LE text.
pub(crate) fn encode_command(script: &str) -> String {
    let bytes: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    base64(&bytes)
}

fn base64(bytes: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = u32::from(b[0]) << 16 | u32::from(b[1]) << 8 | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(char::from(ABC[(n >> (18 - 6 * i) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// The last line of a script's output that is a JSON object or array.
pub(crate) fn last_json_line(stdout: &str) -> Option<Value> {
    stdout
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with('{') || l.starts_with('['))
        .rev()
        .find_map(|l| serde_json::from_str(l).ok())
}

pub(crate) fn powershell_exe() -> String {
    format!(
        "{}\\System32\\WindowsPowerShell\\v1.0\\powershell.exe",
        system_root()
    )
}

/// The real runner.
pub(crate) struct PowerShell {
    job: Option<Job>,
}

impl PowerShell {
    pub fn new() -> Self {
        let job = Job::new()
            .inspect_err(|e| tracing::warn!("no job object for helper programs: {e}"))
            .ok();
        Self { job }
    }
}

impl ScriptRunner for PowerShell {
    fn run(&self, script: String, limit: Duration) -> Task<ScriptResult> {
        let mut command = Command::new(powershell_exe());
        command
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
            ])
            .arg("-EncodedCommand")
            .arg(encode_command(&format!("{UTF8_OUTPUT}{script}")))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW)
            // Dropping the task ends the child.
            .kill_on_drop(true);
        let spawned = command.spawn();
        if let (Ok(child), Some(job)) = (&spawned, &self.job)
            && let Some(handle) = child.raw_handle()
            && let Err(e) = job.assign(handle)
        {
            tracing::debug!("helper program not in the job object: {e}");
        }
        Box::pin(async move {
            let mut child = match spawned {
                Ok(child) => child,
                Err(e) => {
                    return ScriptResult {
                        stderr: e.to_string(),
                        ..ScriptResult::default()
                    };
                }
            };
            let (out, err) = (child.stdout.take(), child.stderr.take());
            let work = async {
                let (stdout, stderr, status) = tokio::join!(
                    read_capped(out, MAX_OUTPUT, false),
                    read_capped(err, MAX_ERRORS, true),
                    child.wait()
                );
                let code = status.ok().and_then(|s| s.code());
                (code, stdout, stderr)
            };
            match tokio::time::timeout(limit, work).await {
                Ok((code, stdout, stderr)) => ScriptResult {
                    code,
                    stdout,
                    stderr,
                    timed_out: false,
                },
                Err(_) => {
                    let _ = child.start_kill();
                    ScriptResult {
                        timed_out: true,
                        ..ScriptResult::default()
                    }
                }
            }
        })
    }

    fn end_all(&self) {
        if let Some(job) = &self.job {
            job.terminate();
        }
    }
}

/// Reads to the end and keeps at most `max` bytes: the first ones, or with `tail` the last ones.
async fn read_capped(reader: Option<impl AsyncRead + Unpin>, max: usize, tail: bool) -> String {
    let Some(mut reader) = reader else {
        return String::new();
    };
    let (mut kept, mut buf) = (Vec::new(), [0u8; 8192]);
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if tail {
                    kept.extend_from_slice(&buf[..n]);
                    let over = kept.len().saturating_sub(max);
                    kept.drain(..over);
                } else if kept.len() < max {
                    let room = max - kept.len();
                    kept.extend_from_slice(&buf[..n.min(room)]);
                }
            }
        }
    }
    String::from_utf8_lossy(&kept).into_owned()
}
