//! The end of the session, from the session manager of GNOME, Cinnamon and MATE. Elsewhere it
//! arrives as a signal of the system (SIGTERM), or as the end of the display server.

use futures_util::StreamExt;
use tokio::time::timeout;
use zbus::{Connection, Proxy, zvariant::OwnedObjectPath};

use super::{APP_ID, Event, LIMIT, power::wait_for};
use crate::handle::ShellHandle;

const MANAGER: &str = "org.gnome.SessionManager";

pub(super) async fn run(shell: ShellHandle, bus: Connection) {
    match timeout(LIMIT, register(&bus)).await {
        Ok(Ok(client)) => {
            if let Err(e) = follow(&shell, &client).await {
                tracing::info!(%e, "the session manager is gone");
            }
        }
        Ok(Err(e)) => tracing::debug!(%e, "no session manager to register with"),
        Err(_) => tracing::debug!("the session manager does not answer"),
    }
}

async fn register(bus: &Connection) -> zbus::Result<Proxy<'static>> {
    // Not started for this: a session either has one or not.
    let names = zbus::fdo::DBusProxy::new(bus).await?;
    if !names.name_has_owner(MANAGER.try_into()?).await? {
        return Err(zbus::Error::Failure("it does not run".into()));
    }
    let manager = Proxy::new(bus, MANAGER, "/org/gnome/SessionManager", MANAGER).await?;
    let startup = std::env::var("DESKTOP_AUTOSTART_ID").unwrap_or_default();
    let client: OwnedObjectPath = manager.call("RegisterClient", &(APP_ID, startup)).await?;
    Proxy::new_owned(
        bus.clone(),
        MANAGER,
        client,
        "org.gnome.SessionManager.ClientPrivate",
    )
    .await
}

async fn follow(shell: &ShellHandle, client: &Proxy<'_>) -> zbus::Result<()> {
    let mut signals = client.receive_all_signals().await?;
    while let Some(signal) = signals.next().await {
        let name = signal.header().member().map(ToString::to_string);
        match name.as_deref() {
            // Nothing here speaks against it.
            Some("QueryEndSession") => {
                client
                    .call::<_, _, ()>("EndSessionResponse", &(true, ""))
                    .await?;
            }
            Some("EndSession") => {
                wait_for(shell, Event::SessionEnds).await;
                client
                    .call::<_, _, ()>("EndSessionResponse", &(true, ""))
                    .await?;
            }
            Some("Stop") => wait_for(shell, Event::SessionEnds).await,
            _ => {}
        }
    }
    Ok(())
}
