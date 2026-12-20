//! Pages announce themselves over the WebSocket hub; each one becomes a receiver
//! `browser:<hash of deviceId>` while it is open.
//!
//! The device id is a secret the page keeps in its own storage: whoever presents it while the page
//! is away takes its place. So it never leaves this driver; receiver ids (which phones and the
//! panel see) carry a hash of it. A second connection that presents the id of a page that still
//! answers is turned away, whoever sends it.

use crate::connection::Conn;
use crate::device::{Challenge, Client, Device, Services, Volume};
use crate::formats::browser_media_support;
use aws_lc_rs::digest::{SHA256, digest};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use farscreen_core::{
    BaseDeps, ConnectionEvent, EventStream, HttpService, Lease, LiveFormat, LiveLimits,
    MediaSupport, NetworkInfo, Opened, ReceiverConnection, ReceiverDraft, ReceiverDriver,
    ReceiverPage, ReceiverRegistry, Result, StoredCredential, Task, Want, WebHub, spawn_logged,
    spawn_scoped,
};
use farscreen_model::{
    BYE_DUPLICATE, BYE_SHUTDOWN, DiscoverySource, ErrorCode, FarscreenError, LatencyClass,
    MediaItem, Receiver, ReceiverAuth, ReceiverCapabilities, ReceiverFamily, ReceiverHello,
    ReceiverKind, ReceiverPageCaps, ReceiverToServer, ServerToReceiver, SettingsKey,
    WEB_PROTOCOL_VERSION,
};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::rc::{Rc, Weak};
use std::time::Duration;
use tokio::sync::oneshot;

/// The registry, which discovery makes after the drivers. `None` until it exists.
pub type RegistryRef = Rc<dyn Fn() -> Option<Rc<dyn ReceiverRegistry>>>;

/// What the browser driver is made with.
#[derive(Clone)]
pub struct BrowserDeps {
    pub base: BaseDeps,
    /// Our addresses, to tell our own URLs from others.
    pub net: Rc<dyn NetworkInfo>,
    /// Its port, for the same reason.
    pub http: Rc<dyn HttpService>,
    /// The driver takes its receiver pages.
    pub hub: Rc<dyn WebHub>,
    /// Pages are announced there themselves; they are not discovered.
    pub registry: RegistryRef,
}

/// How long pages get for what.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BrowserTimings {
    /// How long a receiver stays online without its page (reload, Wi-Fi hiccup).
    pub grace: Duration,
    /// How long a connected page has to prove it is alive when its id shows up a second time.
    pub challenge: Duration,
    /// How long a returning page has to say that it still plays before the content is sent again.
    pub resume: Duration,
}

impl Default for BrowserTimings {
    fn default() -> Self {
        Self {
            grace: Duration::from_millis(8000),
            challenge: Duration::from_millis(2000),
            resume: Duration::from_millis(800),
        }
    }
}

/// Pages known at once (open or within their grace period), per address and in total. Anyone on
/// the network can say hello with made-up ids; every new one becomes a receiver in the list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BrowserLimits {
    /// Pages known at once from one address.
    pub devices_per_address: usize,
    /// Pages known at once in total.
    pub devices: usize,
}

impl Default for BrowserLimits {
    fn default() -> Self {
        Self {
            devices_per_address: 6,
            devices: 48,
        }
    }
}

const TOO_MANY: &str =
    "Too many screens are connected to Farscreen right now. Close one and try again.";

/// Receiver id of a page. The device id is the page's secret and must not be derivable from it.
pub fn browser_receiver_id(device_id: &str) -> String {
    let hash = digest(
        &SHA256,
        format!("farscreen-receiver:{device_id}").as_bytes(),
    );
    let mut text = URL_SAFE_NO_PAD.encode(hash.as_ref());
    text.truncate(22);
    format!("browser:{text}")
}

/// The kind of device by its user agent, for the icon only.
pub fn guess_kind(user_agent: &str) -> ReceiverKind {
    let ua = user_agent.to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| ua.contains(w));
    let tv_words = [
        "smarttv",
        "smart-tv",
        "web0s",
        "webos",
        "tizen",
        "bravia",
        "googletv",
        "android tv",
        "hbbtv",
        "crkey",
        "viera",
        "netcast",
        "roku",
        "playstation",
        "xbox",
    ];
    if has(&tv_words) || has_aft_model(&ua) || has_word(&ua, "tv") {
        return ReceiverKind::Tv;
    }
    if has(&["iphone", "ipad", "android", "mobile"]) {
        return ReceiverKind::Phone;
    }
    if has(&["windows nt", "macintosh", "x11", "cros"]) {
        return ReceiverKind::Computer;
    }
    ReceiverKind::Browser
}

/// Amazon Fire TV models: "aft" and a letter.
fn has_aft_model(ua: &str) -> bool {
    ua.match_indices("aft")
        .any(|(at, _)| ua[at + 3..].starts_with(|c: char| c.is_ascii_lowercase()))
}

/// `word` with no letter, digit or underscore on either side.
fn has_word(text: &str, word: &str) -> bool {
    let is_word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    text.match_indices(word).any(|(at, _)| {
        let before = text[..at].chars().next_back().is_none_or(|c| !is_word(c));
        let after = text[at + word.len()..]
            .chars()
            .next()
            .is_none_or(|c| !is_word(c));
        before && after
    })
}

fn read_caps(receiver: &Receiver) -> ReceiverPageCaps {
    let caps = receiver.meta.get("caps");
    let caps = caps.and_then(|text| serde_json::from_str(text).ok());
    caps.unwrap_or(ReceiverPageCaps {
        webrtc: false,
        mse: false,
        rtc_video_codecs: Vec::new(),
        playable: Vec::new(),
        screen_width: 0,
        screen_height: 0,
    })
}

/// Driver for devices that opened our receiver page.
pub struct BrowserDriver {
    inner: Rc<Driver>,
}

impl BrowserDriver {
    /// Takes the receiver pages of the hub. Must run inside the core runtime.
    pub fn new(deps: BrowserDeps) -> Rc<Self> {
        Self::with_options(deps, BrowserTimings::default(), BrowserLimits::default())
    }

    /// Like [`new`](Self::new), with other times and limits.
    pub fn with_options(
        deps: BrowserDeps,
        timings: BrowserTimings,
        limits: BrowserLimits,
    ) -> Rc<Self> {
        let services = Services {
            net: deps.net.clone(),
            http: deps.http.clone(),
            clock: deps.base.clock.clone(),
        };
        let inner = Rc::new_cyclic(|me| Driver {
            me: me.clone(),
            base: deps.base.clone(),
            registry: deps.registry.clone(),
            services,
            timings,
            limits,
            devices: RefCell::default(),
            disposed: Cell::new(false),
            counter: Cell::new(0),
            settings_task: RefCell::new(None),
            pages_task: RefCell::new(None),
        });
        match deps.hub.receivers() {
            Some(pages) => {
                let task = spawn_scoped("browser pages", greet_pages(inner.me.clone(), pages));
                *inner.pages_task.borrow_mut() = Some(task);
            }
            None => tracing::error!("somebody else took the receiver pages of the hub"),
        }
        let mut changes = deps.base.store.events().subscribe();
        let me = inner.me.clone();
        let task = spawn_scoped("browser host name", async move {
            while let Some(change) = changes.recv().await {
                if !change.changed.contains(&SettingsKey::DeviceName) {
                    continue;
                }
                let Some(driver) = me.upgrade() else { break };
                driver.welcome_all();
            }
            Ok(())
        });
        *inner.settings_task.borrow_mut() = Some(task);
        Rc::new(Self { inner })
    }
}

impl Drop for BrowserDriver {
    fn drop(&mut self) {
        self.inner.dispose();
    }
}

impl ReceiverDriver for BrowserDriver {
    fn family(&self) -> ReceiverFamily {
        ReceiverFamily::Browser
    }

    fn live_formats(&self, receiver: &Receiver, want: Want) -> Vec<LiveFormat> {
        if read_caps(receiver).webrtc && (want.video || want.audio) {
            vec![LiveFormat::WebRtc]
        } else {
            Vec::new()
        }
    }

    fn live_limits(&self, receiver: &Receiver) -> Option<LiveLimits> {
        let caps = read_caps(receiver);
        let tv = receiver.kind == ReceiverKind::Tv;
        // Browsers on TVs report odd sizes (960x540 is common), so never go below Full HD.
        let large = caps.screen_width.max(caps.screen_height) > 2000 && !tv;
        Some(if large {
            LiveLimits {
                max_width: 3840,
                max_height: 2160,
                max_fps: 60,
                max_video_kbps: 30_000,
            }
        } else {
            LiveLimits {
                max_width: 1920,
                max_height: 1080,
                max_fps: 60,
                max_video_kbps: if tv { 12_000 } else { 20_000 },
            }
        })
    }

    fn media_support(&self, receiver: &Receiver, item: &MediaItem) -> MediaSupport {
        browser_media_support(&receiver.name, &read_caps(receiver).playable, item)
    }

    fn connect(
        &self,
        receiver: Receiver,
        _credential: Option<StoredCredential>,
    ) -> Task<Result<Opened<dyn ReceiverConnection, ConnectionEvent>>> {
        let driver = self.inner.clone();
        Box::pin(connect(driver, receiver))
    }

    fn dispose(&self) {
        self.inner.dispose();
    }
}

struct Driver {
    me: Weak<Driver>,
    base: BaseDeps,
    registry: RegistryRef,
    services: Services,
    timings: BrowserTimings,
    limits: BrowserLimits,
    /// By device id, the page's secret.
    devices: RefCell<HashMap<String, Rc<Device>>>,
    disposed: Cell<bool>,
    /// For generations of sockets and tokens of challenges.
    counter: Cell<u64>,
    settings_task: RefCell<Option<Lease>>,
    pages_task: RefCell<Option<Lease>>,
}

/// Hands every page that says hello to the driver, in order.
async fn greet_pages(
    driver: Weak<Driver>,
    mut pages: EventStream<(ReceiverHello, ReceiverPage)>,
) -> Result<()> {
    while let Some((hello, page)) = pages.recv().await {
        let Some(driver) = driver.upgrade() else {
            break;
        };
        driver.greet(hello, page);
    }
    Ok(())
}

/// Reads what one socket of a page sends, until it is gone.
async fn read_page(
    driver: Weak<Driver>,
    device: Weak<Device>,
    generation: u64,
    mut incoming: EventStream<ReceiverToServer>,
) -> Result<()> {
    while let Some(message) = incoming.recv().await {
        let (Some(driver), Some(device)) = (driver.upgrade(), device.upgrade()) else {
            return Ok(());
        };
        driver.receive(&device, generation, message);
    }
    if let (Some(driver), Some(device)) = (driver.upgrade(), device.upgrade()) {
        driver.detach(&device, generation);
    }
    Ok(())
}

/// The open page has `limit` to answer a ping, or it loses its place to `newcomer`.
async fn run_challenge(
    driver: Weak<Driver>,
    device: Rc<Device>,
    hello: ReceiverHello,
    mut newcomer: ReceiverPage,
    mut decided: oneshot::Receiver<bool>,
    token: u64,
    limit: Duration,
) -> Result<()> {
    let timer = tokio::time::sleep(limit);
    tokio::pin!(timer);
    let accept = loop {
        tokio::select! {
            () = &mut timer => break true,
            decision = &mut decided => break decision.unwrap_or(false),
            message = newcomer.incoming.recv() => {
                // What the newcomer says before it is let in is not read, as before.
                if message.is_none() {
                    break false;
                }
            }
        }
    };
    let mut challenge = device.challenge.borrow_mut();
    if challenge.as_ref().is_some_and(|c| c.token == token) {
        *challenge = None;
    }
    drop(challenge);
    if !newcomer.out.is_open() {
        return Ok(());
    }
    let driver = driver.upgrade().filter(|d| !d.disposed.get());
    let Some(driver) = driver.filter(|_| accept) else {
        newcomer.out.close(BYE_DUPLICATE);
        return Ok(());
    };
    if let Some(current) = device.out().filter(|out| out.is_open()) {
        current.close("This screen was opened again elsewhere.");
    }
    driver.attach(hello, newcomer);
    Ok(())
}

/// Opens a connection to the page of `receiver`, waiting for it while it is away.
async fn connect(
    driver: Rc<Driver>,
    receiver: Receiver,
) -> Result<Opened<dyn ReceiverConnection, ConnectionEvent>> {
    let gone = || {
        let name = &receiver.name;
        let text = format!("{name} is not connected. Open the Farscreen page on it again.");
        FarscreenError::new(ErrorCode::Unreachable, text)
    };
    let device = driver
        .devices
        .borrow()
        .values()
        .find(|d| d.receiver_id == receiver.id)
        .cloned();
    let device = device.filter(|_| !driver.disposed.get()).ok_or_else(gone)?;
    if !device.connected() {
        let (back, comes_back) = oneshot::channel();
        device.waiting.borrow_mut().push(back);
        let back = comes_back.await.unwrap_or(false);
        if !back || !device.connected() {
            return Err(gone());
        }
    }
    if let Some(old) = device.connection() {
        old.close_now();
    }
    let (conn, opened) = Conn::open(device.clone(), driver.timings.resume);
    *device.connection.borrow_mut() = Some(conn);
    Ok(opened)
}

impl Driver {
    fn next(&self) -> u64 {
        self.counter.set(self.counter.get() + 1);
        self.counter.get()
    }

    fn device(&self, device_id: &str) -> Option<Rc<Device>> {
        self.devices.borrow().get(device_id).cloned()
    }

    fn dispose(&self) {
        if self.disposed.replace(true) {
            return;
        }
        let settings = self.settings_task.borrow_mut().take();
        drop(settings);
        let all: Vec<_> = self.devices.borrow().values().cloned().collect();
        for device in all {
            self.forget(&device);
        }
    }

    // ---- pages coming and going ------------------------------------------------------------------

    fn greet(&self, hello: ReceiverHello, page: ReceiverPage) {
        if self.disposed.get() {
            page.out.close(BYE_SHUTDOWN);
            return;
        }
        match self.device(&hello.device_id) {
            // A decision is still to be carried out: the newcomer of it goes first.
            Some(device) if device.challenge.borrow().is_some() => page.out.close(BYE_DUPLICATE),
            Some(device) if device.connected() => self.challenge(device, hello, page),
            _ => self.attach(hello, page),
        }
    }

    /// The id is connected already. Usually a second tab, sometimes a page that came back before
    /// its dead socket was noticed, possibly someone else who learned the id: the one that answers
    /// wins.
    fn challenge(&self, device: Rc<Device>, hello: ReceiverHello, newcomer: ReceiverPage) {
        let token = self.next();
        let (decide, decided) = oneshot::channel();
        *device.challenge.borrow_mut() = Some(Challenge {
            decide: Some(decide),
            token,
        });
        let limit = self.timings.challenge;
        let run = run_challenge(
            self.me.clone(),
            device.clone(),
            hello,
            newcomer,
            decided,
            token,
            limit,
        );
        spawn_logged("browser page challenge", run);
        device.send(ServerToReceiver::Ping);
    }

    fn attach(&self, hello: ReceiverHello, page: ReceiverPage) {
        let device = match self.device(&hello.device_id) {
            Some(device) => device,
            None => {
                // Only new ids are limited: a page that is known may always come back.
                let (all, here) = {
                    let devices = self.devices.borrow();
                    let here = devices
                        .values()
                        .filter(|d| d.address.get() == Some(page.remote));
                    (devices.len(), here.count())
                };
                if all >= self.limits.devices || here >= self.limits.devices_per_address {
                    let remote = page.remote;
                    tracing::warn!("refused a new receiver page from {remote}: too many pages");
                    page.out.close(TOO_MANY);
                    return;
                }
                let id = browser_receiver_id(&hello.device_id);
                let device = Rc::new(Device::new(&hello, id, self.services.clone()));
                let mut devices = self.devices.borrow_mut();
                devices.insert(device.id.clone(), device.clone());
                device
            }
        };
        let grace = device.grace.borrow_mut().take();
        drop(grace);
        let generation = self.next();
        let ReceiverPage {
            out,
            incoming,
            remote,
            user_agent,
            ..
        } = page;
        let reader = read_page(
            self.me.clone(),
            Rc::downgrade(&device),
            generation,
            incoming,
        );
        let client = Client {
            generation,
            out: out.clone(),
            reader: spawn_scoped("browser page", reader),
        };
        let old = device.client.borrow_mut().replace(client);
        drop(old);
        device.address.set(Some(remote));
        device.set_name(hello.name);
        *device.caps.borrow_mut() = hello.caps;
        *device.user_agent.borrow_mut() = if hello.user_agent.is_empty() {
            user_agent
        } else {
            hello.user_agent
        };
        self.announce(&device);
        let connection = device.connection();
        // Before the welcome: the page reports its volume on welcome, and that report must
        // already carry a change made while it was away, or it would undo that change here.
        if let Some(connection) = &connection {
            connection.send_due_volume();
        }
        out.send(self.welcome(&device));
        match &connection {
            Some(connection) => connection.reattached(),
            None => out.send(ServerToReceiver::Idle),
        }
        let name = device.name();
        tracing::info!("\"{name}\" ({remote}) is open");
        let waiting = std::mem::take(&mut *device.waiting.borrow_mut());
        for back in waiting {
            let _ = back.send(true);
        }
    }

    fn detach(&self, device: &Rc<Device>, generation: u64) {
        if device.generation() != Some(generation) {
            return;
        }
        let client = device.client.borrow_mut().take();
        if let Some(client) = client {
            client.reader.keep(); // the reader calls this and ends by itself
        }
        if self.disposed.get() {
            return;
        }
        if let Some(connection) = device.connection() {
            connection.interrupted();
        }
        let (me, weak, grace) = (self.me.clone(), Rc::downgrade(device), self.timings.grace);
        let timer = spawn_scoped("browser page grace", async move {
            tokio::time::sleep(grace).await;
            if let (Some(driver), Some(device)) = (me.upgrade(), weak.upgrade()) {
                driver.grace_over(&device);
            }
            Ok(())
        });
        *device.grace.borrow_mut() = Some(timer);
        // The open page closed during a challenge: the newcomer comes in at once.
        decide(device, true);
    }

    fn grace_over(&self, device: &Rc<Device>) {
        let timer = device.grace.borrow_mut().take();
        if let Some(timer) = timer {
            timer.keep(); // this runs in that task
        }
        let name = device.name();
        tracing::info!("\"{name}\" is gone");
        self.forget(device);
        if let Some(registry) = (self.registry)() {
            registry.mark_offline(&device.receiver_id);
        }
    }

    fn forget(&self, device: &Rc<Device>) {
        let grace = device.grace.borrow_mut().take();
        drop(grace);
        let mut devices = self.devices.borrow_mut();
        if devices
            .get(&device.id)
            .is_some_and(|d| Rc::ptr_eq(d, device))
        {
            devices.remove(&device.id);
        }
        drop(devices);
        if let Some(connection) = device.connection() {
            connection.lost();
        }
        let waiting = std::mem::take(&mut *device.waiting.borrow_mut());
        for back in waiting {
            let _ = back.send(false);
        }
        decide(device, false);
    }

    fn receive(&self, device: &Rc<Device>, generation: u64, message: ReceiverToServer) {
        if device.generation() != Some(generation) {
            return;
        }
        // Any message proves that the open page is alive.
        decide(device, false);
        match message {
            ReceiverToServer::Rename { name } => {
                if name != device.name() {
                    device.set_name(name);
                    self.announce(device);
                }
            }
            ReceiverToServer::Hello(_) | ReceiverToServer::Pong => {}
            message => {
                if let ReceiverToServer::Volume { level, muted } = message {
                    if !level.is_finite() {
                        return;
                    }
                    device.set_volume(Volume { level, muted });
                }
                if let Some(connection) = device.connection() {
                    connection.handle(message);
                }
            }
        }
    }

    fn welcome(&self, device: &Device) -> ServerToReceiver {
        ServerToReceiver::Welcome {
            v: WEB_PROTOCOL_VERSION,
            host_name: self.base.device_name(),
            receiver_id: device.receiver_id.clone(),
        }
    }

    fn welcome_all(&self) {
        let all: Vec<_> = self.devices.borrow().values().cloned().collect();
        for device in all {
            device.send(self.welcome(&device));
        }
    }

    fn announce(&self, device: &Device) {
        let caps = device.caps.borrow().clone();
        let video = caps.playable.iter().any(|p| p.starts_with("video/"));
        let audio = caps.playable.iter().any(|p| p.starts_with("audio/"));
        let capabilities = ReceiverCapabilities {
            live_video: caps.webrtc,
            live_audio: caps.webrtc,
            media_video: video,
            media_audio: audio,
            images: true,
            volume: true,
            live_latency: LatencyClass::Realtime,
            // <track> elements on the receiver page.
            subtitles: Some(video),
        };
        let note = (!caps.webrtc)
            .then(|| "This browser can play files but cannot show a live screen.".to_owned());
        let mut meta = BTreeMap::new();
        match serde_json::to_string(&caps) {
            Ok(text) => drop(meta.insert("caps".to_owned(), text)),
            Err(error) => tracing::error!("cannot write the abilities of a page: {error}"),
        }
        let draft = ReceiverDraft {
            id: device.receiver_id.clone(),
            family: ReceiverFamily::Browser,
            name: device.name(),
            kind: guess_kind(&device.user_agent.borrow()),
            model: None,
            manufacturer: None,
            host: String::new(),
            port: 0,
            capabilities,
            auth: ReceiverAuth::None,
            note,
            meta,
        };
        match (self.registry)() {
            Some(registry) => drop(registry.upsert(draft, DiscoverySource::Web)),
            None => tracing::warn!("a receiver page came before the list of receivers existed"),
        }
    }
}

/// Carries out a challenge's decision, if one is still to be made.
fn decide(device: &Device, accept: bool) {
    let mut challenge = device.challenge.borrow_mut();
    let decide = challenge.as_mut().and_then(|c| c.decide.take());
    drop(challenge);
    if let Some(decide) = decide {
        let _ = decide.send(accept);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guesses_the_kind_of_device() {
        let tv = "Mozilla/5.0 (Linux; Android 9; AFTMM) AppleWebKit Silk/108";
        assert_eq!(guess_kind(tv), ReceiverKind::Tv);
        let phone = "Mozilla/5.0 (iPhone; CPU iPhone OS 17_0)";
        assert_eq!(guess_kind(phone), ReceiverKind::Phone);
        let computer = "Mozilla/5.0 (Windows NT 10.0; Win64; x64)";
        assert_eq!(guess_kind(computer), ReceiverKind::Computer);
        assert_eq!(
            guess_kind("Mozilla/5.0 (SMART-TV; Tizen)"),
            ReceiverKind::Tv
        );
        assert_eq!(guess_kind("Something TV/1.0"), ReceiverKind::Tv);
        assert_eq!(guess_kind("tvOSlike"), ReceiverKind::Browser);
        assert_eq!(guess_kind("Lynx"), ReceiverKind::Browser);
    }

    #[test]
    fn receiver_ids_hide_the_device_id() {
        let id = browser_receiver_id("device-0123456789abcdef");
        assert!(id.starts_with("browser:"));
        assert_eq!(id.len(), "browser:".len() + 22);
        assert!(!id.contains("device"));
        // The same as the TypeScript made, so pages keep their receiver id.
        assert_eq!(id, "browser:HaEzbnZppEoQB9qHk8unwk");
    }
}
