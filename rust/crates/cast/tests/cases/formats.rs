use super::{driver, request, timings};
use crate::codec::{Frames, HEARTBEAT, WireError, encode};
use crate::describe::{CAST_TYPE, Class, classify};
use crate::playback::build_load;
use farscreen_core::testing::{media_item, receiver};
use farscreen_core::{
    LiveContainer, LiveFormat, LoadSubtitle, MdnsService, MediaSupport, ReceiverDraft,
    ReceiverDriver, Want,
};
use farscreen_model::{MediaKind, Receiver, ReceiverFamily, ReceiverKind};
use serde_json::json;
use std::net::{Ipv4Addr, Ipv6Addr};
use tokio::io::AsyncWriteExt;

const GOLDEN: &[u8] = b"\x00\x00\x00\x54\x08\x00\x12\x08sender-0\x1a\x0areceiver-0\x22\x27urn:x-cast:com.google.cast.tp.heartbeat\x28\x00\x32\x0f{\"type\":\"PING\"}";

#[test]
fn codec_matches_golden_vector() {
    let frame = encode("sender-0", "receiver-0", HEARTBEAT, r#"{"type":"PING"}"#).unwrap();
    assert_eq!(frame, GOLDEN);
}

fn frame(body: &[u8]) -> Vec<u8> {
    let mut result = (body.len() as u32).to_be_bytes().to_vec();
    result.extend_from_slice(body);
    result
}

#[tokio::test(flavor = "local")]
async fn codec_reads_unicode_split_and_coalesced_frames_and_unknown_fields() {
    let value = json!({"title": "Ünïcødé ✓ ".repeat(30)}).to_string();
    let long = encode("sender-0", "receiver-0", HEARTBEAT, &value).unwrap();
    let (mut client, mut server) = tokio::io::duplex(128);
    let task = tokio::task::spawn_local(async move {
        for piece in long.chunks(7) {
            client.write_all(piece).await.unwrap();
            tokio::task::yield_now().await;
        }
        client.write_all(&GOLDEN.repeat(3)).await.unwrap();
        let mut extended = GOLDEN[4..].to_vec();
        extended.extend([
            0x40, 0, 0x48, 0, 0x55, 1, 2, 3, 4, 0x59, 1, 2, 3, 4, 5, 6, 7, 8,
        ]);
        client.write_all(&frame(&extended)).await.unwrap();
        let mut binary = GOLDEN[4..GOLDEN.len() - 17].to_vec();
        *binary.last_mut().unwrap() = 1;
        binary.extend([0x3a, 2, 1, 2]);
        client.write_all(&frame(&binary)).await.unwrap();
        extended.extend([0x40, 1]);
        client.write_all(&frame(&extended)).await.unwrap();
    });
    let mut frames = Frames::default();
    assert_eq!(
        frames.read(&mut server).await.unwrap().text.as_deref(),
        Some(value.as_str())
    );
    for _ in 0..4 {
        assert_eq!(
            frames.read(&mut server).await.unwrap().text.as_deref(),
            Some(r#"{"type":"PING"}"#)
        );
    }
    for _ in 0..2 {
        assert!(frames.read(&mut server).await.unwrap().text.is_none());
    }
    task.await.unwrap();
}

#[tokio::test(flavor = "local")]
async fn codec_rejects_hostile_input() {
    for input in [[0, 0, 0, 0], [0, 1, 0, 1]] {
        assert!(matches!(
            Frames::default().read(&mut input.as_slice()).await,
            Err(WireError::Length(_))
        ));
    }
    for body in [
        &[0x12, 0x50, 0x41][..],
        &[
            0x08, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 1,
        ],
        &[0x0b],
        &[0x08, 0],
        &[0x02, 0],
        &[0x10, 0, 0x1a, 0, 0x22, 0],
    ] {
        assert!(
            matches!(
                Frames::default().read(&mut frame(body).as_slice()).await,
                Err(WireError::Protobuf(_))
            ),
            "{body:?}"
        );
    }
    assert!(matches!(
        encode("sender-0", "receiver-0", HEARTBEAT, &"x".repeat(65_537)),
        Err(WireError::Length(_))
    ));
}

fn mdns(port: u16, txt: &[(&str, &str)]) -> MdnsService {
    MdnsService {
        kind: CAST_TYPE.into(),
        name: "Odd-Name".into(),
        host: "cast.local".into(),
        addresses: vec![Ipv6Addr::LOCALHOST.into(), Ipv4Addr::LOCALHOST.into()],
        port,
        txt: txt
            .iter()
            .map(|(key, value)| ((*key).into(), (*value).into()))
            .collect(),
    }
}

#[tokio::test(flavor = "local")]
async fn mdns_id_capabilities_and_classification() {
    let driver = driver(timings());
    let tv = mdns(
        8009,
        &[
            ("id", "01234567-89AB-CDEF-0123-456789ABCDEF"),
            ("fn", " Living Room "),
            ("md", "Chromecast"),
            ("ca", "4101"),
        ],
    );
    let draft = driver.draft_from_mdns(&tv, None).unwrap();
    assert_eq!(draft.id, "cast:0123456789abcdef0123456789abcdef");
    assert_eq!(draft.name, "Living Room");
    assert_eq!(draft.host, "127.0.0.1");
    assert_eq!(draft.kind, ReceiverKind::Tv);
    assert!(
        draft.capabilities.live_video
            && draft.capabilities.media_video
            && draft.capabilities.images
    );
    assert_eq!(draft.capabilities.subtitles, Some(true));
    assert_eq!(
        driver.id_from_mdns(CAST_TYPE, "Odd-Name").as_deref(),
        Some(draft.id.as_str())
    );
    let speaker = driver
        .draft_from_mdns(
            &mdns(
                8009,
                &[
                    ("id", "aaaaaaaa"),
                    ("md", "Google Nest Mini"),
                    ("ca", "199172"),
                ],
            ),
            None,
        )
        .unwrap();
    assert_eq!(speaker.kind, ReceiverKind::Speaker);
    assert!(
        !speaker.capabilities.live_video
            && speaker.capabilities.live_audio
            && !speaker.capabilities.images
    );
    assert_eq!(speaker.capabilities.subtitles, Some(false));
    let group = driver
        .draft_from_mdns(
            &mdns(
                32187,
                &[
                    ("id", "bbbbbbbb"),
                    ("md", "Google Cast Group"),
                    ("ca", "2084"),
                ],
            ),
            None,
        )
        .unwrap();
    assert_eq!(group.kind, ReceiverKind::Group);
    assert_eq!(group.port, 32187);
    assert!(classify(8009, "Unknown Speaker", "2052") == Class::Audio);
    assert!(classify(8009, "Some TV", "4101") == Class::Video);
    assert!(classify(8009, "Some TV", "junk") == Class::Video);
    assert!(
        driver
            .draft_from_mdns(&mdns(8009, &[("fn", "No id")]), None)
            .is_none()
    );
    assert!(
        driver
            .draft_from_mdns(
                &MdnsService {
                    addresses: Vec::new(),
                    ..tv
                },
                None
            )
            .is_none()
    );
    assert_eq!(
        driver
            .id_from_mdns(
                CAST_TYPE,
                "Chromecast-Ultra-0123456789abcdef0123456789abcdef"
            )
            .as_deref(),
        Some("cast:0123456789abcdef0123456789abcdef")
    );
}

fn from_draft(draft: ReceiverDraft) -> Receiver {
    Receiver {
        kind: draft.kind,
        capabilities: draft.capabilities,
        model: draft.model,
        meta: draft.meta,
        ..receiver(&draft.id, ReceiverFamily::Cast)
    }
}

#[tokio::test(flavor = "local")]
async fn live_formats_limits_and_file_support_follow_device() {
    let driver = driver(timings());
    let tv = from_draft(
        driver
            .draft_from_mdns(
                &mdns(8009, &[("id", "eeeeeeee"), ("md", "Chromecast")]),
                None,
            )
            .unwrap(),
    );
    let speaker = from_draft(
        driver
            .draft_from_mdns(
                &mdns(8009, &[("id", "ffffffff"), ("md", "Google Home")]),
                None,
            )
            .unwrap(),
    );
    let model = |name: &str| {
        let mut receiver = tv.clone();
        receiver.meta.insert("md".into(), name.into());
        receiver
    };
    let video = Want {
        video: true,
        audio: true,
    };
    let audio = Want {
        video: false,
        audio: true,
    };
    assert_eq!(
        driver.live_formats(&tv, video),
        [
            LiveFormat::Http {
                container: LiveContainer::Mp4,
                video: true,
                audio: true
            },
            LiveFormat::Hls {
                segments: LiveContainer::Mp4,
                video: true,
                audio: true
            },
        ]
    );
    assert_eq!(
        driver.live_formats(
            &tv,
            Want {
                video: true,
                audio: false
            }
        )[0],
        LiveFormat::Http {
            container: LiveContainer::Mp4,
            video: true,
            audio: false
        }
    );
    assert!(driver.live_formats(&speaker, video).is_empty());
    assert_eq!(
        driver.live_formats(&speaker, audio),
        [LiveFormat::Http {
            container: LiveContainer::Mp4,
            video: false,
            audio: true
        }]
    );
    assert_eq!(driver.live_limits(&tv).unwrap().max_height, 1080);
    assert_eq!(driver.live_limits(&tv).unwrap().max_fps, 30);
    assert_eq!(
        driver
            .live_limits(&model("Google Nest Hub"))
            .unwrap()
            .max_height,
        720
    );
    let ultra = model("Chromecast Ultra");
    assert_eq!(driver.live_limits(&ultra).unwrap().max_fps, 60);
    let cases = [
        (
            &tv,
            MediaKind::Video,
            "video/mp4",
            Some("h264"),
            Some("aac"),
            2,
            false,
            "video/mp4",
        ),
        (
            &tv,
            MediaKind::Video,
            "video/x-matroska",
            Some("h264"),
            Some("opus"),
            2,
            false,
            "video/x-matroska",
        ),
        (
            &tv,
            MediaKind::Video,
            "video/mp4",
            Some("hevc"),
            Some("aac"),
            2,
            false,
            "convert",
        ),
        (
            &ultra,
            MediaKind::Video,
            "video/mp4",
            Some("hevc"),
            Some("aac"),
            2,
            false,
            "video/mp4",
        ),
        (
            &tv,
            MediaKind::Video,
            "video/mp4",
            Some("h264"),
            Some("aac"),
            6,
            false,
            "convert",
        ),
        (
            &tv,
            MediaKind::Video,
            "video/x-msvideo",
            Some("mpeg4"),
            None,
            2,
            false,
            "convert",
        ),
        (
            &tv,
            MediaKind::Video,
            "video/mp4",
            Some("h264"),
            None,
            2,
            true,
            "convert",
        ),
        (
            &speaker,
            MediaKind::Audio,
            "audio/x-flac",
            None,
            Some("flac"),
            2,
            false,
            "audio/flac",
        ),
        (
            &speaker,
            MediaKind::Video,
            "video/mp4",
            Some("h264"),
            None,
            2,
            false,
            "unsupported",
        ),
        (
            &speaker,
            MediaKind::Image,
            "image/jpeg",
            None,
            None,
            2,
            false,
            "unsupported",
        ),
        (
            &tv,
            MediaKind::Image,
            "image/png",
            None,
            None,
            2,
            false,
            "image/png",
        ),
        (
            &tv,
            MediaKind::Image,
            "image/tiff",
            None,
            None,
            2,
            false,
            "unsupported",
        ),
        (
            &speaker,
            MediaKind::Audio,
            "audio/x-ms-wma",
            None,
            Some("wmav2"),
            2,
            false,
            "convert",
        ),
    ];
    for (receiver, kind, mime, video, audio, channels, uhd, expected) in cases {
        let mut item = media_item("file");
        item.kind = kind;
        item.mime = mime.into();
        item.video_codec = video.map(str::to_owned);
        item.audio_codec = audio.map(str::to_owned);
        item.audio_channels = Some(channels);
        item.width = Some(if uhd { 3840 } else { 1920 });
        item.height = Some(if uhd { 2160 } else { 1080 });
        let actual = match driver.media_support(receiver, &item) {
            MediaSupport::Direct { mime } => mime,
            MediaSupport::Unsupported { .. } => "unsupported".into(),
            MediaSupport::Convert { .. } => "convert".into(),
            MediaSupport::Live { .. } => "live".into(),
        };
        assert_eq!(actual, expected, "{item:?}");
    }
}

#[test]
fn load_message_announces_fmp4_hls_subtitles_and_metadata() {
    let mut live = request("http://127.0.0.1/hls/index.m3u8".into(), true);
    live.title = "Desk".into();
    live.mime = "application/vnd.apple.mpegurl".into();
    let load = build_load(&live, "s1");
    assert_eq!(load["sessionId"], "s1");
    assert_eq!(load["autoplay"], true);
    assert_eq!(
        load["media"],
        json!({
            "contentId": live.url, "contentType": live.mime, "streamType": "LIVE",
            "metadata": {"metadataType": 0, "title": "Desk"}, "hlsSegmentFormat": "fmp4", "hlsVideoSegmentFormat": "fmp4"
        })
    );

    let mut file = request("http://127.0.0.1/f.mp3".into(), false);
    file.kind = MediaKind::Audio;
    file.title = "Song".into();
    file.mime = "audio/mpeg".into();
    file.duration_sec = Some(200.0);
    file.start_sec = Some(30.0);
    file.art_url = Some("http://127.0.0.1/cover.jpg".into());
    file.subtitles = vec![LoadSubtitle {
        url: "http://127.0.0.1/a.vtt".into(),
        label: "English".into(),
        language: Some("en".into()),
    }];
    file.active_subtitle = Some(0);
    let load = build_load(&file, "s2");
    assert_eq!(load["media"]["streamType"], "BUFFERED");
    assert_eq!(load["media"]["duration"], json!(200.0));
    assert_eq!(load["currentTime"], json!(30.0));
    assert_eq!(
        load["media"]["metadata"],
        json!({"metadataType": 3, "title": "Song", "images": [{"url": file.art_url}]})
    );
    assert_eq!(
        load["media"]["tracks"],
        json!([{
            "trackId": 1, "type": "TEXT", "subtype": "SUBTITLES", "trackContentId": file.subtitles[0].url,
            "trackContentType": "text/vtt", "name": "English", "language": "en"
        }])
    );
    assert_eq!(load["activeTrackIds"], json!([1]));
}
