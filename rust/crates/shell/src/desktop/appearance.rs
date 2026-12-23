//! Light or dark, from the Settings portal.

use ashpd::desktop::settings::{ColorScheme, Settings};
use futures_util::StreamExt;
use tokio::time::timeout;
use zbus::Connection;

use super::{Event, START_LIMIT, tell};
use crate::handle::ShellHandle;

/// Without the portal nothing is told, and the theme of GTK decides.
pub(super) async fn run(shell: ShellHandle, bus: Connection) {
    let settings = match timeout(START_LIMIT, Settings::with_connection(bus)).await {
        Ok(Ok(settings)) => settings,
        Ok(Err(e)) => return tracing::info!(%e, "the desktop does not tell its colours"),
        Err(_) => return tracing::info!("the desktop does not tell its colours in time"),
    };
    let changes = match timeout(START_LIMIT, settings.receive_color_scheme_changed()).await {
        Ok(Ok(changes)) => changes,
        _ => return tracing::info!("the desktop does not tell when its colours change"),
    };
    let told = |scheme| tell(&shell, Event::Dark(scheme == ColorScheme::PreferDark));
    match timeout(START_LIMIT, settings.color_scheme()).await {
        Ok(Ok(scheme)) => told(scheme),
        Ok(Err(e)) => tracing::info!(%e, "the desktop has no preference for light or dark"),
        Err(_) => tracing::info!("the portal does not answer"),
    }
    let mut changes = std::pin::pin!(changes);
    while let Some(scheme) = changes.next().await {
        told(scheme);
    }
}
