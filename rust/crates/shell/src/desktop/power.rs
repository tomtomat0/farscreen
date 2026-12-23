//! Standby and shutdown, from logind. It waits for programs that asked for a delay, 5 s by default,
//! until they let go of it.

use std::time::Duration;

use futures_util::StreamExt;
use tokio::{sync::oneshot, time::timeout};
use zbus::{
    Connection, Proxy,
    proxy::{CacheProperties, SignalStream},
    zvariant::OwnedFd,
};

use super::{Event, LIMIT, tell};
use crate::handle::ShellHandle;

/// Longest wait for the shell thread. The app promises 1.8 s for standby and 2.8 s at the end.
const DONE_LIMIT: Duration = Duration::from_secs(4);

pub(super) async fn run(shell: ShellHandle) {
    let (login, mut sleeps, mut ends) = match timeout(LIMIT, watch()).await {
        Ok(Ok(watched)) => watched,
        Ok(Err(e)) => return tracing::info!(%e, "nobody will tell about standby"),
        Err(_) => return tracing::info!("logind does not answer: nobody will tell about standby"),
    };
    let mut delay = hold(&login).await;
    let mut asleep = false;
    loop {
        let (sleep, starts) = tokio::select! {
            Some(m) = sleeps.next() => (true, m.body().deserialize().unwrap_or(false)),
            Some(m) = ends.next() => (false, m.body().deserialize().unwrap_or(false)),
            else => return,
        };
        match (sleep, starts) {
            (true, true) => {
                if !std::mem::replace(&mut asleep, true) {
                    wait_for(&shell, Event::Suspend).await;
                }
                delay = None;
            }
            (true, false) => {
                if std::mem::replace(&mut asleep, false) {
                    tell(&shell, Event::Resume);
                }
                if delay.is_none() {
                    delay = hold(&login).await;
                }
            }
            (false, true) => {
                wait_for(&shell, Event::SessionEnds).await;
                return; // lets go of the delay
            }
            (false, false) => {}
        }
    }
}

type Watched = (Proxy<'static>, SignalStream<'static>, SignalStream<'static>);

async fn watch() -> zbus::Result<Watched> {
    let bus = Connection::system().await?;
    let login: Proxy = zbus::proxy::Builder::new(&bus)
        .destination("org.freedesktop.login1")?
        .path("/org/freedesktop/login1")?
        .interface("org.freedesktop.login1.Manager")?
        .cache_properties(CacheProperties::No)
        .build()
        .await?;
    let sleeps = login.receive_signal("PrepareForSleep").await?;
    let ends = login.receive_signal("PrepareForShutdown").await?;
    Ok((login, sleeps, ends))
}

/// Asks for the delay; it lasts until the file is closed.
async fn hold(login: &Proxy<'_>) -> Option<OwnedFd> {
    let what = ("sleep:shutdown", "Farscreen", "Stops sending", "delay");
    match timeout(LIMIT, login.call("Inhibit", &what)).await {
        Ok(Ok(delay)) => Some(delay),
        Ok(Err(e)) => {
            tracing::warn!(%e, "the computer will not wait for Farscreen before it sleeps");
            None
        }
        Err(_) => None,
    }
}

/// Tells the shell thread and waits until it is done.
pub(super) async fn wait_for(shell: &ShellHandle, event: fn(oneshot::Sender<()>) -> Event) {
    let (done, finished) = oneshot::channel();
    tell(shell, event(done));
    if timeout(DONE_LIMIT, finished).await.is_err() {
        tracing::warn!("standby or shutdown goes on before everything has stopped");
    }
}
