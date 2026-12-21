use bytes::Bytes;
use farscreen_core::{Lease, spawn_scoped};
use farscreen_net::{Client, Request};
use http::StatusCode;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::io;
use std::rc::Rc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio::task::JoinSet;
use tokio::time::timeout;
use url::Url;

pub(super) const SINK: &str = "http-get:*:video/mp4:*,http-get:*:video/x-mkv:*,http-get:*:audio/mpeg:DLNA.ORG_PN=MP3,http-get:*:image/jpeg:*,http-get:*:video/mpeg:*";
const SCPD: &str = "<scpd><serviceStateTable><stateVariable><name>Volume</name><allowedValueRange><minimum>0</minimum><maximum>40</maximum></allowedValueRange></stateVariable></serviceStateTable></scpd>";

pub(super) struct Peer {
    port: u16,
    pub(super) tv: Rc<RefCell<Tv>>,
    _run: Lease,
}

pub(super) struct Tv {
    pub(super) state: &'static str,
    pub(super) pos: String,
    pub(super) duration: &'static str,
    pub(super) volume: u32,
    pub(super) muted: bool,
    pub(super) uri: String,
    pub(super) meta: String,
    pub(super) requests: Vec<String>,
    pub(super) faults: VecDeque<(&'static str, Fault)>,
    pub(super) hold: Option<(&'static str, Rc<Gate>)>,
    pub(super) reply: Option<(&'static str, u16, &'static str)>,
    pub(super) sink: &'static str,
    pub(super) reject_metadata: bool,
    pub(super) fetch_on_play: bool,
    pub(super) played: Vec<(String, Bytes)>,
    pub(super) gone: bool,
    pub(super) dropped_requests: usize,
}

pub(super) struct Fault {
    pub(super) status: u16,
    pub(super) code: u16,
    pub(super) description: &'static str,
}

#[derive(Default)]
pub(super) struct Gate {
    pub(super) entered: Notify,
    pub(super) release: Notify,
}

impl Peer {
    pub(super) async fn start() -> Self {
        let mut listener = None;
        for port in 4810..=4899 {
            if let Ok(socket) = TcpListener::bind(("127.0.0.1", port)).await {
                listener = Some(socket);
                break;
            }
        }
        let listener = listener.expect("loopback port for the DLNA peer");
        let port = listener.local_addr().unwrap().port();
        let tv = Rc::new(RefCell::new(Tv {
            state: "STOPPED",
            pos: "0:00:00".into(),
            duration: "0:01:40",
            volume: 20,
            muted: false,
            uri: String::new(),
            meta: String::new(),
            requests: Vec::new(),
            faults: VecDeque::new(),
            hold: None,
            reply: None,
            sink: SINK,
            reject_metadata: false,
            fetch_on_play: false,
            played: Vec::new(),
            gone: false,
            dropped_requests: 0,
        }));
        let shared = tv.clone();
        let run = spawn_scoped("DLNA test peer", async move {
            let mut requests = JoinSet::new();
            loop {
                tokio::select! {
                    accept = listener.accept() => {
                        let Ok((socket, _)) = accept else { break };
                        let tv = shared.clone();
                        requests.spawn_local(async move {
                            let _ = timeout(Duration::from_secs(8), respond(socket, tv)).await;
                        });
                    }
                    Some(result) = requests.join_next() => result.unwrap(),
                }
            }
            Ok(())
        });
        Self {
            port,
            tv,
            _run: run,
        }
    }

    pub(super) fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }
}

fn description() -> String {
    let service = |name| {
        format!(
            "<service><serviceType>urn:schemas-upnp-org:service:{name}:1</serviceType>\
         <SCPDURL>/{name}.xml</SCPDURL><controlURL>/ctl/{name}</controlURL></service>"
        )
    };
    format!(
        "<?xml version=\"1.0\"?><root xmlns=\"urn:schemas-upnp-org:device-1-0\">\
         <URLBase>http://192.0.2.1:1/</URLBase><device><friendlyName>Outer</friendlyName><UDN>uuid:outer</UDN>\
         <deviceList><device><friendlyName>Den &amp; Co TV</friendlyName><modelName>M1</modelName><UDN>uuid:abc-1</UDN>\
         <serviceList>{}{}{}</serviceList></device></deviceList></device></root>",
        service("AVTransport"),
        service("RenderingControl"),
        service("ConnectionManager"),
    )
}

async fn respond(mut socket: TcpStream, tv: Rc<RefCell<Tv>>) -> io::Result<()> {
    // Keep the port reserved while simulating a device that drops every connection.
    if tv.borrow().gone {
        tv.borrow_mut().dropped_requests += 1;
        return Ok(());
    }
    let mut reader = BufReader::new(&mut socket);
    let mut first = String::new();
    reader.read_line(&mut first).await?;
    let mut words = first.split_whitespace();
    let (Some(method), Some(path)) = (words.next(), words.next()) else {
        return Ok(());
    };
    let mut length = 0;
    let mut action = String::new();
    let mut content_type = String::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await? == 0 || line.trim_end().is_empty() {
            break;
        }
        if let Some((name, value)) = line.trim_end().split_once(':') {
            match name.to_ascii_lowercase().as_str() {
                "content-length" => length = value.trim().parse::<usize>().unwrap(),
                "content-type" => content_type = value.trim().to_owned(),
                "soapaction" => {
                    assert_eq!(name, "Soapaction");
                    action = value.trim().to_owned();
                }
                _ => {}
            }
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).await?;
    let body = String::from_utf8(body).unwrap();
    let (status, extra, reply) = if method == "GET" {
        tv.borrow_mut().requests.push(path.into());
        match path {
            "/desc.xml" => (200, "", description()),
            "/RenderingControl.xml" => (200, "", SCPD.into()),
            "/redirect" => (302, "Location: /desc.xml\r\n", String::new()),
            "/oversize" => (200, "", "x".repeat(1024 * 1024 + 1)),
            "/declaration" => (200, "", "<!DOCTYPE root SYSTEM 'test.dtd'><root/>".into()),
            _ => (404, "", String::new()),
        }
    } else {
        assert_eq!(method, "POST");
        assert_eq!(content_type, "text/xml; charset=\"utf-8\"");
        let service = path.strip_prefix("/ctl/").unwrap();
        let action = action
            .strip_prefix(&format!("\"urn:schemas-upnp-org:service:{service}:1#"))
            .and_then(|value| value.strip_suffix('"'))
            .unwrap();
        assert!(body.contains(&format!(
            "<u:{action} xmlns:u=\"urn:schemas-upnp-org:service:{service}:1\">"
        )));
        if service != "ConnectionManager" {
            assert_eq!(arg(&body, "InstanceID"), "0");
        }
        if service == "RenderingControl" {
            assert_eq!(arg(&body, "Channel"), "Master");
        }
        let (status, reply) = soap(&tv, action, &body).await;
        (status, "", reply)
    };
    let head = format!(
        "HTTP/1.1 {status} Test\r\nContent-Type: text/xml\r\nContent-Length: {}\r\n{extra}Connection: close\r\n\r\n",
        reply.len()
    );
    socket.write_all(head.as_bytes()).await?;
    socket.write_all(reply.as_bytes()).await?;
    socket.shutdown().await
}

fn arg(body: &str, name: &str) -> String {
    let encoded = body
        .split_once(&format!("<{name}>"))
        .unwrap()
        .1
        .split_once(&format!("</{name}>"))
        .unwrap()
        .0;
    encoded
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

fn fault(
    Fault {
        status,
        code,
        description,
    }: Fault,
) -> (u16, String) {
    (
        status,
        format!(
            "<s:Envelope><s:Body><s:Fault><detail><UPnPError><errorCode>{code}</errorCode>\
         <errorDescription>{description}</errorDescription></UPnPError></detail></s:Fault></s:Body></s:Envelope>"
        ),
    )
}

async fn soap(tv: &RefCell<Tv>, action: &str, body: &str) -> (u16, String) {
    let scripted = {
        let mut tv = tv.borrow_mut();
        tv.requests.push(action.into());
        if tv.faults.front().is_some_and(|(next, _)| *next == action) {
            tv.faults.pop_front().map(|(_, fault)| fault)
        } else {
            None
        }
    };
    if let Some(scripted) = scripted {
        return fault(scripted);
    }
    let hold = {
        let mut tv = tv.borrow_mut();
        if tv.hold.as_ref().is_some_and(|(next, _)| *next == action) {
            tv.hold.take().map(|(_, gate)| gate)
        } else {
            None
        }
    };
    if let Some(gate) = hold {
        gate.entered.notify_one();
        gate.release.notified().await;
    }
    let reply = {
        let mut tv = tv.borrow_mut();
        if tv.reply.is_some_and(|(next, ..)| next == action) {
            tv.reply.take()
        } else {
            None
        }
    };
    if let Some((_, status, body)) = reply {
        return (status, body.into());
    }
    if action == "Play"
        && let Err(error) = fetch_media(tv).await
    {
        eprintln!("peer did not play the file: {error}");
        return fault(Fault {
            status: 500,
            code: 716,
            description: "",
        });
    }
    let mut tv = tv.borrow_mut();
    let mut output = String::new();
    match action {
        "GetProtocolInfo" => output = format!("<Source/><Sink>{}</Sink>", tv.sink),
        "GetVolume" => output = format!("<CurrentVolume>{}</CurrentVolume>", tv.volume),
        "GetMute" => output = format!("<CurrentMute>{}</CurrentMute>", u8::from(tv.muted)),
        "SetVolume" => tv.volume = arg(body, "DesiredVolume").parse().unwrap(),
        "SetMute" => tv.muted = arg(body, "DesiredMute") == "1",
        "SetAVTransportURI" => {
            let metadata = arg(body, "CurrentURIMetaData");
            if tv.reject_metadata && !metadata.is_empty() {
                return fault(Fault {
                    status: 500,
                    code: 402,
                    description: "",
                });
            }
            tv.uri = arg(body, "CurrentURI");
            tv.meta = metadata;
        }
        "Play" => {
            assert_eq!(arg(body, "Speed"), "1");
            tv.state = "PLAYING";
        }
        "Pause" => tv.state = "PAUSED_PLAYBACK",
        "Stop" => tv.state = "STOPPED",
        "Seek" => {
            assert_eq!(arg(body, "Unit"), "REL_TIME");
            tv.pos = arg(body, "Target");
        }
        "GetTransportInfo" => {
            output = format!(
                "<CurrentTransportState>{}</CurrentTransportState>",
                tv.state
            )
        }
        "GetPositionInfo" => {
            output = format!(
                "<TrackDuration>{}</TrackDuration><RelTime>{}</RelTime>",
                tv.duration, tv.pos
            )
        }
        _ => panic!("unexpected SOAP action {action}"),
    }
    (
        200,
        format!(
            "<?xml version=\"1.0\"?><s:Envelope xmlns:s=\"x\"><s:Body>\
         <u:{action}Response xmlns:u=\"y\">{output}</u:{action}Response></s:Body></s:Envelope>"
        ),
    )
}

async fn fetch_media(tv: &RefCell<Tv>) -> Result<(), Box<dyn std::error::Error>> {
    let (uri, metadata) = {
        let tv = tv.borrow();
        if !tv.fetch_on_play {
            return Ok(());
        }
        (tv.uri.clone(), tv.meta.clone())
    };
    let url = Url::parse(&uri)?;
    if url.scheme() != "http" || url.host_str() != Some("127.0.0.1") {
        return Err("loopback media URL required".into());
    }
    let mp4 = url.path().ends_with(".mp4");
    let mime = if mp4 { "video/mp4" } else { "video/mpeg" };
    assert!(metadata.contains(&format!("protocolInfo=\"http-get:*:{mime}:")));
    assert!(metadata.contains(&uri.replace('&', "&amp;")));
    let mut request = Request::get(uri)
        .timeout(Duration::from_secs(2))
        .max_body(64 * 1024);
    if mp4 {
        request = request.header("Range", "bytes=0-");
    }
    let response = Client::default().send(request).await?;
    assert_eq!(response.headers["content-type"], mime);
    if mp4 {
        assert_eq!(response.status, StatusCode::PARTIAL_CONTENT);
        assert_eq!(&response.body[4..8], b"ftyp");
    } else {
        assert_eq!(response.status, StatusCode::OK);
        assert!(!response.body.is_empty());
        let (packets, remainder) = response.body.as_chunks::<188>();
        assert!(remainder.is_empty());
        assert!(packets.iter().all(|packet| packet[0] == 0x47));
    }
    tv.borrow_mut().played.push((mime.into(), response.body));
    Ok(())
}
