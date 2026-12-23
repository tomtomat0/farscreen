//! A scripted ffmpeg for tests, like `FakeChild` and `fakeFfmpeg` of `test/media/rig.ts`: no
//! binary is started.

use super::{Candidates, Pipe, Proc, Spawner, ToolChild, Toolbox};
use bytes::Bytes;
use futures_util::future::LocalBoxFuture;
use serde_json::Value;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, ReadBuf};
use tokio::sync::{mpsc, watch};

/// Where the fake tools are.
#[cfg(windows)]
pub(crate) const FFMPEG: &str = r"C:\tools\ffmpeg.exe";
#[cfg(windows)]
pub(crate) const FFPROBE: &str = r"C:\tools\ffprobe.exe";
#[cfg(target_os = "linux")]
pub(crate) const FFMPEG: &str = "/opt/tools/ffmpeg";
#[cfg(target_os = "linux")]
pub(crate) const FFPROBE: &str = "/opt/tools/ffprobe";

const ENCODERS: &str = " Encoders:
 V..... = Video
 ------
 V....D libx264              libx264 H.264 / AVC / MPEG-4 AVC / MPEG-4 part 10 (codec h264)
 V....D h264_nvenc           NVIDIA NVENC H.264 encoder (codec h264)
 V....D h264_qsv             H.264 / AVC (Intel Quick Sync Video acceleration) (codec h264)
 A....D aac                  AAC (Advanced Audio Coding)
 A....D ac3                  ATSC A/52A (AC-3)
 A....D libmp3lame           libmp3lame MP3 (MPEG audio layer 3) (codec mp3)
";

thread_local! {
    static INSTALLED: RefCell<Option<Toolbox>> = const { RefCell::new(None) };
}

/// What libraries made on this thread get: the installed fake, or no tools at all, so tests never
/// run the ffmpeg of this computer by accident.
pub(crate) fn installed() -> Toolbox {
    INSTALLED
        .with_borrow(Clone::clone)
        .unwrap_or_else(|| Toolbox {
            spawner: Rc::new(|_, _| Err(io::Error::other("no tools in this test"))),
            candidates: Rc::new(|| Box::pin(async { Candidates::default() })),
        })
}

/// A pipe fed by the test.
struct ChannelPipe {
    rx: mpsc::UnboundedReceiver<Bytes>,
    rest: Bytes,
}

impl AsyncRead for ChannelPipe {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        while self.rest.is_empty() {
            match self.rx.poll_recv(cx) {
                Poll::Ready(Some(data)) => self.rest = data,
                Poll::Ready(None) => return Poll::Ready(Ok(())),
                Poll::Pending => return Poll::Pending,
            }
        }
        let n = self.rest.len().min(buf.remaining());
        let part = self.rest.split_to(n);
        buf.put_slice(&part);
        Poll::Ready(Ok(()))
    }
}

/// A scripted child process.
pub(crate) struct FakeChild {
    pub file: PathBuf,
    pub args: Vec<String>,
    pub killed: Cell<bool>,
    pub exited: Cell<bool>,
    stdout: RefCell<Option<mpsc::UnboundedSender<Bytes>>>,
    stderr: RefCell<Option<mpsc::UnboundedSender<Bytes>>>,
    status: watch::Sender<Option<Option<i32>>>,
}

impl FakeChild {
    /// Writes to stdout while it runs.
    pub(crate) fn out(&self, data: impl Into<Bytes>) {
        if let Some(tx) = &*self.stdout.borrow() {
            let _ = tx.send(data.into());
        }
    }

    /// Writes to stderr while it runs.
    pub(crate) fn err(&self, data: impl Into<Bytes>) {
        if let Some(tx) = &*self.stderr.borrow() {
            let _ = tx.send(data.into());
        }
    }

    /// Ends it: the pipes close, then it reports `code`.
    pub(crate) fn exit(&self, code: Option<i32>) {
        if self.exited.replace(true) {
            return;
        }
        self.stdout.borrow_mut().take();
        self.stderr.borrow_mut().take();
        self.status.send_replace(Some(code));
    }

    fn kill(&self) {
        if self.killed.get() || self.exited.get() {
            return;
        }
        self.killed.set(true);
        self.exit(None);
    }

    /// The argument after `name`.
    pub(crate) fn arg_after(&self, name: &str) -> Option<&str> {
        let i = self.args.iter().position(|a| a == name)?;
        self.args.get(i + 1).map(String::as_str)
    }

    pub(crate) fn has(&self, arg: &str) -> bool {
        self.args.iter().any(|a| a == arg)
    }
}

struct Handle(Rc<FakeChild>);

impl ToolChild for Handle {
    fn wait(&mut self) -> LocalBoxFuture<'_, Option<i32>> {
        let mut rx = self.0.status.subscribe();
        Box::pin(async move {
            let status = rx.wait_for(Option::is_some).await.ok()?;
            status.flatten()
        })
    }

    fn kill(&mut self) {
        self.0.kill();
    }

    fn id(&self) -> Option<u32> {
        None
    }
}

/// A test's own behaviour for children that are not version, encoder or probe runs.
pub(crate) type Script = Rc<dyn Fn(Rc<FakeChild>)>;

/// The fake ffmpeg and ffprobe.
#[derive(Default)]
pub(crate) struct FakeFfmpeg {
    pub children: RefCell<Vec<Rc<FakeChild>>>,
    pub script: RefCell<Option<Script>>,
    /// Runs before anything else when set.
    pub first: RefCell<Option<Script>>,
    /// ffprobe's answer per file.
    pub probes: RefCell<HashMap<PathBuf, Value>>,
    /// Encoders the synthetic test encode accepts.
    pub working: RefCell<HashSet<String>>,
}

impl FakeFfmpeg {
    pub(crate) fn new() -> Rc<Self> {
        let fake = Rc::new(Self::default());
        *fake.working.borrow_mut() = ["h264_qsv", "libx264"].map(str::to_owned).into();
        fake
    }

    /// Makes libraries created on this thread from now on use it. `ffmpeg` and `ffprobe` say
    /// which of the two are "installed".
    pub(crate) fn install(self: &Rc<Self>, ffmpeg: bool, ffprobe: bool) {
        let toolbox = Toolbox {
            spawner: self.spawner(),
            candidates: Rc::new(move || {
                Box::pin(async move {
                    Candidates {
                        ffmpeg: if ffmpeg { vec![FFMPEG.into()] } else { vec![] },
                        ffprobe: if ffprobe {
                            vec![FFPROBE.into()]
                        } else {
                            vec![]
                        },
                    }
                })
            }),
        };
        INSTALLED.with_borrow_mut(|i| *i = Some(toolbox));
    }

    /// Takes the fake away again.
    pub(crate) fn uninstall() {
        INSTALLED.with_borrow_mut(|i| *i = None);
    }

    pub(crate) fn spawner(self: &Rc<Self>) -> Spawner {
        let fake = self.clone();
        Rc::new(move |file: &Path, args: &[String]| {
            let (out_tx, out_rx) = mpsc::unbounded_channel();
            let (err_tx, err_rx) = mpsc::unbounded_channel();
            let child = Rc::new(FakeChild {
                file: file.to_owned(),
                args: args.to_vec(),
                killed: Cell::new(false),
                exited: Cell::new(false),
                stdout: RefCell::new(Some(out_tx)),
                stderr: RefCell::new(Some(err_tx)),
                status: watch::Sender::new(None),
            });
            fake.children.borrow_mut().push(child.clone());
            let behave = (fake.clone(), child.clone());
            tokio::task::spawn_local(async move {
                tokio::task::yield_now().await;
                behave.0.behave(behave.1);
            });
            let pipe = |rx| -> Pipe {
                Box::new(ChannelPipe {
                    rx,
                    rest: Bytes::new(),
                })
            };
            Ok(Proc::new(
                pipe(out_rx),
                pipe(err_rx),
                Box::new(Handle(child)),
            ))
        })
    }

    /// Conversions: runs that write to stdout, without subtitle extraction.
    pub(crate) fn conversions(&self) -> Vec<Rc<FakeChild>> {
        let children = self.children.borrow();
        let converting =
            |c: &&Rc<FakeChild>| c.args.last().is_some_and(|a| a == "pipe:1") && !c.has("webvtt");
        children.iter().filter(converting).cloned().collect()
    }

    /// Children whose arguments contain `arg`.
    pub(crate) fn with_arg(&self, arg: &str) -> Vec<Rc<FakeChild>> {
        let children = self.children.borrow();
        children.iter().filter(|c| c.has(arg)).cloned().collect()
    }

    fn behave(&self, c: Rc<FakeChild>) {
        let first = self.first.borrow().clone();
        if let Some(first) = first {
            return first(c);
        }
        if c.has("-version") {
            let name = if c.file == Path::new(FFPROBE) {
                "ffprobe"
            } else {
                "ffmpeg"
            };
            c.out(format!("{name} version 7.1-fake Copyright (c) 2000-2024\n"));
            return c.exit(Some(0));
        }
        if c.has("-encoders") {
            c.out(ENCODERS);
            return c.exit(Some(0));
        }
        if c.has("lavfi") {
            let works = c
                .arg_after("-c:v")
                .is_some_and(|e| self.working.borrow().contains(e));
            return c.exit(Some(if works { 0 } else { 1 }));
        }
        if c.file == Path::new(FFPROBE) {
            let path = c
                .args
                .last()
                .map(|a| a.trim_start_matches("file:"))
                .unwrap_or("");
            let json = self.probes.borrow().get(Path::new(path)).cloned();
            match json {
                Some(json) => {
                    c.out(json.to_string());
                    c.exit(Some(0));
                }
                None => {
                    c.err("Invalid data found when processing input\n");
                    c.exit(Some(1));
                }
            }
            return;
        }
        let script = self.script.borrow().clone();
        if let Some(script) = script {
            return script(c);
        }
        if c.has("webvtt") {
            c.out(concat!(
                "WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nFrom the file\n\n",
                "00:00:35.000 --> 00:00:36.500\nLater on\n"
            ));
            return c.exit(Some(0));
        }
        // A conversion: data until it is killed.
        tokio::task::spawn_local(async move {
            while !c.exited.get() {
                c.out(vec![0x47; 1024]);
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
    }
}
