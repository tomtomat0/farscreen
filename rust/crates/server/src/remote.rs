//! Phone remote: pairs phones, pushes them a reduced copy of the app state, relays their commands
//! and serves the pictures they show. Port of `server/remote.ts`.
//!
//! Everything a phone sends is hostile: the hub limits sizes and rates and validates messages,
//! [`Pairing`] throttles codes, and here the number of phones and of running commands is capped.
//! The state a phone sees and the error of a command pass through [`projection`]. Pongs the hub
//! passes on are ignored. `SourcesService::set_watching` is not called here: app counts who looks
//! (ARCHITECTURE 3.3) and learns of phones from `AppState::remotes`.

#[path = "remote_projection.rs"]
mod projection;

use crate::files::text_reply;
use crate::origin::is_loopback;
use crate::pairing::{CodeResult, Pairing};
use farscreen_core::{
    BaseDeps, Body, EngineClient, HttpReply, HttpRequest, HttpService, Lease, NetworkInfo,
    PreviewReady, RemotePage, SourcesService, Task, WebHub, WebOut,
    ids::{random_id, safe_equal},
    spawn_scoped,
};
use farscreen_model::{
    Command, CommandOrigin, CommandResult, CommandType, ErrorCode, RemoteHello, RemoteState,
    RemoteToServer, ServerToRemote, WEB_PROTOCOL_VERSION, validate::is_source_id,
};
use futures_util::{StreamExt, stream::FuturesUnordered};
use http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::future::{pending, ready};
use std::net::Ipv4Addr;
use std::rc::{Rc, Weak};
use std::time::Duration;

const MAX_REMOTES: usize = 16;
/// Commands of one phone that may run at the same time; input counts apart.
const MAX_PENDING: usize = 24;
/// Not limited in the TypeScript; bounded here by the hub's burst of 500 messages.
const MAX_PENDING_INPUT: usize = 500;
const PREVIEW_INTERVAL: Duration = Duration::from_secs(1);
const PREVIEW_WIDTH: u32 = 480;
const THUMB: &str = "/api/thumb/";
const PREVIEW: &str = "/api/preview/";
const DISABLED: &str = "The phone remote was switched off.";
const CLOSING: &str = "Farscreen is closing.";
const BUSY: &str = "The computer is still busy with earlier requests.";
const KEY_ESCAPE: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'_');

/// Services used by the phone remote on the core thread.
pub struct RemoteDeps {
    /// State, settings, commands and desktop identity.
    pub base: BaseDeps,
    /// Addresses advertised in the desktop pairing link.
    pub net: Rc<dyn NetworkInfo>,
    /// Picture routes and the port used in the pairing link.
    pub http: Rc<dyn HttpService>,
    /// The checked stream of new phone connections.
    pub hub: Rc<dyn WebHub>,
    /// The live preview producer.
    pub engine: Rc<dyn EngineClient>,
    /// Thumbnail lookup for desktop windows and phones.
    pub sources: Rc<dyn SourcesService>,
}

/// Pairing information shown on the desktop.
pub struct PairingInfo {
    /// Remote page URL with the QR key in its fragment.
    pub url: String,
    /// Six-digit one-time code.
    pub code: String,
}

struct Phone {
    out: Rc<dyn WebOut<ServerToRemote>>,
    previews: Vec<String>,
    _task: Lease,
}

/// Pairs phones and relays projected state, previews and allowed commands.
pub struct RemoteService {
    me: Weak<Self>,
    deps: RemoteDeps,
    local_key: String,
    pairing: Pairing,
    showing_code: RefCell<Vec<CommandOrigin>>,
    phones: RefCell<BTreeMap<u64, Phone>>,
    next_phone: Cell<u64>,
    preview_sources: RefCell<Vec<String>>,
    last_state: RefCell<Option<RemoteState>>,
    closed: Cell<bool>,
    leases: RefCell<Vec<Lease>>,
}

impl RemoteService {
    /// Takes the hub's phone stream and registers desktop commands and picture routes.
    pub fn new(deps: RemoteDeps) -> Rc<Self> {
        let pairing = Pairing::new(deps.base.store.clone(), deps.base.clock.clone());
        let service = Rc::new_cyclic(|me| Self {
            me: me.clone(),
            deps,
            local_key: random_id(24),
            pairing,
            showing_code: RefCell::default(),
            phones: RefCell::default(),
            next_phone: Cell::new(0),
            preview_sources: RefCell::default(),
            last_state: RefCell::default(),
            closed: Cell::new(false),
            leases: RefCell::default(),
        });
        service.register();
        service.listen();
        service
    }

    /// Number of authenticated phones currently connected.
    pub fn connected(&self) -> u32 {
        self.phones.borrow().len() as u32
    }

    /// This run's secret for the desktop's loopback picture requests.
    pub fn local_key(&self) -> String {
        self.local_key.clone()
    }

    /// Current link and code for the desktop pairing card. The key travels in the URL fragment,
    /// which browsers never send over the network.
    pub fn pairing_info(&self) -> PairingInfo {
        let address = self
            .deps
            .net
            .addresses()
            .first()
            .map_or(Ipv4Addr::LOCALHOST, |a| a.address);
        let port = self.deps.http.port();
        let (key, code) = self.pairing.info();
        let key = utf8_percent_encode(&key, KEY_ESCAPE);
        PairingInfo {
            url: format!("http://{address}:{port}/remote#k={key}"),
            code,
        }
    }

    /// Changes the QR key and code, revokes issued keys and disconnects phones.
    pub fn reset_pairing(&self) {
        if !self.closed.get() {
            self.pairing.reset();
            self.disconnect_all("Pairing was reset on the computer. Pair this phone again.");
            self.deps.base.state.invalidate();
        }
    }

    /// Allows typing a code while the desktop card is shown and during its grace period.
    pub fn set_code_entry_open(&self, open: bool) {
        self.pairing.set_code_entry_open(open);
    }

    /// Checks a QR key or issued phone key.
    pub fn is_valid_key(&self, key: &str) -> bool {
        self.pairing.is_valid_key(key)
    }

    /// Removes picture routes and closes every phone connection.
    pub fn close(&self) -> Task<()> {
        let me = self.me.clone();
        Box::pin(async move {
            if let Some(service) = me.upgrade()
                && !service.closed.replace(true)
            {
                drop(service.leases.take());
                service.disconnect_all(CLOSING);
            }
        })
    }

    fn register(&self) {
        let me = self.me.clone();
        self.deps.base.bus.register(
            &[
                CommandType::RemoteResetPairing,
                CommandType::RemoteSetCodeEntryOpen,
            ],
            move |command, origin| {
                if let Some(service) = me.upgrade() {
                    match command {
                        Command::RemoteResetPairing => service.reset_pairing(),
                        Command::RemoteSetCodeEntryOpen { open } => {
                            let any = {
                                let mut showing = service.showing_code.borrow_mut();
                                showing.retain(|shown| *shown != origin);
                                if open {
                                    showing.push(origin);
                                }
                                !showing.is_empty()
                            };
                            service.set_code_entry_open(any);
                        }
                        _ => {}
                    }
                }
                Box::pin(ready(Ok(())))
            },
        );
        let me = self.me.clone();
        self.deps.base.state.provide("remote", move |state| {
            if let Some(service) = me.upgrade() {
                state.remotes = service.connected();
                let info = service.pairing_info();
                state.server.remote_url = info.url;
                state.server.remote_code = info.code;
                state.server.local_key = service.local_key();
            }
        });
        for prefix in [THUMB, PREVIEW] {
            let me = self.me.clone();
            let route = self.deps.http.route(
                prefix,
                Rc::new(move |request| {
                    let me = me.clone();
                    Box::pin(async move {
                        let reply = me.upgrade().map_or_else(
                            || text_reply(StatusCode::FORBIDDEN, "Forbidden", HeaderMap::new()),
                            |service| service.picture(request, prefix),
                        );
                        Ok(reply)
                    })
                }),
            );
            self.leases.borrow_mut().push(route);
        }
    }

    fn listen(&self) {
        let mut phones = self.deps.hub.remotes();
        let mut states = self.deps.base.state.events().subscribe();
        let mut settings = self.deps.base.store.events().subscribe();
        let mut previews = self.deps.engine.previews().subscribe();
        let mut addresses = self.deps.net.events().subscribe();
        let me = self.me.clone();
        let lease = spawn_scoped("phone remote", async move {
            loop {
                tokio::select! {
                    phone = async {
                        match &mut phones {
                            Some(phones) => phones.recv().await,
                            None => pending().await,
                        }
                    } => {
                        if let Some((hello, phone)) = phone {
                            let Some(service) = me.upgrade() else { break };
                            service.greet(hello, phone);
                        } else {
                            phones = None;
                        }
                    }
                    Some(_) = states.recv() => {
                        let Some(service) = me.upgrade() else { break };
                        service.push_state();
                    }
                    Some(change) = settings.recv() => {
                        let Some(service) = me.upgrade() else { break };
                        if !change.settings.remote_enabled {
                            service.disconnect_all(DISABLED);
                        }
                    }
                    Some(preview) = previews.recv() => {
                        let Some(service) = me.upgrade() else { break };
                        service.announce_preview(preview);
                    }
                    Some(_) = addresses.recv() => {
                        let Some(service) = me.upgrade() else { break };
                        service.deps.base.state.invalidate();
                    }
                }
            }
            Ok(())
        });
        self.leases.borrow_mut().push(lease);
    }

    fn greet(&self, hello: RemoteHello, page: RemotePage) {
        if !page.out.is_open() {
            return;
        }
        let (name, address) = (hello.name.clone(), page.remote);
        let auth = if self.closed.get() || !self.deps.base.store.settings().remote_enabled {
            Err("The phone remote is switched off in Farscreen settings.".into())
        } else if self.connected() as usize >= MAX_REMOTES {
            // Refuse before consuming a code or issuing a key.
            Err("Too many phones are connected.".into())
        } else {
            self.authenticate(hello, page.remote)
        };
        let key = match auth {
            Ok(key) => key,
            Err(reason) => {
                page.out.send(ServerToRemote::Denied {
                    reason: reason.clone(),
                });
                page.out.close(&reason);
                return;
            }
        };
        let id = self.next_phone.get();
        self.next_phone.set(id.wrapping_add(1));
        let out = page.out.clone();
        let me = self.me.clone();
        let task = spawn_scoped("phone connection", async move {
            let on_drop = me.clone();
            let _remove = Lease::new(move || {
                if let Some(service) = on_drop.upgrade() {
                    service.remove_phone(id);
                }
            });
            run_phone(me, id, page).await;
            Ok(())
        });
        self.phones.borrow_mut().insert(
            id,
            Phone {
                out: out.clone(),
                previews: Vec::new(),
                _task: task,
            },
        );
        tracing::info!("{name} ({address}) connected");
        self.deps.base.state.invalidate();
        out.send(ServerToRemote::Welcome {
            v: WEB_PROTOCOL_VERSION,
            key,
            state: Box::new(self.project_state()),
        });
    }

    fn authenticate(
        &self,
        hello: RemoteHello,
        address: std::net::IpAddr,
    ) -> Result<String, String> {
        let RemoteHello {
            key, code, name, ..
        } = hello;
        if let Some(key) = key.filter(|key| !key.is_empty()) {
            if self.pairing.touch_issued(&key) {
                return Ok(key);
            }
            if self.pairing.is_pairing_key(&key) {
                return Ok(self.pairing.issue(name));
            }
            if code.as_deref().is_none_or(str::is_empty) {
                return Err(
                    "This phone is not paired any more. Scan the code on the computer again."
                        .into(),
                );
            }
        }
        let Some(code) = code.filter(|code| !code.is_empty()) else {
            return Err("Enter the six-digit code shown on the computer.".into());
        };
        let (result, rotated) = self.pairing.try_code(&code, address);
        if rotated {
            self.deps.base.state.invalidate();
        }
        match result {
            CodeResult::Accepted => Ok(self.pairing.issue(name)),
            CodeResult::Closed => Err("Open \"Phone remote\" in Farscreen on the computer, then type the code shown there.".into()),
            CodeResult::Wrong => Err("That code is not right. Check the code shown on the computer.".into()),
            CodeResult::Locked(wait) => {
                let seconds = wait.as_millis().div_ceil(1000);
                tracing::warn!("code entry from {address} is locked for {seconds} s");
                let minutes = wait.as_nanos().div_ceil(Duration::from_secs(60).as_nanos());
                let when = if minutes == 1 { "a minute".into() } else { format!("{minutes} minutes") };
                Err(format!("Too many wrong codes. Try again in {when}."))
            }
        }
    }

    fn remove_phone(&self, id: u64) {
        let phone = self.phones.borrow_mut().remove(&id);
        if phone.is_some() {
            self.phones_changed();
        }
    }

    fn disconnect_all(&self, reason: &str) {
        let phones = self.phones.take();
        if phones.is_empty() {
            return;
        }
        self.phones_changed();
        for (_, phone) in phones {
            phone.out.close(reason);
        }
    }

    fn phones_changed(&self) {
        if self.connected() == 0 {
            self.last_state.take();
        }
        self.apply_previews();
        self.deps.base.state.invalidate();
    }

    fn project_state(&self) -> RemoteState {
        let state = self.deps.base.state.snapshot();
        projection::project(&state, &self.deps.base.device_name())
    }

    fn push_state(&self) {
        if self.connected() == 0 || !self.deps.base.store.settings().remote_enabled {
            return;
        }
        let state = self.project_state();
        if self.last_state.borrow().as_ref() == Some(&state) {
            return;
        }
        self.last_state.replace(Some(state.clone()));
        for out in self.destinations(|_| true) {
            out.send(ServerToRemote::State {
                state: Box::new(state.clone()),
            });
        }
    }

    fn set_previews(&self, id: u64, source_ids: Vec<String>) {
        if let Some(phone) = self.phones.borrow_mut().get_mut(&id) {
            phone.previews = source_ids;
        }
        self.apply_previews();
    }

    fn apply_previews(&self) {
        let wanted = self
            .phones
            .borrow()
            .values()
            .flat_map(|phone| phone.previews.iter().cloned())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        if *self.preview_sources.borrow() != wanted {
            self.preview_sources.replace(wanted.clone());
            self.deps
                .engine
                .set_preview_sources(&wanted, PREVIEW_INTERVAL, PREVIEW_WIDTH);
        }
    }

    fn announce_preview(&self, preview: PreviewReady) {
        if !self.deps.base.store.settings().remote_enabled {
            return;
        }
        let PreviewReady { source_id, version } = preview;
        for out in self.destinations(|phone| phone.previews.contains(&source_id)) {
            out.send(ServerToRemote::Preview {
                source_id: source_id.clone(),
                version,
            });
        }
    }

    fn destinations(&self, wanted: impl Fn(&Phone) -> bool) -> Vec<Rc<dyn WebOut<ServerToRemote>>> {
        self.phones
            .borrow()
            .values()
            .filter(|phone| wanted(phone))
            .map(|phone| phone.out.clone())
            .collect()
    }

    fn picture(&self, request: HttpRequest, prefix: &str) -> HttpReply {
        if request.method != Method::GET && request.method != Method::HEAD {
            let mut headers = HeaderMap::new();
            headers.insert(header::ALLOW, HeaderValue::from_static("GET, HEAD"));
            return text_reply(
                StatusCode::METHOD_NOT_ALLOWED,
                "Method not allowed",
                headers,
            );
        }
        let key = request.uri.query().and_then(query_key);
        let allowed = !self.closed.get()
            && key.is_some_and(|key| {
                (is_loopback(request.remote.ip()) && safe_equal(&key, &self.local_key))
                    || (self.deps.base.store.settings().remote_enabled && self.is_valid_key(&key))
            });
        if !allowed {
            return text_reply(StatusCode::FORBIDDEN, "Forbidden", HeaderMap::new());
        }
        let image = request
            .uri
            .path()
            .strip_prefix(prefix)
            .and_then(|path| percent_decode_str(path).decode_utf8().ok())
            .filter(|id| is_source_id(id))
            .and_then(|id| match prefix {
                THUMB => self.deps.sources.thumbnail(&id),
                _ => self.deps.engine.preview(&id).map(|(jpeg, _)| jpeg),
            });
        let Some(jpeg) = image else {
            return text_reply(StatusCode::NOT_FOUND, "No picture", HeaderMap::new());
        };
        let length = HeaderValue::from(jpeg.len());
        // The server leaves the body out for HEAD and keeps the length.
        let mut reply = HttpReply::new(StatusCode::OK, Body::Full(jpeg));
        reply
            .headers
            .insert(header::CONTENT_TYPE, HeaderValue::from_static("image/jpeg"));
        reply.headers.insert(header::CONTENT_LENGTH, length);
        reply
            .headers
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        reply.headers.insert(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        );
        reply
    }
}

impl Drop for RemoteService {
    fn drop(&mut self) {
        for (_, phone) in self.phones.take() {
            phone.out.close(CLOSING);
        }
        if !self.preview_sources.get_mut().is_empty() {
            self.deps
                .engine
                .set_preview_sources(&[], PREVIEW_INTERVAL, PREVIEW_WIDTH);
        }
    }
}

/// Serves one phone until it leaves. Whatever ends it, the page is closed with a reason, so a
/// phone is never left connected after the service let go of it.
async fn run_phone(me: Weak<RemoteService>, handle: u64, mut page: RemotePage) {
    let mut replies = FuturesUnordered::new();
    let (mut ordinary, mut input) = (0, 0);
    let reason = loop {
        tokio::select! {
            message = page.incoming.recv() => {
                let Some(message) = message else { break None };
                let Some(service) = me.upgrade() else { break Some(CLOSING) };
                if !service.deps.base.store.settings().remote_enabled {
                    break Some(DISABLED);
                }
                match message {
                    RemoteToServer::Previews { source_ids } => {
                        service.set_previews(handle, source_ids);
                    }
                    RemoteToServer::Command { id, command } => {
                        let is_input = command.command_type().is_input();
                        let (count, limit) = match is_input {
                            true => (&mut input, MAX_PENDING_INPUT),
                            false => (&mut ordinary, MAX_PENDING),
                        };
                        if *count >= limit {
                            let result = CommandResult::failed(ErrorCode::Busy, BUSY);
                            page.out.send(ServerToRemote::Result { id, result });
                            continue;
                        }
                        *count += 1;
                        let answer = service.deps.base.bus.execute(command, CommandOrigin::Remote);
                        replies.push(async move { (id, is_input, answer.await) });
                    }
                    // The hub passes pongs on and has checked the hello already.
                    RemoteToServer::Hello(_) | RemoteToServer::Pong => {}
                }
            }
            Some((id, is_input, mut result)) = replies.next(), if !replies.is_empty() => {
                let Some(service) = me.upgrade() else { break Some(CLOSING) };
                if !service.deps.base.store.settings().remote_enabled {
                    break Some(DISABLED);
                }
                match is_input {
                    true => input -= 1,
                    false => ordinary -= 1,
                }
                projection::scrub_optional(&mut result.error);
                page.out.send(ServerToRemote::Result { id, result });
            }
        }
    };
    if let Some(reason) = reason {
        page.out.close(reason);
    }
}

fn query_key(query: &str) -> Option<String> {
    query
        .split('&')
        .find_map(|field| {
            let (name, value) = field.split_once('=').unwrap_or((field, ""));
            let name = percent_decode_str(name).decode_utf8().ok()?;
            (name == "k").then_some(value)
        })
        .and_then(|value| {
            let value = value.replace('+', " ");
            percent_decode_str(&value)
                .decode_utf8()
                .ok()
                .map(|key| key.into_owned())
        })
}

#[cfg(test)]
#[path = "remote_tests.rs"]
mod tests;
