//! Small pieces of the wiring that can be tested on their own (`shell/helpers.ts`, `trust.ts`).

use bytes::Bytes;
use farscreen_core::{Events, Lease, SourcesService, Task};
use farscreen_model::{CaptureSource, ServerInfo, Session, SessionState, SourceSpec};
use std::cell::{Cell, RefCell};
use std::net::Ipv4Addr;
use std::rc::Rc;
use url::Url;

/// Hosts the app links to for help. Exact host names only.
pub const HELP_HOSTS: [&str; 8] = [
    "support.microsoft.com",
    "learn.microsoft.com",
    "ffmpeg.org",
    "www.ffmpeg.org",
    "www.gyan.dev",
    "github.com",
    "support.google.com",
    "support.apple.com",
];

/// The normalised URL when `url` may be opened in the default browser.
pub fn allowed_external_url(url: &str) -> Option<String> {
    if url.len() > 2048 {
        return None;
    }
    let parsed = Url::parse(url).ok()?;
    let plain = parsed.scheme() == "https"
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.port().is_none();
    let host = parsed.host_str()?;
    (plain && HELP_HOSTS.contains(&host)).then(|| parsed.to_string())
}

/// `SourcesService::set_watching` has one user, but the panel, the sessions and the phones all
/// want a say. Each gets a view of its own; sources are watched while any of them asks.
pub struct SharedWatching {
    sources: Rc<dyn SourcesService>,
    count: Cell<usize>,
}

impl SharedWatching {
    /// Shares `sources` between the parties that watch it.
    pub fn new(sources: Rc<dyn SourcesService>) -> Rc<Self> {
        Rc::new(Self {
            sources,
            count: Cell::new(0),
        })
    }

    /// A view for one more party.
    pub fn view(self: &Rc<Self>) -> Rc<WatchView> {
        Rc::new(WatchView {
            shared: self.clone(),
            watching: Cell::new(false),
        })
    }
}

/// The sources as one party sees them.
pub struct WatchView {
    shared: Rc<SharedWatching>,
    watching: Cell<bool>,
}

impl SourcesService for WatchView {
    fn list(&self) -> Vec<CaptureSource> {
        self.shared.sources.list()
    }

    fn refresh(&self) -> Task<Vec<CaptureSource>> {
        self.shared.sources.refresh()
    }

    fn thumbnail(&self, source_id: &str) -> Option<Bytes> {
        self.shared.sources.thumbnail(source_id)
    }

    fn set_watching(&self, watching: bool) {
        if self.watching.replace(watching) == watching {
            return;
        }
        let count = &self.shared.count;
        let before = count.get();
        count.set(if watching { before + 1 } else { before - 1 });
        if (before > 0) != (count.get() > 0) {
            self.shared.sources.set_watching(count.get() > 0);
        }
    }

    fn events(&self) -> &Events<()> {
        self.shared.sources.events()
    }
}

impl Drop for WatchView {
    fn drop(&mut self) {
        self.set_watching(false);
    }
}

/// Starts a power request; `true` also keeps the display on. Dropping the lease ends it.
pub type PowerRequest = Box<dyn Fn(bool) -> Lease>;

/// Keeps the computer awake only while something is sent and the setting allows it.
pub struct KeepAwake {
    request: PowerRequest,
    active: RefCell<Option<(bool, Lease)>>,
}

impl KeepAwake {
    /// Asks for power requests with `request`.
    pub fn new(request: PowerRequest) -> Self {
        Self {
            request,
            active: RefCell::default(),
        }
    }

    /// Call after every change of the sessions and of the setting.
    pub fn update(&self, sessions: &[Session], keep_awake: bool) {
        let live: Vec<&Session> = sessions
            .iter()
            .filter(|s| keep_awake && s.state != SessionState::Error)
            .collect();
        // A sleeping display stops screen capture; sound and files only need the computer.
        let display = live.iter().any(|s| {
            matches!(
                s.source,
                SourceSpec::Display { .. } | SourceSpec::Window { .. }
            )
        });
        let wanted = (!live.is_empty()).then_some(display);
        if self.active.borrow().as_ref().map(|a| a.0) == wanted {
            return;
        }
        // The new request comes before the old one ends, so there is no gap.
        let next = wanted.map(|display| (display, (self.request)(display)));
        let previous = self.active.replace(next);
        drop(previous);
    }

    /// Ends the request, at shutdown.
    pub fn stop(&self) {
        drop(self.active.take());
    }
}

/// The part of `AppState.server` that app owns. Remote fills the pairing link, its code and
/// the local key; without a running server there is no link.
pub fn fill_server_info(
    server: &mut ServerInfo,
    port: u16,
    addresses: &[Ipv4Addr],
    firewall_blocked: bool,
) {
    let running = port > 0;
    server.port = port;
    server.base_urls = if running {
        addresses
            .iter()
            .map(|a| format!("http://{a}:{port}"))
            .collect()
    } else {
        Vec::new()
    };
    server.receiver_url = server
        .base_urls
        .first()
        .map(|u| format!("{u}/"))
        .unwrap_or_default();
    if !running {
        server.remote_url.clear();
    }
    server.firewall_blocked = running && firewall_blocked;
}

#[cfg(test)]
mod tests {
    use super::*;
    use farscreen_model::{ServerInfo, SessionState};
    use std::future::ready;

    /// Records every call of `set_watching`.
    #[derive(Default)]
    struct Recorder {
        calls: RefCell<Vec<bool>>,
        events: Events<()>,
    }

    impl SourcesService for Recorder {
        fn list(&self) -> Vec<CaptureSource> {
            Vec::new()
        }
        fn refresh(&self) -> Task<Vec<CaptureSource>> {
            Box::pin(ready(Vec::new()))
        }
        fn thumbnail(&self, _: &str) -> Option<Bytes> {
            None
        }
        fn set_watching(&self, watching: bool) {
            self.calls.borrow_mut().push(watching);
        }
        fn events(&self) -> &Events<()> {
            &self.events
        }
    }

    #[test]
    fn only_help_hosts_over_https_are_opened() {
        assert_eq!(
            allowed_external_url("https://ffmpeg.org/download.html").as_deref(),
            Some("https://ffmpeg.org/download.html")
        );
        for bad in [
            "http://ffmpeg.org/",
            "https://evil.example/",
            "https://ffmpeg.org@evil.example/",
            "https://user@ffmpeg.org/",
            "https://ffmpeg.org.evil.example/",
            "https://ffmpeg.org:8443/",
            "file:///C:/Windows/System32/calc.exe",
            "ms-settings:display",
            "javascript:alert(1)",
            "",
        ] {
            assert_eq!(allowed_external_url(bad), None, "{bad}");
        }
        let long = format!("https://github.com/{}", "a".repeat(2048));
        assert_eq!(allowed_external_url(&long), None);
    }

    #[test]
    fn sources_are_watched_while_anybody_wants_it() {
        let fake = Rc::new(Recorder::default());
        let shared = SharedWatching::new(fake.clone());
        let (panel, remote) = (shared.view(), shared.view());
        panel.set_watching(true);
        remote.set_watching(true);
        remote.set_watching(false);
        assert_eq!(*fake.calls.borrow(), [true]);
        panel.set_watching(false);
        panel.set_watching(false);
        assert_eq!(*fake.calls.borrow(), [true, false]);
        // A party that goes away stops watching.
        let phone = shared.view();
        phone.set_watching(true);
        drop(phone);
        assert_eq!(*fake.calls.borrow(), [true, false, true, false]);
    }

    fn session(receiver_id: &str, source: SourceSpec, state: SessionState) -> Session {
        Session {
            id: format!("s-{receiver_id}"),
            receiver_id: receiver_id.into(),
            source,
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

    #[test]
    fn keep_awake_follows_sessions_and_the_setting() {
        let log = Rc::new(RefCell::new(Vec::<String>::new()));
        let next = Rc::new(Cell::new(0));
        let awake = KeepAwake::new(Box::new({
            let log = log.clone();
            move |display| {
                next.set(next.get() + 1);
                let id = next.get();
                let kind = if display {
                    "prevent-display-sleep"
                } else {
                    "prevent-app-suspension"
                };
                log.borrow_mut().push(kind.into());
                let log = log.clone();
                Lease::new(move || log.borrow_mut().push(format!("stop {id}")))
            }
        }));
        let screen = || SourceSpec::Display {
            source_id: "screen:0:0".into(),
            display_id: None,
        };
        let active = SessionState::Active;
        awake.update(&[], true);
        awake.update(&[session("a", screen(), SessionState::Error)], true);
        assert!(log.borrow().is_empty());
        awake.update(&[session("a", screen(), active)], true);
        let two = [
            session("a", screen(), active),
            session("b", screen(), active),
        ];
        awake.update(&two, true);
        awake.update(&[session("a", SourceSpec::Audio, active)], true);
        awake.update(&[session("a", SourceSpec::Audio, active)], false);
        awake.stop();
        assert_eq!(
            *log.borrow(),
            [
                "prevent-display-sleep",
                "prevent-app-suspension",
                "stop 1",
                "stop 2"
            ]
        );
    }

    #[test]
    fn server_info() {
        let mut info = ServerInfo {
            port: 0,
            base_urls: Vec::new(),
            receiver_url: String::new(),
            remote_url: "http://10.0.0.2:4747/remote#k=x".into(),
            remote_code: "123456".into(),
            local_key: "k".into(),
            firewall_blocked: false,
            firewall_unread: None,
        };
        let addresses = [Ipv4Addr::new(10, 0, 0, 2), Ipv4Addr::new(192, 168, 56, 1)];
        fill_server_info(&mut info, 4747, &addresses, true);
        assert_eq!(info.receiver_url, "http://10.0.0.2:4747/");
        assert_eq!(info.base_urls.len(), 2);
        assert!(info.firewall_blocked);
        assert_eq!(info.remote_code, "123456");
        fill_server_info(&mut info, 0, &addresses[..1], true);
        assert_eq!(
            (
                info.receiver_url.as_str(),
                info.remote_url.as_str(),
                info.firewall_blocked
            ),
            ("", "", false)
        );
    }
}
