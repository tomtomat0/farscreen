//! Opening links: `xdg-open`, and the OpenURI portal where that does not work.

use super::bus::{Bus, PORTAL};
use crate::seams::Launcher;
use farscreen_core::{Task, spawn_logged};
use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use tokio::sync::oneshot;
use zbus::Proxy;
use zbus::zvariant::{OwnedObjectPath, Value};

/// Without a desktop environment `xdg-open` runs until the browser is closed. When it has not
/// failed by then, the link is open.
const STARTED: Duration = Duration::from_secs(4);

pub(crate) struct XdgOpen {
    program: PathBuf,
    bus: Bus,
}

impl XdgOpen {
    pub fn new(program: impl Into<PathBuf>, bus: Bus) -> Self {
        let program = program.into();
        Self { program, bus }
    }
}

impl Launcher for XdgOpen {
    fn open(&self, target: String) -> Task<io::Result<()>> {
        let (program, bus) = (self.program.clone(), self.bus.clone());
        Box::pin(async move {
            let Err(e) = run(program, &target).await else {
                return Ok(());
            };
            tracing::debug!("xdg-open did not open the link: {e}");
            let by_portal = open_uri(&bus, &target).await;
            by_portal.map_err(|p| io::Error::other(format!("xdg-open: {e}; portal: {p}")))
        })
    }
}

/// The link is one argument; no shell of ours sees it. The browser may be started by this very
/// process and stays open when we end, so it gets a process group of its own and no signal.
async fn run(program: PathBuf, target: &str) -> io::Result<()> {
    let mut child = tokio::process::Command::new(program)
        .arg(target)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()?;
    let (ended, status) = oneshot::channel();
    // Also collects the exit code of a child that nobody waits for any more.
    spawn_logged("xdg-open", async move {
        let _ = ended.send(child.wait().await);
        Ok(())
    });
    match tokio::time::timeout(STARTED, status).await {
        Err(_) => Ok(()),
        Ok(Ok(Ok(status))) if status.success() => Ok(()),
        Ok(Ok(Ok(status))) => Err(io::Error::other(status.to_string())),
        Ok(Ok(Err(e))) => Err(e),
        Ok(Err(_)) => Err(io::Error::other("nobody waited for it")),
    }
}

/// Returns once the portal has taken the link; it may still ask the user which browser to use.
async fn open_uri(bus: &Bus, target: &str) -> zbus::Result<()> {
    let bus = bus.connect().await?;
    let portal = Proxy::new(
        &bus,
        PORTAL,
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.OpenURI",
    )
    .await?;
    let options = HashMap::<&str, Value<'_>>::new();
    portal
        .call::<_, _, OwnedObjectPath>("OpenURI", &("", target, options))
        .await
        .map(drop)
}
