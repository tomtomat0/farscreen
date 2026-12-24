//! The app as the shell sees it: runs on the shell thread, sends to the core thread and reads the
//! last published state. The shell thread may wait for core, never the other way round (2.6).

use crate::app::{AppEvent, END_SESSION_LIMIT, SUSPEND_LIMIT, ToCore};
use farscreen_core::PublishedState;
use farscreen_model::{AppState, CommandOrigin, SourceSpec, Theme};
use farscreen_shell::{
    CommandResult, NamedSource, Origin, Reply, ShellError, ShellEvent, ShellHandle, ShellHandler,
    ThemeChoice, TrayQueue, TrayQueueItem, TrayReceiver, TraySession, TraySettings, TraySource,
    TrayState, TrayUpdate,
};
use serde_json::Value;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// The [`ShellHandler`] of the program.
pub struct Desktop {
    pub to_core: mpsc::Sender<ToCore>,
    pub published: PublishedState,
    /// Set right after the shell is made.
    pub shell: Arc<OnceLock<ShellHandle>>,
    /// Since the computer began to go to sleep, core refuses every command, also that to quit.
    #[cfg(target_os = "linux")]
    pub asleep: std::cell::Cell<bool>,
    /// Ends the program in order from inside the shell, for when the shell cannot return any more.
    #[cfg(target_os = "linux")]
    pub finish: Box<dyn Fn()>,
}

impl ShellHandler for Desktop {
    fn snapshot(&self) -> Arc<str> {
        let state = self.published.get();
        match serde_json::to_string(&*state) {
            Ok(json) => json.into(),
            Err(error) => {
                tracing::error!("the state cannot be written: {error}");
                "{}".into()
            }
        }
    }

    fn tray_state(&self) -> farscreen_shell::Result<TrayState> {
        Ok(tray_state(&self.published.get()))
    }

    fn command(&self, origin: Origin, command: Value, reply: Reply) {
        if let Some(shell) = self.shell.get()
            && let Some(result) = shell.run_window_command(&command)
        {
            if command["type"] == "app.openSettings" {
                let _ = (self.to_core).try_send(ToCore::Event(AppEvent::SettingsOpened));
            }
            return reply.send(result);
        }
        let origin = match origin {
            Origin::Panel => CommandOrigin::Panel,
            Origin::Settings => CommandOrigin::Settings,
            Origin::Tray => CommandOrigin::Tray,
        };
        let answer = Box::new(move |result: farscreen_model::CommandResult| {
            reply.send(shell_result(result));
        });
        #[cfg(target_os = "linux")]
        let quits = command["type"] == "app.quit";
        // Never waits: when the core is far behind, the dropped reply tells the page it failed.
        let sent = self.to_core.try_send(ToCore::Command {
            origin,
            command,
            answer,
        });
        if sent.is_err() {
            tracing::warn!("a command was dropped: the core thread is busy");
        }
        // The core thread may be busy for a while before it begins with the end.
        #[cfg(target_os = "linux")]
        if sent.is_ok()
            && quits
            && !self.asleep.get()
            && let Some(shell) = self.shell.get()
        {
            shell.leave();
        }
    }

    fn event(&self, event: ShellEvent) {
        let event = match event {
            ShellEvent::Suspend => {
                #[cfg(target_os = "linux")]
                self.asleep.set(true);
                let waited = wait_for_core(&self.to_core, ToCore::Suspend, SUSPEND_LIMIT);
                tracing::info!("ready for sleep after {} ms", waited.as_millis());
                return;
            }
            ShellEvent::Resume => {
                #[cfg(target_os = "linux")]
                self.asleep.set(false);
                let _ = self.to_core.try_send(ToCore::Resume);
                return;
            }
            ShellEvent::PanelVisible(visible) => AppEvent::PanelVisible(visible),
            ShellEvent::Pinned { pinned, remember } => AppEvent::Pinned { pinned, remember },
            ShellEvent::Hotkey(id) => AppEvent::Hotkey(id),
            ShellEvent::HotkeyRefused { id, error } => {
                tracing::warn!("hotkey {id} was refused: {error}");
                let reason = refusal(&error);
                AppEvent::HotkeyRefused { id, reason }
            }
            ShellEvent::HotkeyWaits(id) => AppEvent::HotkeyWaits(id),
            ShellEvent::HotkeyWorks { id, keys } => AppEvent::HotkeyWorks { id, keys },
            ShellEvent::HotkeyKept { id, keys } => AppEvent::HotkeyKept { id, keys },
            ShellEvent::HotkeyOff(id) => AppEvent::HotkeyOff(id),
            ShellEvent::Problem(error) => {
                tracing::warn!("shell: {error}");
                return;
            }
            other => {
                tracing::debug!("shell: {other:?}");
                return;
            }
        };
        let _ = self.to_core.try_send(ToCore::Event(event));
    }

    fn end_session(&self) {
        let waited = wait_for_core(&self.to_core, ToCore::EndSession, END_SESSION_LIMIT);
        tracing::info!(
            "ready for the end of the session after {} ms",
            waited.as_millis()
        );
    }

    #[cfg(target_os = "linux")]
    fn cut_off(&self) {
        (self.finish)();
    }
}

/// Sends a request that core answers when done, and waits for the answer at most `limit`.
/// Returns how long it waited.
pub fn wait_for_core(
    to_core: &mpsc::Sender<ToCore>,
    request: fn(std::sync::mpsc::Sender<()>) -> ToCore,
    limit: Duration,
) -> Duration {
    let started = Instant::now();
    let (done, finished) = std::sync::mpsc::channel();
    if to_core.try_send(request(done)).is_ok() {
        let _ = finished.recv_timeout(limit);
    }
    started.elapsed()
}

/// Why a shortcut does not work and what helps, where the shell knows more than that another app
/// has it.
fn refusal(error: &ShellError) -> Option<String> {
    match error {
        #[cfg(target_os = "linux")]
        ShellError::System { what, detail } => {
            let mut detail = detail.chars();
            let first = detail.next()?.to_uppercase();
            Some(format!("{what}. {first}{}.", detail.as_str()))
        }
        _ => None,
    }
}

fn shell_result(result: farscreen_model::CommandResult) -> CommandResult {
    if result.ok {
        return CommandResult::ok();
    }
    let code = result.error_code.map_or("internal", |c| c.as_str());
    CommandResult::failed(code, result.error.unwrap_or_default())
}

/// The part of the state the tray needs, without writing the whole state as JSON.
pub fn tray_state(state: &AppState) -> TrayState {
    let source = |spec: &SourceSpec| {
        let (kind, id) = match spec {
            SourceSpec::Display { source_id, .. } => ("display", source_id.as_str()),
            SourceSpec::Window { source_id } => ("window", source_id.as_str()),
            SourceSpec::Audio => ("audio", ""),
            SourceSpec::Media => ("media", ""),
        };
        TraySource {
            kind: kind.into(),
            source_id: id.into(),
        }
    };
    TrayState {
        settings: TraySettings {
            theme: match state.settings.theme {
                Theme::Light => ThemeChoice::Light,
                Theme::Dark => ThemeChoice::Dark,
                Theme::System => ThemeChoice::System,
            },
        },
        selected_source: state.selected_source.as_ref().map(source),
        sources: (state.sources.iter())
            .map(|s| NamedSource {
                source_id: s.source_id.clone(),
                name: s.name.clone(),
            })
            .collect(),
        receivers: (state.receivers.iter())
            .map(|r| TrayReceiver {
                id: r.id.clone(),
                name: r.name.clone(),
                online: r.online,
                auth: r.auth.as_str().into(),
            })
            .collect(),
        sessions: (state.sessions.iter())
            .map(|s| TraySession {
                receiver_id: s.receiver_id.clone(),
                source: source(&s.source),
                state: s.state.as_str().into(),
            })
            .collect(),
        queue: TrayQueue {
            items: (state.queue.items.iter())
                .map(|i| TrayQueueItem {
                    id: i.id.clone(),
                    name: i.name.clone(),
                    title: i.title.clone(),
                })
                .collect(),
            current_id: state.queue.current_id.clone(),
        },
        update: state.update.as_ref().map(|u| TrayUpdate {
            status: u.status.as_str().into(),
            version: u.version.clone(),
            restart: u.restart == Some(true),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use farscreen_core::empty_state;
    use farscreen_core::testing::{receiver, screen};
    use farscreen_model::ReceiverFamily;

    /// The tray reads what the JSON would have given it.
    #[test]
    fn the_tray_state_equals_the_one_read_from_json() {
        let mut state = empty_state("1.2.3");
        state.receivers = vec![receiver("a", ReceiverFamily::Cast)];
        state.selected_source = Some(screen());
        let json = serde_json::to_string(&state).unwrap();
        assert_eq!(tray_state(&state), TrayState::from_json(&json).unwrap());
    }

    /// Only the Linux shell knows more than that the keys are taken.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_refused_shortcut_is_explained() {
        let error = ShellError::System {
            what: "the desktop was not asked for it yet",
            detail: "choose it once more in Settings".into(),
        };
        let text = "the desktop was not asked for it yet. Choose it once more in Settings.";
        assert_eq!(refusal(&error).as_deref(), Some(text));
        assert_eq!(refusal(&ShellError::Hotkey("F99".into())), None);
    }

    #[test]
    fn a_core_that_does_not_answer_is_waited_for_only_so_long() {
        let (to_core, mut queue) = mpsc::channel(4);
        let limit = Duration::from_millis(300);
        let waited = wait_for_core(&to_core, ToCore::EndSession, limit);
        assert!(waited >= limit && waited < limit * 3, "{waited:?}");
        assert!(matches!(queue.try_recv(), Ok(ToCore::EndSession(_))));
        // A full queue: no wait at all.
        let (full, _kept) = mpsc::channel(1);
        full.try_send(ToCore::Resume).unwrap();
        let waited = wait_for_core(&full, ToCore::Suspend, limit);
        assert!(waited < limit, "{waited:?}");
    }
}
