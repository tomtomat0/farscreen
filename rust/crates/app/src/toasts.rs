//! Which changes of the app state deserve a notification (`shell/toasts.ts`, `wording.ts`).

use farscreen_model::{AppState, AuthPromptKind, NoticeLevel, Receiver, SessionState, SourceSpec};
use std::collections::BTreeSet;

/// One notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toast {
    pub title: String,
    pub body: String,
}

/// What is sent, in plain words.
pub fn source_name(source: Option<&SourceSpec>, state: &AppState) -> String {
    let Some(source) = source else {
        return "nothing yet".into();
    };
    let (id, fallback) = match source {
        SourceSpec::Audio => return "computer sound".into(),
        SourceSpec::Media => {
            let current = state.queue.current_id.as_deref();
            let item = state.queue.items.iter().find(|i| Some(&*i.id) == current);
            return item.map_or_else(
                || "files".into(),
                |i| {
                    if i.title.is_empty() {
                        i.name.clone()
                    } else {
                        i.title.clone()
                    }
                },
            );
        }
        SourceSpec::Display { source_id, .. } => (source_id, "a screen"),
        SourceSpec::Window { source_id } => (source_id, "a window"),
    };
    let found = state.sources.iter().find(|s| &s.source_id == id);
    found.map_or_else(|| fallback.into(), |s| s.name.clone())
}

/// The name of a receiver, or "a device".
pub fn receiver_name(id: &str, receivers: &[Receiver]) -> String {
    let found = receivers.iter().find(|r| r.id == id);
    found.map_or_else(|| "a device".into(), |r| r.name.clone())
}

/// Feed every published state to [`next`](Self::next); it returns the notifications for what is
/// new since the one before. While the panel is on screen changes are noted silently, because
/// the panel shows them itself.
#[derive(Default)]
pub struct ToastFeed {
    sending: BTreeSet<String>,
    notices: BTreeSet<String>,
    prompt: Option<String>,
    primed: bool,
}

impl ToastFeed {
    /// The notifications for what is new in `state`.
    pub fn next(&mut self, state: &AppState, visible: bool) -> Vec<Toast> {
        let mut toasts = Vec::new();
        let active: Vec<_> = (state.sessions.iter())
            .filter(|s| s.state == SessionState::Active)
            .collect();
        for session in &active {
            if self.sending.contains(&session.receiver_id) {
                continue;
            }
            toasts.push(Toast {
                title: format!(
                    "Sending to {}",
                    receiver_name(&session.receiver_id, &state.receivers)
                ),
                body: format!("Now showing {}.", source_name(Some(&session.source), state)),
            });
        }
        // A session that only reconnects or pauses is still the same one.
        let still = (state.sessions.iter())
            .filter(|s| s.state != SessionState::Active && self.sending.contains(&s.receiver_id));
        self.sending = (active.iter().copied().chain(still))
            .map(|s| s.receiver_id.clone())
            .collect();

        for notice in &state.notices {
            if notice.level == NoticeLevel::Info || self.notices.contains(&notice.id) {
                continue;
            }
            let title = notice.receiver_id.as_deref().map_or_else(
                || "Farscreen".into(),
                |id| receiver_name(id, &state.receivers),
            );
            toasts.push(Toast {
                title,
                body: notice.text.clone(),
            });
        }
        self.notices = state.notices.iter().map(|n| n.id.clone()).collect();

        let prompt =
            (state.auth_prompt.as_ref()).map(|p| format!("{}:{}", p.receiver_id, p.kind.as_str()));
        if let Some(asked) = &state.auth_prompt
            && prompt != self.prompt
        {
            let name = receiver_name(&asked.receiver_id, &state.receivers);
            toasts.push(match asked.kind {
                AuthPromptKind::Pin => Toast {
                    title: format!("{name} shows a code"),
                    body: "Open Farscreen and type the code.".into(),
                },
                _ => Toast {
                    title: format!("{name} needs a password"),
                    body: "Open Farscreen and type the password.".into(),
                },
            });
        }
        self.prompt = prompt;

        let report = self.primed && !visible;
        self.primed = true;
        if report { toasts } else { Vec::new() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use farscreen_core::empty_state;
    use farscreen_core::testing::{receiver, screen};
    use farscreen_model::{
        AuthPrompt, CaptureSource, CaptureSourceKind, Notice, ReceiverFamily, Session,
    };

    fn named(id: &str, name: &str, online: bool) -> Receiver {
        let mut r = receiver(id, ReceiverFamily::Cast);
        r.name = name.into();
        r.online = online;
        r
    }

    fn session(receiver_id: &str, state: SessionState) -> Session {
        Session {
            id: format!("s-{receiver_id}"),
            receiver_id: receiver_id.into(),
            source: SourceSpec::Display {
                source_id: farscreen_core::testing::SCREEN.into(),
                display_id: None,
            },
            state,
            transport: None,
            latency: None,
            started_at: 0,
            error: None,
            error_code: None,
            stats: None,
            volume: Some(0.5),
            muted: false,
            with_sound: None,
        }
    }

    fn state(change: impl FnOnce(&mut AppState)) -> AppState {
        let mut state = empty_state("0.0.0");
        state.sources = vec![CaptureSource {
            kind: CaptureSourceKind::Display,
            source_id: farscreen_core::testing::SCREEN.into(),
            name: "Display 1".into(),
            display_id: None,
            width: None,
            height: None,
            primary: None,
            r#virtual: None,
            thumb_version: 1,
        }];
        state.selected_source = Some(screen());
        state.receivers = vec![
            named("a", "Living room", true),
            named("b", "R&B speaker", true),
            named("c", "Old box", false),
        ];
        change(&mut state);
        state
    }

    fn notice(id: &str, level: NoticeLevel, text: &str) -> Notice {
        Notice {
            id: id.into(),
            level,
            text: text.into(),
            receiver_id: None,
            at: 0,
        }
    }

    #[test]
    fn notifications_only_for_news_while_the_panel_is_hidden() {
        let mut feed = ToastFeed::default();
        let old = state(|s| s.notices = vec![notice("1", NoticeLevel::Error, "old")]);
        assert_eq!(feed.next(&old, false), [], "first snapshot is the baseline");
        let sending = state(|s| s.sessions = vec![session("a", SessionState::Active)]);
        assert_eq!(
            feed.next(&sending, false)[0].title,
            "Sending to Living room"
        );
        assert_eq!(feed.next(&sending, false)[..], []);
        let again = state(|s| s.sessions = vec![session("a", SessionState::Reconnecting)]);
        assert_eq!(feed.next(&again, false), []);
        assert_eq!(feed.next(&sending, false), [], "reconnected is not new");
        let prompt = state(|s| {
            s.auth_prompt = Some(AuthPrompt {
                receiver_id: "b".into(),
                kind: AuthPromptKind::Pin,
                error: None,
            })
        });
        assert_eq!(feed.next(&prompt, true), [], "seen in the panel");
        assert_eq!(feed.next(&prompt, false), []);
        let notices = state(|s| {
            s.notices = vec![
                notice("2", NoticeLevel::Info, "hi"),
                notice("3", NoticeLevel::Warning, "careful"),
            ]
        });
        assert_eq!(
            feed.next(&notices, false),
            [Toast {
                title: "Farscreen".into(),
                body: "careful".into()
            }]
        );
    }

    #[test]
    fn names_in_plain_words() {
        let s = state(|_| {});
        assert_eq!(source_name(Some(&screen()), &s), "Display 1");
        assert_eq!(source_name(Some(&SourceSpec::Audio), &s), "computer sound");
        assert_eq!(source_name(Some(&SourceSpec::Media), &s), "files");
        assert_eq!(source_name(None, &s), "nothing yet");
        let gone = SourceSpec::Window {
            source_id: "window:9:0".into(),
        };
        assert_eq!(source_name(Some(&gone), &s), "a window");
        assert_eq!(receiver_name("x", &s.receivers), "a device");
    }
}
