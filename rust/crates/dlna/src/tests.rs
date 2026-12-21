use crate::describe::{didl_for, format_time, parse_description, parse_time};
use crate::formats::{match_mime, parse_sink};
use crate::soap::checked_url;
use crate::xml::{Document, MAX_BODY, XmlError};
use farscreen_core::{DlnaFeatures, LoadRequest, LoadSubtitle};
use farscreen_model::MediaKind;
use std::net::{IpAddr, Ipv4Addr};
use std::time::{Duration, Instant};

#[test]
fn formats_time_mime_and_didl() {
    assert_eq!(format_time(3725.9), "1:02:05");
    assert_eq!(parse_time("01:02:05.5"), Some(3725.5));
    assert_eq!(parse_time("NOT_IMPLEMENTED"), None);
    assert_eq!(parse_time(&format!("{}:00:00", "9".repeat(350))), None);
    assert_eq!(
        match_mime("video/*", "video/webm"),
        Some("video/webm".into())
    );
    assert_eq!(match_mime("audio/mpeg", "video/webm"), None);
    assert_eq!(
        parse_sink("rtsp:*:video/mp4:*,http-get:*:audio/L16;rate=44100:*,http-get:*:audio/l16:*"),
        "audio/l16"
    );
    let header = DlnaFeatures {
        seekable: true,
        ..Default::default()
    }
    .header();
    assert_eq!(
        header,
        format!(
            "DLNA.ORG_OP=01;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01700000{}",
            "0".repeat(24)
        )
    );

    let request = LoadRequest {
        url: "http://127.0.0.1:4820/a?x=1&y=2".into(),
        mime: "video/mp4; codecs=\"avc1.640028\"".into(),
        kind: MediaKind::Video,
        live: false,
        title: "A <b> & c".into(),
        seekable: true,
        duration_sec: Some(100.0),
        size_bytes: Some(5),
        width: Some(1920),
        height: Some(1080),
        art_url: Some("http://127.0.0.1:4820/art?a=b&c=d".into()),
        subtitles: vec![LoadSubtitle {
            url: "http://127.0.0.1:4820/sub?a=b&c=d".into(),
            label: "English".into(),
            language: Some("en".into()),
        }],
        active_subtitle: Some(0),
        start_sec: None,
    };
    let didl = didl_for(&request, "video/mp4");
    let doc = Document::parse(&didl).unwrap();
    assert_eq!(doc.named("title").next().unwrap().text, request.title);
    assert_eq!(doc.named("res").next().unwrap().text, request.url);
    assert_eq!(
        doc.named("class").next().unwrap().text,
        "object.item.videoItem"
    );
    assert_eq!(
        doc.named("albumArtURI").next().unwrap().text,
        request.art_url.unwrap()
    );
    assert_eq!(
        doc.named("CaptionInfoEx").next().unwrap().text,
        request.subtitles[0].url
    );
    assert_eq!(
        doc.named("res").nth(1).unwrap().text,
        request.subtitles[0].url
    );
    assert!(didl.contains(&format!("protocolInfo=\"http-get:*:video/mp4:{header}\"")));
    assert!(didl.contains("duration=\"0:01:40.000\" size=\"5\" resolution=\"1920x1080\""));
}

#[test]
fn xml_tolerates_odd_markup_and_bounds_hostile_input() {
    let doc = Document::parse(
        "<?xml version=\"1.0\"?><!-- c --><a x=\"1>2\" y='3'><b/>x &amp; y<c><![CDATA[<raw>]]></c></a></z><d:e>t</d:e>",
    ).unwrap();
    let a = doc.named("a").next().unwrap();
    assert_eq!(
        doc.children(a).map(|child| child.name).collect::<Vec<_>>(),
        ["b", "c"]
    );
    assert_eq!(a.text, "x & y");
    assert_eq!(doc.named("c").next().unwrap().text, "<raw>");
    assert_eq!(doc.named("e").next().unwrap().text, "t");
    let loose = Document::parse("<a>x < y</a><b/></ a>").unwrap();
    assert_eq!(loose.named("a").next().unwrap().text, "x  y");
    assert!(loose.named("b").next().is_some());

    for hostile in [
        format!("<{}", "a".repeat(MAX_BODY - 1)),
        "<!".repeat(MAX_BODY / 2),
        "<!--".repeat(MAX_BODY / 4),
        "<![CDATA[".repeat(MAX_BODY / 9),
        "<a b=\"".repeat(MAX_BODY / 6),
        "</".repeat(MAX_BODY / 2),
        "<<".repeat(MAX_BODY / 2),
    ] {
        let started = Instant::now();
        let _ = Document::parse(&hostile);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            &hostile[..12]
        );
    }
    let literal = Document::parse("<a>&unknown; &amp;lt; &#x1F600; &#65;</a>").unwrap();
    assert_eq!(
        literal.named("a").next().unwrap().text,
        "&unknown; &lt; 😀 A"
    );
    for declaration in [
        "<!DOCTYPE a SYSTEM 'local.dtd'><a/>",
        "<!DOCTYPE a [<!ENTITY x 'expanded'>]><a>&x;</a>",
    ] {
        assert!(matches!(
            Document::parse(declaration),
            Err(XmlError::Declaration)
        ));
    }
    let too_large = "x".repeat(MAX_BODY + 1);
    let too_deep = "<a>".repeat(65);
    let too_many = "<a/>".repeat(20_000);
    for oversized in [too_large, too_deep, too_many] {
        assert!(matches!(Document::parse(&oversized), Err(XmlError::Limit)));
    }
}

#[test]
fn description_refuses_explicit_foreign_control_urls() {
    let host = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let location = checked_url("http://127.0.0.1:4820/desc.xml", host).unwrap();
    assert!(
        parse_description("<root><device/></root>", &location, host)
            .unwrap()
            .is_none()
    );
    let service = |name, url| {
        format!(
            "<service><serviceType>urn:schemas-upnp-org:service:{name}:1</serviceType><controlURL>{url}</controlURL></service>"
        )
    };
    let device = |base, services| {
        format!(
            "<root><URLBase>{base}</URLBase><device><UDN>uuid:dlna</UDN><serviceList>{services}</serviceList></device></root>"
        )
    };
    for control in [
        "http://192.0.2.1/ctl",
        "//192.0.2.1/ctl",
        "https://127.0.0.1/ctl",
        "http://name@127.0.0.1/ctl",
        "file:///ctl",
    ] {
        let text = device("http://192.0.2.1:9/", service("AVTransport", control));
        assert!(
            parse_description(&text, &location, host).unwrap().is_none(),
            "{control}"
        );
    }
    let text = device(
        "http://192.0.2.1:9/",
        service("AVTransport", "ctl?relative=1") + &service("RenderingControl", "//192.0.2.1/rc"),
    );
    let description = parse_description(&text, &location, host).unwrap().unwrap();
    assert_eq!(
        description.av.url.as_str(),
        "http://127.0.0.1:4820/ctl?relative=1"
    );
    assert!(description.rc.is_none());
    let ip6 = "::1".parse().unwrap();
    assert!(checked_url("http://[::1]:4820/ctl", ip6).is_some());
    assert!(checked_url("http://localhost:4820/ctl", host).is_none());
}

#[test]
fn stale_url_base_keeps_its_directory_for_relative_controls() {
    let host = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let location = checked_url("http://127.0.0.1:4820/discovery/desc.xml", host).unwrap();
    let text = "<root><URLBase>http://192.0.2.1:9/upnp/renderer/</URLBase><device><UDN>uuid:dlna</UDN>\
        <serviceList><service><serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType>\
        <controlURL>control</controlURL></service></serviceList></device></root>";
    let description = parse_description(text, &location, host).unwrap().unwrap();
    assert_eq!(
        description.av.url.as_str(),
        "http://127.0.0.1:4820/upnp/renderer/control"
    );
}

#[test]
fn position_keeps_the_legacy_time_prefix_and_rejects_repeated_signs() {
    assert_eq!(parse_time(" +01:02:05.5 REL_TIME "), Some(3725.5));
    assert_eq!(parse_time("++01:02:05.5"), None);
}

#[test]
fn renderer_text_decodes_case_insensitive_entities_once() {
    let doc = Document::parse("<a>Den &AMP; Co &aMp;LT;</a>").unwrap();
    assert_eq!(doc.named("a").next().unwrap().text, "Den & Co &LT;");
}
