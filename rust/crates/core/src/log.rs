//! The log file, fed by `tracing`.
//!
//! Every crate writes with `tracing::info!` and so on; nobody passes a logger around. Lines look
//! as they did in the TypeScript version, `<time> INFO  [discovery:mdns] message name=value`, and
//! every one goes through [`redact`](crate::redact).

use crate::redact::{is_secret, redact};
use std::fmt::{self, Write as _};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tracing::field::{Field, Visit};
use tracing::level_filters::LevelFilter;
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Level, Metadata, Subscriber};

/// The file is renamed to `<name>.1` before it grows past this.
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
/// Lines that may wait for a slow disk. More are dropped and counted.
const MAX_WAITING: usize = 1024;
const FLUSH_LIMIT: Duration = Duration::from_secs(1);

pub struct LogOptions {
    /// `<data>\logs\farscreen.log`, or `None` for the console only.
    pub file: Option<PathBuf>,
    /// For our own crates. Others only get to write warnings and errors.
    pub level: LevelFilter,
    /// Also write to standard error.
    pub console: bool,
}

enum Job {
    Line(String),
    Flush(SyncSender<()>),
}

/// Keeps the log going. Dropping it does a [`flush`](Log::flush).
pub struct Log {
    writer: Option<SyncSender<Job>>,
}

impl Log {
    /// Starts the log of this process, and writes panics of every thread to it.
    pub fn init(options: LogOptions) -> io::Result<Self> {
        let (log, sink) = Self::new(options)?;
        tracing::subscriber::set_global_default(sink).map_err(io::Error::other)?;
        let before = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let thread = std::thread::current();
            tracing::error!("panic in {}: {info}", thread.name().unwrap_or("a thread"));
            before(info);
        }));
        Ok(log)
    }

    /// The subscriber that [`init`](Self::init) installs, for tests that want their own.
    pub fn new(options: LogOptions) -> io::Result<(Self, LogSubscriber)> {
        let writer = match options.file {
            Some(path) => {
                let (send, jobs) = sync_channel(MAX_WAITING);
                std::thread::Builder::new()
                    .name("log".into())
                    .spawn(move || write_lines(&LogFile::new(path), &jobs))?;
                Some(send)
            }
            None => None,
        };
        let sink = LogSubscriber {
            level: options.level,
            console: options.console,
            writer: writer.clone(),
            lost: AtomicU64::new(0),
            spans: AtomicU64::new(1),
        };
        Ok((Self { writer }, sink))
    }

    /// Waits until everything logged so far is in the file, at most one second, also when the disk
    /// hangs. Blocks the thread, so it is for the end of the process.
    pub fn flush(&self) {
        let Some(writer) = &self.writer else { return };
        let deadline = Instant::now() + FLUSH_LIMIT;
        let (done, written) = sync_channel(1);
        let mut job = Job::Flush(done);
        // `send` would wait without a limit while the queue is full.
        while let Err(error) = writer.try_send(job) {
            let TrySendError::Full(back) = error else {
                return;
            };
            if Instant::now() >= deadline {
                return;
            }
            job = back;
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = written.recv_timeout(deadline.saturating_duration_since(Instant::now()));
    }
}

impl Drop for Log {
    fn drop(&mut self) {
        self.flush();
    }
}

/// Writes events to the log. Spans are not used.
pub struct LogSubscriber {
    level: LevelFilter,
    console: bool,
    writer: Option<SyncSender<Job>>,
    lost: AtomicU64,
    spans: AtomicU64,
}

impl LogSubscriber {
    fn write(&self, mut line: String) {
        if self.console {
            // Fails when there is no console, which is no reason to stop.
            let _ = io::stderr().write_all(line.as_bytes());
        }
        let Some(writer) = &self.writer else { return };
        let lost = self.lost.swap(0, Relaxed);
        if lost > 0 {
            let _ = writeln!(line, "... {lost} lines before this one are missing");
        }
        if let Err(TrySendError::Full(_)) = writer.try_send(Job::Line(line)) {
            self.lost.fetch_add(lost + 1, Relaxed);
        }
    }
}

impl Subscriber for LogSubscriber {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        let target = metadata.target();
        let limit = if target.starts_with("farscreen") {
            self.level
        } else if target.starts_with("zbus") {
            // The D-Bus library of Linux warns about every portal object that has no properties,
            // which is most of them. What matters comes back to us as an error.
            self.level.min(LevelFilter::ERROR)
        } else {
            self.level.min(LevelFilter::WARN)
        };
        metadata.is_event() && *metadata.level() <= limit
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        Some(self.level)
    }

    fn event(&self, event: &Event<'_>) {
        let metadata = event.metadata();
        let mut line = format!(
            "{} {:<5} [{}] ",
            iso_time(SystemTime::now()),
            level_name(*metadata.level()),
            scope(metadata.target())
        );
        let mut fields = Fields::default();
        event.record(&mut fields);
        // Several lines stay several lines, as with the stack traces of the TypeScript version.
        line += &redact(&fields.message);
        line += &fields.others;
        line.push('\n');
        self.write(line);
    }

    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(self.spans.fetch_add(1, Relaxed).max(1))
    }

    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}

#[derive(Default)]
struct Fields {
    message: String,
    others: String,
}

impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        // Writing to a String cannot fail, but a broken `Debug` of somebody else can.
        let _ = if field.name() == "message" {
            write!(self.message, "{value:?}")
        } else if is_secret(field.name()) {
            write!(self.others, " {}=***", field.name())
        } else {
            // With its name, because some names make only certain values a secret.
            let mut text = String::new();
            let written = write!(text, "{}={value:?}", field.name());
            written.and(write!(self.others, " {}", redact(&text)))
        };
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.record_debug(field, &format_args!("{value}"));
    }

    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        self.record_debug(field, &format_args!("{}", crate::tasks::with_causes(value)));
    }
}

/// `farscreen_airplay::mirror::audio` becomes `airplay:mirror:audio`.
fn scope(target: &str) -> String {
    let ours = target.strip_prefix("farscreen_").unwrap_or(target);
    ours.replace("::", ":")
}

fn level_name(level: Level) -> &'static str {
    match level {
        Level::ERROR => "ERROR",
        Level::WARN => "WARN",
        Level::INFO => "INFO",
        Level::DEBUG => "DEBUG",
        Level::TRACE => "TRACE",
    }
}

/// UTC as `2026-12-19T10:20:30.123Z`.
fn iso_time(at: SystemTime) -> String {
    let since = at.duration_since(UNIX_EPOCH).unwrap_or_default();
    let seconds = since.as_secs();
    // Years that begin in March put the leap day at their end. 719468 days lie between
    // 0000-03-01 and 1970-01-01, and 400 years always have 146097.
    let days = seconds / 86_400 + 719_468;
    let (era, day) = (days / 146_097, days % 146_097);
    let year_of_era = (day - day / 1460 + day / 36_524 - day / 146_096) / 365;
    let day_of_year = day - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted = (5 * day_of_year + 2) / 153;
    let month = if shifted < 10 {
        shifted + 3
    } else {
        shifted - 9
    };
    let year = era * 400 + year_of_era + u64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        day_of_year - (153 * shifted + 2) / 5 + 1,
        seconds / 3600 % 24,
        seconds / 60 % 60,
        seconds % 60,
        since.subsec_millis()
    )
}

fn write_lines(file: &LogFile, jobs: &Receiver<Job>) {
    let mut open = None;
    while let Ok(job) = jobs.recv() {
        let (mut batch, mut done) = (String::new(), None);
        for job in std::iter::once(job).chain(jobs.try_iter().take(MAX_WAITING)) {
            match job {
                Job::Line(line) => batch += &line,
                Job::Flush(waiting) => {
                    done = Some(waiting);
                    break;
                }
            }
        }
        // A full disk or a deleted folder must not take the app down. The next batch tries again.
        if !batch.is_empty() && file.append(&mut open, batch.as_bytes()).is_err() {
            open = None;
        }
        if let Some(done) = done {
            let _ = done.try_send(());
        }
    }
}

struct LogFile {
    path: PathBuf,
    previous: PathBuf,
}

struct OpenFile {
    file: File,
    size: u64,
}

impl LogFile {
    fn new(path: PathBuf) -> Self {
        let mut previous = path.clone().into_os_string();
        previous.push(".1");
        Self {
            path,
            previous: previous.into(),
        }
    }

    fn append(&self, open: &mut Option<OpenFile>, data: &[u8]) -> io::Result<()> {
        let length = data.len() as u64;
        let mut current = match open.take() {
            Some(current) => current,
            None => self.open()?,
        };
        if current.size > 0 && current.size + length > MAX_FILE_BYTES {
            drop(current);
            // Somebody may have the old file open. Then this one just grows a little longer.
            let _ = fs::rename(&self.path, &self.previous);
            current = self.open()?;
        }
        current.file.write_all(data)?;
        current.size += length;
        *open = Some(current);
        Ok(())
    }

    fn open(&self) -> io::Result<OpenFile> {
        if let Some(folder) = self.path.parent().filter(|p| *p != Path::new("")) {
            fs::create_dir_all(folder)?;
        }
        let file = OpenOptions::new()
            .append(true)
            .create(true)
            .open(&self.path)?;
        let size = file.metadata()?.len();
        Ok(OpenFile { file, size })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempFolder;
    use std::collections::BTreeMap;
    use tracing::subscriber::with_default;

    fn logged(level: LevelFilter, work: impl FnOnce()) -> String {
        let folder = TempFolder::new();
        let path = folder.path().join("logs/farscreen.log");
        let (log, sink) = Log::new(LogOptions {
            file: Some(path.clone()),
            level,
            console: false,
        })
        .unwrap();
        with_default(sink, work);
        drop(log);
        fs::read_to_string(path).unwrap_or_default()
    }

    #[test]
    fn lines_have_the_same_form_as_before() {
        let text = logged(LevelFilter::INFO, || {
            let port = 4747;
            tracing::info!(target: "farscreen_discovery::mdns", port, host = "pc", "found");
            tracing::debug!(target: "farscreen_core", "hidden");
            tracing::info!(target: "str0m", "hidden");
            tracing::warn!(target: "str0m::ice", "shown");
            tracing::warn!(target: "zbus::proxy", "hidden");
        });
        let lines: Vec<_> = text.lines().map(|l| l.split_once(' ').unwrap()).collect();
        assert_eq!(
            lines.iter().map(|l| l.1).collect::<Vec<_>>(),
            [
                "INFO  [discovery:mdns] found port=4747 host=pc",
                "WARN  [str0m:ice] shown",
            ]
        );
        let time = lines[0].0;
        assert!(time.len() == 24 && time.ends_with('Z'), "{time}");
    }

    #[test]
    fn secrets_stay_out_of_the_file() {
        let text = logged(LevelFilter::DEBUG, || {
            let error = io::Error::other("token=abc refused");
            tracing::info!(
                target: "farscreen_server",
                pin = 1234,
                code = "123456",
                keys = ?BTreeMap::from([("ltsk", "a b")]),
                url = "http://x/remote#k=SECRET",
                error = &error as &dyn std::error::Error,
                "password: hunter2"
            );
        });
        assert!(
            text.ends_with(
                "password: *** pin=*** code=*** keys=*** url=http://x/remote#k=*** error=token=*** refused\n"
            ),
            "{text}"
        );
    }

    #[test]
    fn a_full_file_moves_aside() {
        let folder = TempFolder::new();
        let file = LogFile::new(folder.path().join("a.log"));
        let size = |p: &Path| fs::metadata(p).map(|m| m.len()).unwrap_or(0);
        let block = vec![b'x'; MAX_FILE_BYTES as usize / 2];
        let mut open = None;
        for _ in 0..2 {
            file.append(&mut open, &block).unwrap();
        }
        assert_eq!(
            (size(&file.path), size(&file.previous)),
            (MAX_FILE_BYTES, 0)
        );
        // The size is also known after a restart, and an older `.1` is replaced.
        for small in [&b"one"[..], &block, &block, b"two"] {
            open = None;
            file.append(&mut open, small).unwrap();
        }
        assert_eq!(size(&file.path), block.len() as u64 + 3);
        assert_eq!(size(&file.previous), block.len() as u64 + 3);
    }

    #[test]
    fn a_log_that_cannot_be_written_is_no_problem() {
        let folder = TempFolder::new();
        fs::write(folder.path().join("logs"), "a file, not a folder").unwrap();
        let (log, sink) = Log::new(LogOptions {
            file: Some(folder.path().join("logs/farscreen.log")),
            level: LevelFilter::INFO,
            console: false,
        })
        .unwrap();
        with_default(sink, || {
            for _ in 0..5000 {
                tracing::error!(target: "farscreen_core", "lost");
            }
        });
        log.flush();
    }

    #[test]
    fn flush_and_drop_do_not_wait_for_a_hanging_disk() {
        for full in [true, false] {
            let (send, jobs) = sync_channel(4);
            let log = Log {
                writer: Some(send.clone()),
            };
            while full && send.try_send(Job::Line("x".into())).is_ok() {}
            let started = Instant::now();
            log.flush();
            let took = started.elapsed();
            assert!(took >= FLUSH_LIMIT && took < FLUSH_LIMIT * 3, "{took:?}");
            // The drop flushes once more. Without a writer thread it ends at once.
            drop(jobs);
        }
    }

    #[test]
    fn lost_lines_are_counted() {
        let (send, jobs) = sync_channel(1);
        let sink = LogSubscriber {
            level: LevelFilter::INFO,
            console: false,
            writer: Some(send),
            lost: AtomicU64::new(0),
            spans: AtomicU64::new(1),
        };
        let next = || match jobs.try_recv() {
            Ok(Job::Line(line)) => line,
            _ => String::new(),
        };
        for line in ["one\n", "two\n", "three\n"] {
            sink.write(line.into());
        }
        assert_eq!(next(), "one\n");
        sink.write("four\n".into());
        assert_eq!(next(), "four\n... 2 lines before this one are missing\n");
    }

    #[test]
    fn times_are_right() {
        for (seconds, text) in [
            (0, "1970-01-01T00:00:00.007Z"),
            (951_782_400, "2000-02-29T00:00:00.007Z"),
            (1_767_225_599, "2025-12-31T23:59:59.007Z"),
            (1_797_675_630, "2026-12-19T10:20:30.007Z"),
            (4_107_542_400, "2100-03-01T00:00:00.007Z"),
        ] {
            let at = UNIX_EPOCH + Duration::from_millis(seconds * 1000 + 7);
            assert_eq!(iso_time(at), text);
        }
    }
}
