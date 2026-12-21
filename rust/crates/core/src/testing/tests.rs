//! Uses every service the way its users will, as `Rc<dyn Trait>`, with the fakes behind it.

mod media;

use super::*;
use crate::*;
use bytes::Bytes;
use farscreen_model::{
    AppState, Command, CommandOrigin, CommandType, ErrorCode, FarscreenError, NoticeLevel,
    ReceiverFamily, ReceiverToServer, RemoteToServer, ServerToReceiver, ServerToRemote,
    SettingsKey, SettingsPatch, VirtualDisplayInfo,
};
use std::rc::Rc;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Media crosses threads, and the shell reads the state from its own.
#[test]
fn what_leaves_the_core_thread_is_send() {
    fn is_send<T: Send>() {}
    is_send::<PipelineOutput>();
    is_send::<MediaPacket>();
    is_send::<PublishedState>();
    is_send::<FarscreenError>();
    is_send::<Watchdog>();
    is_send::<Box<dyn FileDecoder>>();
    fn is_shared<T: Send + Sync>() {}
    is_shared::<DecoderFactory>();
}

/// The engine opens and reads a file decoder on a thread of its own, through the factory that app
/// got from media.
#[test]
fn a_file_decoder_is_opened_and_read_on_another_thread() {
    let file = FakeDecoders::new(1.0, 10.0);
    let factory: DecoderFactory = file.factory();
    let request = DecodeRequest {
        ffmpeg: "C:/ffmpeg/ffmpeg.exe".into(),
        path: "C:/films/a.mkv".into(),
        start_sec: 0.5,
        sound: true,
        picture: true,
    };
    let reader = std::thread::spawn(move || {
        let mut decoder = factory(&request).unwrap();
        assert_eq!(decoder.picture_format(), Some((16, 8, 10.0)));
        let picture = decoder.read_picture().unwrap().unwrap();
        assert_eq!((picture.at_sec, picture.data.len()), (0.5, 16 * 8 * 3 / 2));
        let sound = decoder.read_pcm(4800).unwrap().unwrap();
        assert_eq!((sound.at_sec, sound.samples.len()), (0.5, 9600));
        let next = decoder.read_pcm(48_000).unwrap().unwrap();
        assert!((next.at_sec - 0.6).abs() < 1e-9);
        assert_eq!(
            next.samples.len(),
            2 * 19_200,
            "only to the end of the file"
        );
        assert_eq!(decoder.read_pcm(10).unwrap(), None);
        decoder.seek(0.25).unwrap();
        assert_eq!(decoder.read_picture().unwrap().unwrap().at_sec, 0.25);
        assert_eq!(decoder.read_pcm(1).unwrap().unwrap().at_sec, 0.25);
    });
    reader.join().unwrap();
    assert_eq!(file.log(), ["open 0.5", "seek 0.25", "drop"]);

    let without = FakeDecoders::new(1.0, 0.0);
    let request = DecodeRequest {
        ffmpeg: "C:/ffmpeg/ffmpeg.exe".into(),
        path: "C:/music/a.flac".into(),
        start_sec: 0.0,
        sound: true,
        picture: true,
    };
    let Err(error) = without.factory()(&request) else {
        panic!("a picture was asked for and the file has none")
    };
    assert_eq!(error.to_string(), "the file has no picture");
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn base_services_work_together() {
    let (deps, store, clock) = fake_deps();
    let mut states = deps.state.events().subscribe();
    let mut changes = deps.store.events().subscribe();
    let bad = SettingsPatch::default().with(SettingsKey::ServerPort, 80);
    assert!(deps.store.update_settings(bad).is_err());
    deps.store.update_settings(underscan(5.0)).unwrap();
    let change = changes.recv().await.unwrap();
    assert_eq!(*change.changed, [SettingsKey::UnderscanPercent]);
    assert_eq!(change.settings.underscan_percent, 5.0);

    clock.set(77);
    deps.notices.add(NoticeLevel::Info, "Hello", None);
    let mut state: Arc<AppState> = states.recv().await.unwrap();
    while state.notices.is_empty() {
        state = states.recv().await.unwrap();
    }
    assert_eq!(state.settings.underscan_percent, 5.0);
    assert_eq!(state.notices[0].at, 77);
    assert_eq!(state.app_version, "1.2.3");

    // The bus reads the settings on every command.
    let stopped = |_, _| -> Task<Result<()>> { Box::pin(async { Ok(()) }) };
    deps.bus.register(&[CommandType::MediaStop], stopped);
    let stop = || deps.bus.execute(Command::MediaStop, CommandOrigin::Remote);
    assert!(stop().await.ok);
    store.change(|s| s.remote_enabled = false);
    assert!(!stop().await.ok);

    tokio::time::sleep(Duration::from_secs(10)).await;
    assert!(deps.state.published().get().notices.is_empty());
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn the_device_name_follows_the_settings() {
    let (deps, store, _) = fake_deps();
    assert_eq!(deps.device_name(), "Study PC");
    store.change(|s| s.device_name = "Sofa".into());
    assert_eq!(deps.device_name(), "Sofa");
}

fn underscan(percent: f64) -> SettingsPatch {
    SettingsPatch::default().with(SettingsKey::UnderscanPercent, percent)
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn the_store_keeps_and_forgets() {
    let fake = FakeStore::new();
    let store: Rc<dyn Store> = fake.clone();
    let credential = StoredCredential {
        password: Some("hunter2".into()),
        pairing: None,
    };
    assert!(!format!("{credential:?}").contains("hunter2"));
    store.set_credential("tv", Some(credential.clone()));
    assert_eq!(store.credential("tv"), Some(credential));
    store.set_credential("tv", None);
    assert_eq!(store.credential("tv"), None);
    store.set_value("pairingKey", Some("abc".into()));
    assert_eq!(store.value("pairingKey"), Some("abc".into()));
    store.set_value("pairingKey", None);
    assert!(fake.values.borrow().is_empty());
    let pinned = PinnedReceiver {
        address: "10.0.0.9".into(),
        receivers: vec![receiver("tv", ReceiverFamily::Dlna)],
    };
    store.set_pinned(vec![pinned.clone()]);
    assert_eq!(store.pinned(), [pinned]);
    fake.change(|s| s.send_audio = false);
    store.reset_settings();
    assert!(store.settings().send_audio);
    fake.flush_answers
        .fail(ErrorCode::Internal, "The disk is full.");
    assert!(store.flush().await.is_err());
    assert!(store.flush().await.is_ok());
    assert_eq!(fake.flushes.get(), 2);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn clock_and_network_change_on_request() {
    let fake = FakeClock::new(5000);
    let clock: Rc<dyn WallClock> = fake.clone();
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(clock.now_ms(), 8000);
    fake.set(1);
    assert_eq!(clock.now_ms(), 1);
    assert!(SystemClock.now_ms() > 1_700_000_000_000);

    let fake = FakeNet::new();
    let net: Rc<dyn NetworkInfo> = fake.clone();
    let mut changes = net.events().subscribe();
    fake.set(vec![
        lan_address([192, 168, 1, 2], 24),
        lan_address([10, 0, 0, 2], 8),
    ]);
    assert_eq!(changes.recv().await.unwrap(), net.addresses());
    let near = net.local_address_for(Some([10, 7, 7, 7].into()));
    assert_eq!(near.octets(), [10, 0, 0, 2]);
    assert_eq!(net.local_address_for(None).octets(), [192, 168, 1, 2]);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn the_server_routes_and_publishes_until_the_lease_ends() {
    let fake = FakeHttp::new();
    let http: Rc<dyn HttpService> = fake.clone();
    let reply = |text: &'static str| -> HttpHandler {
        Rc::new(move |request| {
            Box::pin(async move {
                let parts = [text.to_owned(), request.uri.path().to_owned()];
                let parts = parts.map(|part| Ok(Bytes::from(part)));
                let data = Box::pin(futures_util::stream::iter(parts));
                Ok(HttpReply::new(::http::StatusCode::OK, Body::Live(data)))
            })
        })
    };
    let _short = http.route("/live/", reply("live "));
    let long = http.route("/live/hls/", reply("hls "));
    let get = async |path| read_body(fake.get(path).await.unwrap().body).await.unwrap();
    assert_eq!(get("/live/hls/1?k=2").await, "hls /live/hls/1");
    drop(long);
    assert_eq!(get("/live/hls/1").await, "live /live/hls/1");
    assert_eq!(fake.get("/else").await.unwrap().status, 404);

    let options = PublishOptions {
        mime: "video/mp4".into(),
        name: Some("film.mp4".into()),
        ..Default::default()
    };
    let file = http.publish_file("C:/film.mp4".as_ref(), options);
    let bytes = http.publish_bytes(Bytes::from_static(b"x"), PublishOptions::default());
    assert!(file.path.starts_with('/') && file.path.ends_with("/film.mp4"));
    assert_eq!(fake.published().len(), 2);
    drop(file);
    assert_eq!(fake.published().keys().collect::<Vec<_>>(), [&bytes.path]);
    let base = format!("http://127.0.0.1:{}", http.port());
    assert_eq!(http.base_url_for(None), base);
}

/// A page arrives owned: with an `Rc` around it nobody could read its messages.
#[tokio::test(flavor = "local", start_paused = true)]
async fn pages_arrive_once_and_talk_both_ways() {
    let fake = FakeHub::new();
    let hub: Rc<dyn WebHub> = fake.clone();
    let mut receivers = hub.receivers().unwrap();
    assert!(hub.receivers().is_none());
    let page = fake.receiver(receiver_hello("ipad"));
    let (hello, mut client) = receivers.recv().await.unwrap();
    assert_eq!((hello.device_id.as_str(), client.remote), ("ipad", VISITOR));
    page.say(ReceiverToServer::Pong);
    assert_eq!(client.incoming.recv().await, Some(ReceiverToServer::Pong));
    client.out.send(ServerToReceiver::Idle);
    client.out.close("The computer is going to sleep.");
    client.out.send(ServerToReceiver::Ping);
    assert_eq!(*page.sent.borrow(), [ServerToReceiver::Idle]);
    assert!(page.closed.borrow().is_some() && !client.out.is_open());
    assert_eq!(client.incoming.recv().await, None);

    let mut remotes = hub.remotes().unwrap();
    let phone = fake.remote(remote_hello(None, Some("123456")));
    let (hello, mut client) = remotes.recv().await.unwrap();
    assert_eq!(hello.code.as_deref(), Some("123456"));
    client.out.send(ServerToRemote::Ping);
    phone.say(RemoteToServer::Pong);
    phone.leave();
    assert_eq!(client.incoming.recv().await, Some(RemoteToServer::Pong));
    assert_eq!(client.incoming.recv().await, None);
    assert_eq!(phone.sent.borrow().len(), 1);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn the_platform_only_remembers_what_it_is_asked() {
    let fake = FakePlatform::new();
    let platform: Rc<dyn PlatformService> = fake.clone();
    let mut changes = platform.events().subscribe();
    fake.display_answers
        .fail(ErrorCode::Cancelled, "Permission was not given.");
    assert!(platform.set_virtual_display(true).await.is_err());
    assert!(platform.set_virtual_display(true).await.unwrap().active);
    let active = |info: &VirtualDisplayInfo| info.active;
    assert!(changes.recv().await.as_ref().is_some_and(active));
    assert!(active(&platform.virtual_display()));
    assert!(active(&platform.refresh_virtual_display().await));
    assert!(platform.is_virtual_monitor_name("Fake Display"));

    let screen = platform.keep_awake(true);
    let computer = platform.keep_awake(false);
    assert_eq!(*fake.awake.borrow(), [true, false]);
    drop(screen);
    assert_eq!(*fake.awake.borrow(), [false]);
    drop(computer);

    let typed = Command::InputText { text: "x".into() };
    platform.input(&typed);
    assert_eq!(*fake.inputs.borrow(), [typed]);
    platform.open_system_cast().await.unwrap();
    platform.open_url("https://ffmpeg.org/").await.unwrap();
    assert_eq!(fake.urls.borrow().len(), 2);
    assert!(platform.check_inbound_reachable(4747).await);
    platform.set_login_item(true).unwrap();
    assert_eq!(platform.login_item(), Some(true));
    fake.picked.borrow_mut().push("C:/a.mp4".into());
    assert_eq!(platform.pick_media(None).await.unwrap().len(), 1);
}

/// Real sockets, so the time is not paused.
#[tokio::test(flavor = "local")]
async fn the_file_server_answers_whole_files_and_ranges() {
    let data = Bytes::from_static(b"0123456789");
    let files = [("a.mp3", "audio/mpeg", data)];
    let server = FileServer::start(&files).await.unwrap();
    let url = server.url("a.mp3");
    let address = url.split('/').nth(2).unwrap();
    let ask = async |request: String| {
        let mut socket = tokio::net::TcpStream::connect(address).await.unwrap();
        socket.write_all(request.as_bytes()).await.unwrap();
        let mut answer = String::new();
        socket.read_to_string(&mut answer).await.unwrap();
        let (head, body) = answer.split_once("\r\n\r\n").unwrap();
        let status = head.split(' ').nth(1).unwrap();
        (status.to_owned(), head.to_owned(), body.to_owned())
    };
    let get = async |header: &str| {
        let request = format!("GET /a.mp3?x=1 HTTP/1.1\r\nHost: x\r\n{header}\r\n");
        ask(request).await
    };
    let (status, head, body) = get("").await;
    assert_eq!((status.as_str(), body.as_str()), ("200", "0123456789"));
    assert!(head.contains("Content-Type: audio/mpeg"));
    for (range, part, place) in [
        ("2-4", "234", "2-4"),
        ("7-", "789", "7-9"),
        ("7-99", "789", "7-9"),
        ("-2", "89", "8-9"),
    ] {
        let (status, head, body) = get(&format!("Range: bytes={range}\r\n")).await;
        assert_eq!((status.as_str(), body.as_str()), ("206", part), "{range}");
        let place = format!("Content-Range: bytes {place}/10\r\n");
        assert!(head.contains(&place), "{head}");
    }
    assert_eq!(get("range: bytes=10-\r\n").await.0, "416");
    let (status, head, body) = ask("HEAD /a.mp3 HTTP/1.1\r\n\r\n".into()).await;
    assert_eq!((status.as_str(), body.as_str()), ("200", ""));
    assert!(head.contains("Content-Length: 10"));
    assert_eq!(ask("GET /b HTTP/1.1\r\n\r\n".into()).await.0, "404");
    assert_eq!(server.requests()[1], "GET /a.mp3 bytes=2-4");
    assert_eq!(server.requests().last().unwrap(), "GET /b");
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn answers_come_in_order_and_a_held_one_waits() {
    let answers = Answers::default();
    answers.pass();
    answers.fail(ErrorCode::Busy, "no");
    drop(answers.hold());
    assert!(answers.next().await.is_ok());
    assert!(answers.next().await.is_err());
    let forgotten = tokio::time::timeout(Duration::from_secs(60), answers.next()).await;
    assert!(forgotten.is_err());
    let held = answers.hold();
    let waiting = answers.clone();
    let call = tokio::task::spawn_local(async move { waiting.next().await });
    settle().await;
    assert!(!call.is_finished() && !held.is_cancelled());
    held.fail(ErrorCode::Closed, "gone");
    assert_eq!(call.await.unwrap().unwrap_err().code, ErrorCode::Closed);
}
