//! Notifications, over org.freedesktop.Notifications.

use std::collections::HashMap;

use futures_util::StreamExt;
use tokio::{sync::mpsc, time::timeout};
use zbus::{
    Connection, Proxy,
    proxy::{CacheProperties, SignalStream},
    zvariant::Value,
};

use super::{APP_ID, Event, Note, START_LIMIT, tell};
use crate::{handle::ShellHandle, icon::Picture};

const NAME: &str = "org.freedesktop.Notifications";
const OPEN: &str = "default"; // a click on the notification itself
const QUIT: &str = "quit";
/// Clicks on older ones than this many are not noticed.
const REMEMBERED: usize = 32;

struct Notes {
    server: Proxy<'static>,
    clicks: SignalStream<'static>,
    tokens: SignalStream<'static>,
    actions: bool,
    markup: bool,
}

pub(super) async fn run(
    shell: ShellHandle,
    bus: Option<Connection>,
    icon: Option<Picture>,
    mut wanted: mpsc::UnboundedReceiver<Note>,
) {
    // Asked for with the first notification, as the bus may start the service for it.
    let mut notes: Option<Notes> = None;
    let mut shown: Vec<u32> = Vec::new();
    let mut token: Option<(u32, String)> = None;
    loop {
        let clicked = async {
            match &mut notes {
                Some(n) => tokio::select! {
                    // The token comes right before its click.
                    biased;
                    Some(m) = n.tokens.next() => (m, true),
                    Some(m) = n.clicks.next() => (m, false),
                    else => std::future::pending().await,
                },
                None => std::future::pending().await,
            }
        };
        let note = tokio::select! {
            note = wanted.recv() => match note {
                Some(note) => note,
                None => return,
            },
            (message, is_token) = clicked => {
                let Ok((id, text)) = message.body().deserialize::<(u32, String)>() else {
                    continue;
                };
                if !shown.contains(&id) {
                    continue; // of another program
                }
                if is_token {
                    token = Some((id, text));
                    continue;
                }
                let token = token.take().filter(|(of, _)| *of == id).map(|(_, t)| t);
                tell(&shell, match text.as_str() {
                    QUIT => Event::NoteQuit { token },
                    _ => Event::NoteClicked { token },
                });
                continue;
            }
        };
        let sent = async {
            if notes.is_none() {
                let bus = bus
                    .as_ref()
                    .ok_or_else(|| zbus::Error::Failure("there is no session bus".into()))?;
                notes = Some(connect(bus).await?);
            }
            match &notes {
                Some(n) => send(n, &note, icon.as_ref()).await,
                None => Ok(0),
            }
        };
        let error = match timeout(START_LIMIT, sent).await {
            Ok(Ok(id)) => {
                if shown.len() == REMEMBERED {
                    shown.remove(0);
                }
                shown.push(id);
                continue;
            }
            Ok(Err(e)) => e.to_string(),
            Err(_) => "no answer".into(),
        };
        // Not worth a `Problem`, which the app may want to show as a notification.
        tracing::warn!(error, "a notification was not shown");
        if note.staying {
            tell(&shell, Event::NoteFailed);
        }
    }
}

async fn connect(bus: &Connection) -> zbus::Result<Notes> {
    let server: Proxy = zbus::proxy::Builder::new(bus)
        .destination(NAME)?
        .path("/org/freedesktop/Notifications")?
        .interface(NAME)?
        .cache_properties(CacheProperties::No)
        .build()
        .await?;
    let can: Vec<String> = server.call("GetCapabilities", &()).await?;
    let can = |what: &str| can.iter().any(|c| c == what);
    Ok(Notes {
        clicks: server.receive_signal("ActionInvoked").await?,
        tokens: server.receive_signal("ActivationToken").await?,
        actions: can("actions"),
        markup: can("body-markup"),
        server,
    })
}

async fn send(notes: &Notes, note: &Note, icon: Option<&Picture>) -> zbus::Result<u32> {
    let text = if notes.markup {
        escape(&note.text)
    } else {
        note.text.clone()
    };
    let actions: &[&str] = match (notes.actions, note.staying) {
        (false, _) => &[],
        (true, false) => &[OPEN, "Open Farscreen"],
        (true, true) => &[OPEN, "Open Farscreen", QUIT, "Quit Farscreen"],
    };
    let mut hints = HashMap::from([
        ("desktop-entry", Value::from(APP_ID)),
        ("suppress-sound", Value::from(true)),
    ]);
    if let Some(p) = icon {
        // Width, height, bytes per row, alpha, bits per sample, samples, RGBA.
        let picture = (
            p.width,
            p.height,
            p.width * 4,
            true,
            8,
            4,
            p.rgba.as_slice(),
        );
        hints.insert("image-data", Value::from(picture));
    }
    // The last one leaves the time on screen to the desktop.
    let call = ("Farscreen", 0u32, "", &note.title, text, actions, hints, -1);
    notes.server.call("Notify", &call).await
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::escape;

    #[test]
    fn a_name_cannot_bring_markup() {
        assert_eq!(
            escape("R&B <a href='x'>TV</a>"),
            "R&amp;B &lt;a href='x'&gt;TV&lt;/a&gt;"
        );
    }
}
