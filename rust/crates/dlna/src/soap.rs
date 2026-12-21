use crate::xml::{self, Document, XmlError};
use farscreen_model::{ErrorCode, FarscreenError};
use farscreen_net::{Client, HttpError, Request, Response};
use http::StatusCode;
use std::collections::BTreeMap;
use std::fmt::Write;
use std::net::IpAddr;
use std::time::Duration;
use url::{Host, Url};

pub(crate) const SOAP_TIMEOUT: Duration = Duration::from_secs(6);
pub(crate) type Arguments = BTreeMap<String, String>;

#[derive(Debug, thiserror::Error)]
pub(crate) enum WireError {
    #[error(transparent)]
    Http(#[from] HttpError),
    #[error(transparent)]
    Xml(#[from] XmlError),
    #[error("UPnP {action}: {code} {description}")]
    Fault {
        action: &'static str,
        code: u16,
        description: String,
    },
}

impl From<WireError> for FarscreenError {
    fn from(error: WireError) -> Self {
        let (code, message) = match &error {
            WireError::Http(_) => (ErrorCode::Unreachable, "The device did not respond.".into()),
            WireError::Xml(_) => (
                ErrorCode::Rejected,
                "The device sent an invalid XML response.".into(),
            ),
            WireError::Fault {
                action,
                code,
                description,
            } => {
                let message = match code {
                    701 => "The device cannot do that right now.".into(),
                    704 | 714 => "The device does not support this file format.".into(),
                    716 => "The device could not open the stream from this computer.".into(),
                    _ => {
                        let detail = if description.is_empty() {
                            code.to_string()
                        } else {
                            description.clone()
                        };
                        format!("The device refused the request ({action}: {detail}).")
                    }
                };
                let code = if *code == 705 {
                    ErrorCode::Busy
                } else {
                    ErrorCode::Rejected
                };
                (code, message)
            }
        };
        Self::new(code, message).with_source(error)
    }
}

pub(crate) fn checked_url(raw: &str, host: IpAddr) -> Option<Url> {
    same_host(Url::parse(raw).ok()?, host)
}

pub(crate) fn same_host(mut url: Url, host: IpAddr) -> Option<Url> {
    let address = match url.host()? {
        Host::Ipv4(ip) => IpAddr::V4(ip),
        Host::Ipv6(ip) => IpAddr::V6(ip),
        Host::Domain(_) => return None,
    };
    if address != host
        || url.scheme() != "http"
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    url.set_fragment(None);
    Some(url)
}

pub(crate) struct Endpoint {
    pub(crate) url: Url,
    pub(crate) service: String,
}

impl Endpoint {
    pub(crate) fn new(url: Url, service: &str, kind: &str) -> Option<Self> {
        let mut fields = service.split(':');
        let valid = fields.next() == Some("urn")
            && fields.next().is_some_and(|domain| {
                !domain.is_empty()
                    && domain
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'))
            })
            && fields.next() == Some("service")
            && fields.next() == Some(kind)
            && fields.next().is_some_and(|version| {
                !version.is_empty() && version.bytes().all(|b| b.is_ascii_digit())
            })
            && fields.next().is_none();
        valid.then(|| Self {
            url,
            service: service.into(),
        })
    }

    pub(crate) async fn call(
        &self,
        client: &Client,
        action: &'static str,
        args: &[(&str, &str)],
        timeout: Duration,
    ) -> Result<Arguments, WireError> {
        let mut body = String::from(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\r\n\
             <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body>",
        );
        let _ = write!(body, "<u:{action} xmlns:u=\"{}\">", self.service);
        for (name, value) in args {
            let _ = write!(body, "<{name}>");
            xml::escape_into(&mut body, value);
            let _ = write!(body, "</{name}>");
        }
        let _ = write!(body, "</u:{action}></s:Body></s:Envelope>");
        let request = Request::post(self.url.as_str(), body)
            .header("Content-Type", "text/xml; charset=\"utf-8\"")
            .header("SOAPACTION", &format!("\"{}#{action}\"", self.service));
        let response = send(client, request, timeout).await?;
        let text = String::from_utf8_lossy(&response.body);
        let document = match Document::parse(&text) {
            Ok(document) => document,
            // An HTML error page (often with a DOCTYPE) is still a refusal, not bad SOAP.
            Err(_) if response.status != StatusCode::OK => Document::default(),
            Err(error) => return Err(error.into()),
        };
        if response.status != StatusCode::OK || document.named("Fault").next().is_some() {
            return Err(WireError::Fault {
                action,
                code: document
                    .named("errorCode")
                    .next()
                    .and_then(|n| n.text.trim().parse().ok())
                    .unwrap_or(response.status.as_u16()),
                description: document.named("errorDescription").next().map_or_else(
                    String::new,
                    |n| {
                        n.text
                            .trim()
                            .chars()
                            .filter(|c| !c.is_control())
                            .take(256)
                            .collect()
                    },
                ),
            });
        }
        Ok(document
            .named(&format!("{action}Response"))
            .next()
            .map_or_else(BTreeMap::new, |node| {
                document
                    .children(node)
                    .map(|child| (child.name.into(), child.text.trim().into()))
                    .collect()
            }))
    }
}

pub(crate) async fn send(
    client: &Client,
    request: Request,
    timeout: Duration,
) -> Result<Response, WireError> {
    Ok(client
        .send(
            request
                .timeout(timeout)
                .max_body(xml::MAX_BODY as u64)
                .redirects(0),
        )
        .await?)
}
