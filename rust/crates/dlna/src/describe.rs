use crate::soap::{Endpoint, same_host};
use crate::xml::{self, Document, XmlError};
use farscreen_core::{DlnaFeatures, LoadRequest};
use farscreen_model::MediaKind;
use std::fmt::Write;
use std::net::IpAddr;
use url::Url;

pub(crate) struct Description {
    pub(crate) udn: String,
    pub(crate) name: String,
    pub(crate) manufacturer: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) av: Endpoint,
    pub(crate) rc: Option<Endpoint>,
    pub(crate) scpd: Option<Url>,
    pub(crate) cm: Option<Endpoint>,
}

pub(crate) fn parse_description(
    text: &str,
    location: &Url,
    host: IpAddr,
) -> Result<Option<Description>, XmlError> {
    let doc = Document::parse(text)?;
    // Keep the advertised directory when a TV still has its old address.
    let base = doc
        .named("URLBase")
        .next()
        .and_then(|n| location.join(n.text.trim()).ok())
        .and_then(|mut url| {
            if url.scheme() != "http" || !url.username().is_empty() || url.password().is_some() {
                return None;
            }
            if url.host() != location.host() {
                url.set_ip_host(host).ok()?;
                url.set_port(location.port()).ok()?;
            }
            same_host(url, host)
        })
        .unwrap_or_else(|| location.clone());
    let resolve = |path: &str| {
        if path.is_empty() {
            return None;
        }
        same_host(base.join(path).ok()?, host)
    };
    for device in doc.named("device") {
        let Some(list) = doc.child(device, "serviceList") else {
            continue;
        };
        let pick = |kind| {
            doc.children(list)
                .filter(|n| n.name == "service")
                .find_map(|node| {
                    let url = resolve(doc.child_text(node, "controlURL"))?;
                    let endpoint = Endpoint::new(url, doc.child_text(node, "serviceType"), kind)?;
                    Some((endpoint, node))
                })
        };
        let Some((av, _)) = pick("AVTransport") else {
            continue;
        };
        let field = |key| doc.child_text(device, key);
        let udn = field("UDN");
        let udn = match udn.split_once(':') {
            Some((prefix, rest)) if prefix.eq_ignore_ascii_case("uuid") => rest,
            _ => udn,
        };
        if udn.is_empty() {
            continue;
        }
        let name = field("friendlyName");
        let optional = |key| {
            let value = field(key);
            (!value.is_empty()).then(|| value.to_owned())
        };
        let (rc, scpd) = pick("RenderingControl").map_or((None, None), |(endpoint, node)| {
            (Some(endpoint), resolve(doc.child_text(node, "SCPDURL")))
        });
        return Ok(Some(Description {
            udn: udn.into(),
            name: if name.is_empty() {
                "Media player"
            } else {
                name
            }
            .into(),
            manufacturer: optional("manufacturer"),
            model: optional("modelName"),
            av,
            rc,
            scpd,
            cm: pick("ConnectionManager").map(|(endpoint, _)| endpoint),
        }));
    }
    Ok(None)
}

pub(crate) fn volume_max(text: &str) -> Result<Option<f64>, XmlError> {
    let doc = Document::parse(text)?;
    let maximum = doc
        .named("stateVariable")
        .find(|node| doc.child_text(node, "name") == "Volume")
        .and_then(|node| doc.child(node, "allowedValueRange"))
        .and_then(|range| doc.child_text(range, "maximum").parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value > 0.0);
    Ok(maximum)
}

pub(crate) fn format_time(seconds: f64) -> String {
    let seconds = seconds.max(0.0).floor() as u64;
    format!(
        "{}:{:02}:{:02}",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    )
}

pub(crate) fn parse_time(value: &str) -> Option<f64> {
    let time = value.trim();
    let time = time.strip_prefix('+').unwrap_or(time);
    let (hours, rest) = time.split_once(':')?;
    let (minutes, seconds) = rest.split_once(':')?;
    let digits = |part: &str| part.bytes().take_while(u8::is_ascii_digit).count();
    let whole = digits(seconds).min(2);
    if hours.is_empty()
        || minutes.is_empty()
        || whole == 0
        || digits(hours) != hours.len()
        || digits(minutes) != minutes.len()
        || minutes.len() > 2
    {
        return None;
    }
    let end = seconds[whole..]
        .strip_prefix('.')
        .map(digits)
        .filter(|count| *count > 0)
        .map_or(whole, |count| whole + 1 + count);
    let total = hours.parse::<f64>().ok()? * 3600.0
        + minutes.parse::<f64>().ok()? * 60.0
        + seconds[..end].parse::<f64>().ok()?;
    total.is_finite().then_some(total)
}

pub(crate) fn didl_for(request: &LoadRequest, mime: &str) -> String {
    let features = DlnaFeatures {
        seekable: request.seekable,
        live: request.live,
        converted: !request.seekable && !request.live,
        image: request.kind == MediaKind::Image,
    }
    .header();
    let class = match request.kind {
        MediaKind::Video => "object.item.videoItem",
        MediaKind::Audio => "object.item.audioItem.musicTrack",
        MediaKind::Image => "object.item.imageItem.photo",
    };
    let mut didl = format!(
        "<DIDL-Lite xmlns=\"urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/\" xmlns:dc=\"http://purl.org/dc/elements/1.1/\" \
         xmlns:upnp=\"urn:schemas-upnp-org:metadata-1-0/upnp/\" xmlns:dlna=\"urn:schemas-dlna-org:metadata-1-0/\" xmlns:sec=\"http://www.sec.co.kr/\">\
         <item id=\"0\" parentID=\"-1\" restricted=\"1\"><dc:title>{}</dc:title><upnp:class>{class}</upnp:class>",
        xml::escape(&request.title),
    );
    if let Some(art) = request.art_url.as_deref().filter(|url| !url.is_empty()) {
        let _ = write!(
            didl,
            "<upnp:albumArtURI>{}</upnp:albumArtURI>",
            xml::escape(art)
        );
    }
    let _ = write!(
        didl,
        "<res protocolInfo=\"http-get:*:{}:{features}\"",
        xml::escape(mime)
    );
    if let Some(duration) = request
        .duration_sec
        .filter(|d| !request.live && d.is_finite() && *d > 0.0)
    {
        let _ = write!(didl, " duration=\"{}.000\"", format_time(duration));
    }
    if let Some(size) = request.size_bytes.filter(|&s| request.seekable && s > 0) {
        let _ = write!(didl, " size=\"{size}\"");
    }
    if let (Some(width), Some(height)) = (request.width, request.height)
        && width > 0
        && height > 0
    {
        let _ = write!(didl, " resolution=\"{width}x{height}\"");
    }
    let _ = write!(didl, ">{}</res>", xml::escape(&request.url));
    if let Some(subtitle) = request
        .active_subtitle
        .and_then(|index| request.subtitles.get(index))
    {
        let url = xml::escape(&subtitle.url);
        let _ = write!(
            didl,
            "<sec:CaptionInfoEx sec:type=\"vtt\">{url}</sec:CaptionInfoEx><res protocolInfo=\"http-get:*:text/vtt:*\">{url}</res>",
        );
    }
    didl.push_str("</item></DIDL-Lite>");
    didl
}
