use crate::connection;
use crate::describe::parse_description;
use crate::formats::{self, COMMON};
use crate::soap::{WireError, checked_url, send};
use farscreen_core::{
    ConnectionEvent, LiveFormat, LiveLimits, MediaSupport, NO_CAPABILITIES, Opened,
    ReceiverConnection, ReceiverDraft, ReceiverDriver, Result, SsdpDevice, StoredCredential, Task,
    WallClock, Want,
};
use farscreen_model::{MediaItem, Receiver, ReceiverAuth, ReceiverFamily, ReceiverKind};
use farscreen_net::{Client, Request};
use http::StatusCode;
use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::rc::Rc;
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::time::{Instant, timeout_at};

const RENDERER: &str = "urn:schemas-upnp-org:device:MediaRenderer:1";
const DESCRIBE_TIMEOUT: Duration = Duration::from_secs(4);
const SEARCH_TIMEOUT: Duration = Duration::from_millis(2500);
const MAX_LOCATIONS: usize = 16;

/// Discovers UPnP renderers and opens their DLNA control connections.
pub struct DlnaDriver {
    client: Client,
    clock: Rc<dyn WallClock>,
    poll_interval: Duration,
}

impl DlnaDriver {
    /// Uses the shared HTTP client and wall clock with one-second playback polling.
    pub fn new(client: Client, clock: Rc<dyn WallClock>) -> Self {
        Self {
            client,
            clock,
            poll_interval: Duration::from_secs(1),
        }
    }

    /// Sets the interval between playback polls.
    pub fn with_poll_interval(mut self, interval: Duration) -> Self {
        self.poll_interval = interval.max(Duration::from_millis(1));
        self
    }
}

impl ReceiverDriver for DlnaDriver {
    fn family(&self) -> ReceiverFamily {
        ReceiverFamily::Dlna
    }

    fn ssdp_targets(&self) -> &'static [&'static str] {
        &[RENDERER]
    }

    fn draft_from_ssdp(&self, device: SsdpDevice) -> Task<Result<Option<ReceiverDraft>>> {
        let client = self.client.clone();
        Box::pin(async move {
            if !device.target.contains(":device:MediaRenderer:") {
                return Ok(None);
            }
            Ok(describe(&client, &device.location, device.address).await?)
        })
    }

    fn probe(&self, host: String) -> Task<Result<Vec<ReceiverDraft>>> {
        let client = self.client.clone();
        Box::pin(async move {
            let Ok(host) = host.parse::<IpAddr>() else {
                return Ok(Vec::new());
            };
            let mut found = BTreeMap::new();
            for location in search_host(host).await {
                if let Ok(Some(draft)) = describe(&client, &location, host).await {
                    found.insert(draft.id.clone(), draft);
                }
            }
            Ok(found.into_values().collect())
        })
    }

    fn live_formats(&self, receiver: &Receiver, want: Want) -> Vec<LiveFormat> {
        formats::live_formats(receiver, want)
    }

    fn live_limits(&self, _: &Receiver) -> Option<LiveLimits> {
        Some(LiveLimits {
            max_width: 1920,
            max_height: 1080,
            max_fps: 30,
            max_video_kbps: 15_000,
        })
    }

    fn media_support(&self, receiver: &Receiver, item: &MediaItem) -> MediaSupport {
        formats::media_support(receiver, item)
    }

    fn connect(
        &self,
        receiver: Receiver,
        _: Option<StoredCredential>,
    ) -> Task<Result<Opened<dyn ReceiverConnection, ConnectionEvent>>> {
        Box::pin(connection::open(
            self.client.clone(),
            self.clock.clone(),
            self.poll_interval,
            receiver,
        ))
    }
}

async fn describe(
    client: &Client,
    raw: &str,
    host: IpAddr,
) -> Result<Option<ReceiverDraft>, WireError> {
    let Some(location) = checked_url(raw, host) else {
        return Ok(None);
    };
    let response = send(client, Request::get(location.as_str()), DESCRIBE_TIMEOUT).await?;
    if response.status != StatusCode::OK {
        return Ok(None);
    }
    let text = String::from_utf8_lossy(&response.body);
    let Some(description) = parse_description(&text, &location, host)? else {
        return Ok(None);
    };
    let mut sink = String::new();
    if let Some(cm) = &description.cm
        && let Ok(info) = cm
            .call(client, "GetProtocolInfo", &[], DESCRIBE_TIMEOUT)
            .await
        && let Some(supported) = info.get("Sink")
    {
        sink = formats::parse_sink(supported);
    }
    let assumed = sink.is_empty();
    if assumed {
        sink = COMMON.into();
    }
    let has = |kind| {
        sink.split(',').any(|entry| {
            entry == "*"
                || entry
                    .split_once('/')
                    .is_some_and(|(category, _)| category == kind)
        })
    };
    let video = has("video");
    let audio = has("audio");
    let capabilities = farscreen_model::ReceiverCapabilities {
        live_video: video,
        live_audio: audio && !formats::audio_formats(&sink, assumed).is_empty(),
        media_video: video,
        media_audio: audio,
        images: has("image"),
        volume: description.rc.is_some(),
        subtitles: Some(video),
        ..NO_CAPABILITIES
    };
    let mut meta = BTreeMap::from([
        ("location".into(), location.to_string()),
        ("sink".into(), sink),
        ("avUrl".into(), description.av.url.into()),
        ("avType".into(), description.av.service),
    ]);
    if assumed {
        meta.insert("sinkAssumed".into(), "1".into());
    }
    if let Some(endpoint) = description.rc {
        meta.insert("rcUrl".into(), endpoint.url.into());
        meta.insert("rcType".into(), endpoint.service);
        meta.insert(
            "rcScpd".into(),
            description.scpd.map_or_else(String::new, Into::into),
        );
    }
    Ok(Some(ReceiverDraft {
        id: format!("dlna:{}", description.udn),
        family: ReceiverFamily::Dlna,
        name: description.name,
        kind: if video {
            ReceiverKind::Tv
        } else {
            ReceiverKind::Speaker
        },
        model: description.model,
        manufacturer: description.manufacturer,
        host: host.to_string(),
        port: location.port().unwrap_or(80),
        capabilities,
        auth: ReceiverAuth::None,
        note: None,
        meta,
    }))
}

async fn search_host(host: IpAddr) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let bind = if host.is_loopback() {
        host
    } else if host.is_ipv4() {
        Ipv4Addr::UNSPECIFIED.into()
    } else {
        Ipv6Addr::UNSPECIFIED.into()
    };
    let Ok(socket) = UdpSocket::bind(SocketAddr::new(bind, 0)).await else {
        return found;
    };
    let target = SocketAddr::new(host, 1900);
    let query = format!(
        "M-SEARCH * HTTP/1.1\r\nHOST: {target}\r\nMAN: \"ssdp:discover\"\r\nMX: 1\r\nST: {RENDERER}\r\n\r\n"
    );
    if socket.send_to(query.as_bytes(), target).await.is_err() {
        return found;
    }
    let deadline = Instant::now() + SEARCH_TIMEOUT;
    let mut buffer = [0; 8192];
    while found.len() < MAX_LOCATIONS && Instant::now() < deadline {
        let Ok(Ok((len, from))) = timeout_at(deadline, socket.recv_from(&mut buffer)).await else {
            break;
        };
        if from.ip() != host || len == buffer.len() {
            continue;
        }
        let packet = String::from_utf8_lossy(&buffer[..len]);
        let mut lines = packet.lines();
        if !lines
            .next()
            .is_some_and(|line| line.starts_with("HTTP/1.1 200 "))
        {
            continue;
        }
        if let Some(location) = lines.take_while(|line| !line.is_empty()).find_map(|line| {
            let (field, value) = line.split_once(':')?;
            field.eq_ignore_ascii_case("location").then(|| value.trim())
        }) && let Some(url) = checked_url(location, host)
        {
            found.insert(url.into());
        }
    }
    found
}
