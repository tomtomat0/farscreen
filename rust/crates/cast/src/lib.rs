//! Driver for Chromecast and Google TV.

#![forbid(unsafe_code)]
#![deny(clippy::await_holding_refcell_ref)]

mod channel;
mod codec;
mod connection;
mod describe;
mod playback;

#[cfg(test)]
#[path = "../tests/support/mock_device.rs"]
mod mock_device;
#[cfg(test)]
#[path = "../tests/cases/mod.rs"]
mod tests;

use channel::{Channel, PLATFORM};
use codec::RECEIVER;
use connection::bounded_text;
use describe::{CAST_PORT, CAST_TYPE, Class, draft, from_mdns, id_from_instance, normalize_id};
use farscreen_core::{
    BaseDeps, ConnectionEvent, LiveFormat, LiveLimits, MdnsService, MediaSupport, Opened,
    ReceiverConnection, ReceiverDraft, ReceiverDriver, Result, StoredCredential, Task, Want,
};
use farscreen_model::{ErrorCode, FarscreenError, MediaItem, Receiver, ReceiverFamily};
use farscreen_net::{Client, Request};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::time::Duration;
use tokio::time::Instant;
use url::Url;

#[derive(Clone, Copy)]
struct CastTimings {
    connect: Duration,
    ping: Duration,
    dead: Duration,
    request: Duration,
    launch: Duration,
    launch_poll: Duration,
    load: Duration,
    load_accept: Duration,
    tick: Duration,
    sync: Duration,
}

impl Default for CastTimings {
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(10),
            ping: Duration::from_secs(5),
            dead: Duration::from_secs(15),
            request: Duration::from_secs(10),
            launch: Duration::from_secs(18),
            launch_poll: Duration::from_millis(500),
            load: Duration::from_secs(30),
            load_accept: Duration::from_secs(13),
            tick: Duration::from_secs(1),
            sync: Duration::from_secs(5),
        }
    }
}

fn error(code: ErrorCode, message: impl Into<String>) -> FarscreenError {
    FarscreenError::new(code, message)
}

/// Discovers and controls Chromecast, Google TV, Cast speakers and speaker groups.
pub struct CastDriver {
    base: BaseDeps,
    client: Client,
    instances: RefCell<BTreeMap<String, String>>,
    timings: CastTimings,
}

impl CastDriver {
    /// Builds the Cast driver using the app's settings, clock and HTTP client.
    pub fn new(base: BaseDeps, client: Client) -> Self {
        Self {
            base,
            client,
            instances: RefCell::default(),
            timings: CastTimings::default(),
        }
    }
}

impl ReceiverDriver for CastDriver {
    fn family(&self) -> ReceiverFamily {
        ReceiverFamily::Cast
    }

    fn mdns_types(&self) -> &'static [&'static str] {
        &[CAST_TYPE]
    }

    fn draft_from_mdns(
        &self,
        service: &MdnsService,
        _existing: Option<&Receiver>,
    ) -> Option<ReceiverDraft> {
        let draft = from_mdns(service)?;
        let mut instances = self.instances.borrow_mut();
        if instances.len() >= 2000 {
            instances.clear();
        }
        instances.insert(service.name.clone(), draft.id.clone());
        Some(draft)
    }

    fn id_from_mdns(&self, kind: &str, name: &str) -> Option<String> {
        if !kind.eq_ignore_ascii_case(CAST_TYPE) {
            return None;
        }
        self.instances
            .borrow()
            .get(name)
            .cloned()
            .or_else(|| id_from_instance(name))
    }

    fn probe(&self, host: String) -> Task<Result<Vec<ReceiverDraft>>> {
        let client = self.client.clone();
        let timings = self.timings;
        Box::pin(async move {
            Ok(probe(&client, &host, CAST_PORT, None, timings)
                .await
                .into_iter()
                .collect())
        })
    }

    fn live_formats(&self, receiver: &Receiver, want: Want) -> Vec<LiveFormat> {
        describe::live_formats(receiver, want)
    }

    fn live_limits(&self, receiver: &Receiver) -> Option<LiveLimits> {
        Some(describe::limits(receiver))
    }

    fn media_support(&self, receiver: &Receiver, item: &MediaItem) -> MediaSupport {
        describe::media_support(
            receiver,
            item,
            self.base.store.settings().surround_passthrough,
        )
    }

    fn connect(
        &self,
        receiver: Receiver,
        _credential: Option<StoredCredential>,
    ) -> Task<Result<Opened<dyn ReceiverConnection, ConnectionEvent>>> {
        let clock = self.base.clock.clone();
        Box::pin(connection::open(receiver, self.timings, clock))
    }
}

async fn probe(
    client: &Client,
    host: &str,
    port: u16,
    info_port: Option<u16>,
    mut timings: CastTimings,
) -> Option<ReceiverDraft> {
    timings.connect = timings.connect.min(Duration::from_secs(4));
    let mut channel = Channel::open(host, port, timings).await.ok()?;
    channel.connect_to(PLATFORM).await.ok()?;
    let reply = channel
        .exchange(
            PLATFORM,
            RECEIVER,
            json!({"type": "GET_STATUS"}),
            Instant::now() + timings.request.min(Duration::from_secs(3)),
        )
        .await
        .ok()?;
    if reply.kind() != "RECEIVER_STATUS" {
        return None;
    }
    let _ = channel.disconnect(PLATFORM).await;
    drop(channel);

    let mut info = setup_info(client, host, info_port.unwrap_or(8008), false).await;
    if info.is_none() && info_port.is_none() {
        info = setup_info(client, host, 8443, true).await;
    }
    let info = info.unwrap_or_default();
    let device = &info["device_info"];
    let id = bounded_text(&info["ssdp_udn"], 200)
        .or_else(|| bounded_text(&device["ssdp_udn"], 200))
        .and_then(normalize_id)
        .unwrap_or_else(|| {
            let safe: String = host
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                .collect();
            format!("ip-{safe}-{port}")
        });
    let model = bounded_text(&device["model_name"], 200);
    let fallback = format!("Cast device {host}");
    let name = bounded_text(&info["name"], 200)
        .or(model)
        .unwrap_or(&fallback);
    let class = if device["capabilities"]["display_supported"] == false {
        Class::Audio
    } else {
        Class::Video
    };
    Some(draft(
        id,
        name,
        host.into(),
        port,
        class,
        model,
        bounded_text(&device["manufacturer"], 200),
    ))
}

async fn setup_info(client: &Client, host: &str, port: u16, tls: bool) -> Option<Value> {
    let mut url = Url::parse(if tls {
        "https://localhost"
    } else {
        "http://localhost"
    })
    .ok()?;
    let host = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    if let Ok(ip) = host.parse() {
        url.set_ip_host(ip).ok()?;
    } else {
        url.set_host(Some(host)).ok()?;
    }
    url.set_port(Some(port)).ok()?;
    url.set_path("/setup/eureka_info");
    url.set_query(Some("params=name,device_info"));
    let mut request = Request::get(url.to_string())
        .header("Accept", "application/json")
        .max_body(64 * 1024)
        .timeout(Duration::from_millis(2500))
        .redirects(0);
    if tls {
        request = request.any_certificate();
    }
    let response = client.send(request).await.ok()?;
    (response.status.as_u16() == 200)
        .then(|| serde_json::from_slice::<Value>(&response.body).ok())
        .flatten()
        .filter(Value::is_object)
}
