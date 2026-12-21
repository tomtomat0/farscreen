//! Port of `test/raop/raop.test.ts`: whole sessions against the mock receiver, on 127.0.0.1 and in
//! real time. The wire formats, the plan and the jitter buffer are tested in the crate itself.

mod mock;

use aws_lc_rs::encoding::AsDer;
use aws_lc_rs::rsa::{
    KeyPair, KeySize, OaepPrivateDecryptingKey, PrivateDecryptingKey, PublicKeyComponents,
};
use aws_lc_rs::signature::KeyPair as _;
use farscreen_core::{
    MediaTime, PcmBlock, PcmWriter, RaopClient, RaopClosed, RaopSession, RaopTarget,
};
use farscreen_crypto::raop::RsaKey;
use farscreen_model::ErrorCode;
use farscreen_raop::{OpenedSession, Raop, RaopOptions};
use mock::{Mock, MockOptions};
use std::collections::{BTreeMap, HashMap};
use std::net::TcpListener;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// Tests that measure timing run one at a time.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const SHAIRPORT: &[(&str, &str)] = &[
    ("sf", "0x4"),
    ("am", "ShairportSync"),
    ("vs", "105.1"),
    ("tp", "TCP,UDP"),
    ("vn", "65537"),
    ("md", "0,1,2"),
    ("ss", "16"),
    ("sr", "44100"),
    ("da", "true"),
    ("sv", "false"),
    ("et", "0,1"),
    ("ek", "1"),
    ("cn", "0,1"),
    ("ch", "2"),
    ("txtvers", "1"),
    ("pw", "false"),
];

fn txt(base: &[(&str, &str)], changes: &[(&str, &str)]) -> BTreeMap<String, String> {
    let mut map: BTreeMap<String, String> = base
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    for (k, v) in changes {
        map.insert((*k).to_owned(), (*v).to_owned());
    }
    map
}

fn clear_txt() -> BTreeMap<String, String> {
    txt(SHAIRPORT, &[("et", "0"), ("ek", "0")])
}

struct TestKey {
    modulus: Vec<u8>,
    exponent: Vec<u8>,
    private: Arc<OaepPrivateDecryptingKey>,
}

/// One RSA pair for all tests: making one is slow.
fn test_key() -> &'static TestKey {
    static KEY: OnceLock<TestKey> = OnceLock::new();
    KEY.get_or_init(|| {
        let pair = KeyPair::generate(KeySize::Rsa2048).expect("key");
        let public = PublicKeyComponents::<Vec<u8>>::from(pair.public_key());
        let der = pair.as_der().expect("pkcs8");
        let private = PrivateDecryptingKey::from_pkcs8(der.as_ref()).expect("private key");
        TestKey {
            modulus: public.n,
            exponent: public.e,
            private: Arc::new(OaepPrivateDecryptingKey::new(private).expect("oaep")),
        }
    })
}

fn options() -> RaopOptions {
    let key = test_key();
    RaopOptions {
        sync_interval: Duration::from_millis(250),
        keep_alive: Duration::from_millis(300),
        rsa_key: Some(Rc::new(
            RsaKey::new(&key.modulus, &key.exponent).expect("rsa"),
        )),
        ..RaopOptions::default()
    }
}

fn client() -> Raop {
    Raop::with_options(options())
}

fn target(port: u16, txt: BTreeMap<String, String>, password: Option<&str>) -> RaopTarget {
    RaopTarget {
        host: "127.0.0.1".into(),
        port,
        name: "Kitchen".into(),
        txt,
        password: password.map(str::to_owned),
    }
}

async fn open(
    raop: &Raop,
    target: RaopTarget,
    volume: f64,
    name: &str,
) -> farscreen_core::Result<OpenedSession> {
    raop.open_session(target, volume, name.into()).await
}

async fn sleep(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

async fn until(what: &str, mut ok: impl FnMut() -> bool, ms: u64) {
    let end = Instant::now() + Duration::from_millis(ms);
    while !ok() && Instant::now() < end {
        sleep(10).await;
    }
    assert!(ok(), "condition not reached: {what}");
}

type Writer = Box<dyn PcmWriter>;

fn random_packet() -> Vec<i16> {
    let mut bytes = [0u8; 1408];
    aws_lc_rs::rand::fill(&mut bytes).expect("random");
    bytes
        .chunks(2)
        .map(|b| i16::from_le_bytes([b[0], b[1]]))
        .collect()
}

/// Feeds random sound like the engine, one block of 352 pairs at a time, on a thread of its own.
/// Returns the writer and the packets written.
async fn feed(mut writer: Writer, ms: u64, rate: f64) -> (Writer, Vec<Vec<i16>>) {
    let (done, answer) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let mut written = Vec::new();
        let start = Instant::now();
        let mut frames = 0u64;
        while start.elapsed() < Duration::from_millis(ms) {
            let packet = random_packet();
            writer.write(PcmBlock {
                samples: packet.clone().into(),
                first_frame: frames,
                silent: false,
                captured: MediaTime(0),
            });
            written.push(packet);
            frames += 352;
            let due = start + Duration::from_secs_f64(frames as f64 / 44_100.0 / rate);
            std::thread::sleep(due.saturating_duration_since(Instant::now()));
        }
        let _ = done.send((writer, written));
    });
    answer.await.expect("the feeder ends")
}

/// Every packet received that is not silence must be one we wrote, in order. Returns how many.
#[track_caller]
fn match_in_order(received: &[Vec<i16>], written: &[Vec<i16>]) -> usize {
    let index: HashMap<&[i16], usize> = written
        .iter()
        .enumerate()
        .map(|(i, p)| (p.as_slice(), i))
        .collect();
    let mut last = None;
    let mut matched = 0;
    for packet in received {
        if packet.iter().all(|s| *s == 0) {
            continue;
        }
        let Some(&i) = index.get(packet.as_slice()) else {
            let at = received.iter().position(|p| p == packet).unwrap_or(0);
            panic!(
                "received PCM that was never written: #{at} of {}, head {:?}",
                received.len(),
                &packet[..packet.len().min(6)]
            );
        };
        assert!(last.is_none_or(|last| i > last), "PCM out of order");
        last = Some(i);
        matched += 1;
    }
    matched
}

fn pcm_of(m: &Mock, from: usize) -> Vec<Vec<i16>> {
    m.st().audio[from..].iter().map(|p| p.pcm.clone()).collect()
}

fn code_of<T>(result: farscreen_core::Result<T>) -> ErrorCode {
    match result {
        Ok(_) => panic!("it should have failed"),
        Err(error) => error.code,
    }
}

// ---- full flow against the mock receiver ---------------------------------------------------------

#[tokio::test(flavor = "local")]
async fn streams_alac_in_real_time_with_sync_timing_resend_volume_flush_keep_alive_and_teardown() {
    let _serial = SERIAL.lock().await;
    let m = Mock::start(MockOptions::default());
    let OpenedSession { link, session } =
        open(&client(), target(m.port, clear_txt(), None), 0.5, "Desk PC")
            .await
            .expect("open");
    let mut closed = link.closed;
    assert_eq!(link.sound.sample_rate, 44_100);
    assert_eq!(link.sound.block_frames, 352);
    let writer = link.sound.writer;
    {
        let st = m.st();
        assert_eq!(
            st.methods(),
            ["OPTIONS", "ANNOUNCE", "SETUP", "RECORD", "SET_PARAMETER"]
        );
        let announce = &st.requests[1];
        assert_eq!(announce.headers["x-apple-client-name"], "Desk PC");
        let id = announce
            .uri
            .strip_prefix("rtsp://127.0.0.1/")
            .expect("session URI");
        assert!(!id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()));
        let body = String::from_utf8_lossy(&announce.body).into_owned();
        let start = format!(
            "v=0\r\no=iTunes {id} 0 IN IP4 127.0.0.1\r\ns=iTunes\r\nc=IN IP4 127.0.0.1\r\n"
        );
        assert!(body.starts_with(&start), "{body}");
        assert!(!body.contains("rsaaeskey"));
        assert_eq!(st.requests[0].headers["cseq"], "1");
        assert_eq!(st.requests[4].headers["cseq"], "5");
        assert_eq!(st.volumes, [-15.0]);
        assert!(!st.encrypted);
    }

    let started = Instant::now();
    let (writer, written) = feed(writer, 1200, 1.0).await;
    let elapsed = started.elapsed();
    until("a timing exchange", || !m.st().timing.is_empty(), 3000).await;
    {
        let st = m.st();
        assert!(
            st.timing
                .iter()
                .all(|t| t.origin_echo && t.rtt < Duration::from_millis(500))
        );

        // Pacing: one packet per 7.98 ms from the start of the session.
        let count = st.audio.len() as f64;
        let expected = elapsed.as_secs_f64() * 1000.0 / (352.0 * 1000.0 / 44_100.0);
        assert!(
            count >= expected - 15.0 && count <= expected + 40.0,
            "packets {count}, expected about {expected}"
        );
        let largest = st
            .audio
            .windows(2)
            .map(|w| w[1].at - w[0].at)
            .max()
            .unwrap_or_default();
        assert!(
            largest < Duration::from_millis(300),
            "largest gap {largest:?}"
        );
    }

    // Every packet of ours arrived intact and in order (silence while priming).
    let matched = match_in_order(&pcm_of(&m, 0), &written);
    assert!(
        matched + 12 >= written.len(),
        "matched {matched} of {}, {:?}, {} lost at the receiver",
        written.len(),
        session.stats(),
        m.st().errors.len()
    );

    {
        let st = m.st();
        // First packet = RECORD's RTP-Info; sync describes the next packet, latency 11025.
        let record = st.record.expect("RECORD");
        assert_eq!(st.audio[0].seq, record.seq);
        assert_eq!(st.audio[0].ts, record.rtptime);
        assert!(st.syncs.len() >= 4);
        assert!(st.syncs[0].first && st.syncs[1..].iter().all(|s| !s.first));
        assert!(st.syncs.iter().all(|s| s.latency == 11025));
        assert_eq!(st.syncs[0].head_ts, record.rtptime);
        for sync in &st.syncs {
            assert!(
                st.audio.iter().any(|p| p.ts == sync.head_ts),
                "sync names a sent packet"
            );
        }
        let (a, b) = (&st.syncs[0], &st.syncs[st.syncs.len() - 1]);
        let ntp_delta = b.ntp_ms - a.ntp_ms;
        let ts_delta = f64::from(b.head_ts.wrapping_sub(a.head_ts)) / 44.1;
        assert!(
            (ntp_delta - ts_delta).abs() < 1.0,
            "sync clock {ntp_delta} ms vs stream {ts_delta} ms"
        );
    }

    // Retransmission of a packet still in the backlog.
    let probe = {
        let st = m.st();
        st.audio[st.audio.len() - 20].clone()
    };
    m.request_resend(probe.seq, 2);
    until("two resent", || m.st().resent.len() == 2, 3000).await;
    {
        let st = m.st();
        assert_eq!(st.resent[0].pcm, probe.pcm);
        assert_eq!(st.resent[0].seq, probe.seq);
    }
    m.request_resend(probe.seq.wrapping_add(30_000), 1);

    session.set_volume(0.0).await.expect("volume");
    session.set_volume(1.0).await.expect("volume");
    assert_eq!(m.st().volumes, [-15.0, -144.0, 0.0]);

    // FLUSH: marker and a 0x90 sync at exactly the announced position, then the stream goes on.
    let before = m.st().audio.len();
    let mut writer = writer;
    writer.flush();
    writer.flush();
    until(
        "one flush and more sound",
        || {
            let st = m.st();
            st.flushes.len() == 1 && st.audio.len() > before + 20
        },
        3000,
    )
    .await;
    let resumed = {
        let st = m.st();
        let flush = st.flushes[0];
        let resumed = 1 + st.audio[1..]
            .iter()
            .position(|p| p.marker)
            .expect("a marker after the flush");
        assert_eq!(st.audio[resumed].seq, flush.seq);
        assert_eq!(st.audio[resumed].ts, flush.rtptime);
        assert!(
            st.syncs
                .iter()
                .any(|s| s.first && s.head_ts == flush.rtptime)
        );
        resumed
    };
    // The writer flushes on its own thread, so a packet or two of the first feed may still go
    // out between `before` and the flush; after the marker only new sound may come.
    assert!(match_in_order(&pcm_of(&m, before)[..resumed - before], &written) <= 2);
    let (mut writer, written2) = feed(writer, 300, 1.0).await;
    assert!(match_in_order(&pcm_of(&m, resumed), &written2) > 10);

    until(
        "keep-alive",
        || m.st().methods().iter().filter(|x| *x == "OPTIONS").count() >= 3,
        3000,
    )
    .await;
    assert_eq!(m.st().errors, Vec::<String>::new());
    assert_eq!(
        m.st().resent.len(),
        2,
        "nothing for a packet the backlog no longer has"
    );

    tokio::join!(session.close(), session.close(), session.close());
    {
        let st = m.st();
        let last = st.requests.last().expect("requests");
        assert_eq!(last.method, "TEARDOWN");
        assert_eq!(last.headers["session"], "1");
        assert_eq!(st.methods().iter().filter(|x| *x == "TEARDOWN").count(), 1);
    }
    writer.write(PcmBlock {
        samples: vec![0i16; 704].into(),
        first_frame: 0,
        silent: true,
        captured: MediaTime(0),
    });
    writer.flush();
    session
        .set_volume(0.3)
        .await
        .expect("nothing to change after close");
    let after = m.st().audio.len();
    sleep(100).await;
    assert_eq!(m.st().audio.len(), after, "nothing is sent after close");
    assert_eq!(
        closed.recv().await,
        None,
        "our own close is not reported as a receiver close"
    );
    m.close();
}

#[tokio::test(flavor = "local")]
async fn et1_aes_encrypted_alac_with_the_rsa_wrapped_key_and_lost_packets_are_resent() {
    let _serial = SERIAL.lock().await;
    let m = Mock::start(MockOptions {
        rsa: Some(test_key().private.clone()),
        drop_every: 15,
        auto_resend: true,
        ..MockOptions::default()
    });
    let opened = open(
        &client(),
        target(m.port, txt(SHAIRPORT, &[]), None),
        1.0,
        "x",
    )
    .await
    .expect("open");
    {
        let st = m.st();
        let body = String::from_utf8_lossy(&st.requests[1].body).into_owned();
        let lines: Vec<&str> = body.split("\r\n").collect();
        let key = lines[lines.len() - 3]
            .strip_prefix("a=rsaaeskey:")
            .expect("key line");
        let iv = lines[lines.len() - 2]
            .strip_prefix("a=aesiv:")
            .expect("iv line");
        let base64 = |s: &str| {
            s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/')
        };
        assert!(key.len() == 342 && base64(key), "{key}");
        assert!(iv.len() == 22 && base64(iv), "{iv}");
        assert_eq!(lines[lines.len() - 1], "");
    }
    let (_writer, written) = feed(opened.link.sound.writer, 700, 1.0).await;
    until(
        "lost packets resent",
        || {
            let st = m.st();
            st.resent.len() + 1 >= st.dropped.len() && st.dropped.len() > 5
        },
        3000,
    )
    .await;
    assert!(match_in_order(&pcm_of(&m, 0), &written) > 40);
    {
        let st = m.st();
        assert!(st.encrypted);
        for resent in &st.resent {
            assert_eq!(
                Some(&resent.pcm),
                st.dropped_pcm.get(&resent.seq),
                "resent packet decodes to the lost PCM"
            );
        }
        assert_eq!(st.errors, Vec::<String>::new());
    }
    opened.session.close().await;
    m.close();
}

#[tokio::test(flavor = "local")]
async fn l16_for_receivers_without_alac() {
    let _serial = SERIAL.lock().await;
    let m = Mock::start(MockOptions::default());
    let mut map = clear_txt();
    map.insert("cn".into(), "0".into());
    let opened = open(&client(), target(m.port, map, None), 1.0, "")
        .await
        .expect("open");
    let body = String::from_utf8_lossy(&m.st().requests[1].body).into_owned();
    assert!(body.contains("a=rtpmap:96 L16/44100/2\r\n"));
    assert!(
        !m.st().requests[1]
            .headers
            .contains_key("x-apple-client-name")
    );
    let (_writer, written) = feed(opened.link.sound.writer, 400, 1.0).await;
    assert!(m.st().l16);
    assert!(match_in_order(&pcm_of(&m, 0), &written) > 20);
    assert_eq!(m.st().errors, Vec::<String>::new());
    opened.session.close().await;
    m.close();
}

#[tokio::test(flavor = "local")]
async fn password_digest_on_every_request_missing_and_wrong_passwords() {
    let _serial = SERIAL.lock().await;
    let m = Mock::start(MockOptions {
        password: Some("secret".into()),
        ..MockOptions::default()
    });
    let map = txt(SHAIRPORT, &[("et", "0"), ("ek", "0"), ("pw", "true")]);
    let raop = client();
    for (password, code, message) in [
        (
            None,
            ErrorCode::AuthRequired,
            "Kitchen asks for a password.",
        ),
        (
            Some("nope"),
            ErrorCode::AuthFailed,
            "The password for Kitchen is not correct.",
        ),
    ] {
        let result = open(&raop, target(m.port, map.clone(), password), 1.0, "").await;
        let Err(error) = result else {
            panic!("the receiver should ask for a password")
        };
        assert_eq!(error.code, code);
        assert_eq!(error.message, message);
    }
    let n = m.st().requests.len();
    let opened = open(&raop, target(m.port, map, Some("secret")), 1.0, "")
        .await
        .expect("open");
    {
        let st = m.st();
        let mine = &st.requests[n..];
        let methods: Vec<&str> = mine.iter().map(|r| r.method.as_str()).collect();
        assert_eq!(
            methods,
            [
                "OPTIONS",
                "ANNOUNCE",
                "ANNOUNCE",
                "SETUP",
                "RECORD",
                "SET_PARAMETER"
            ]
        );
        let cseqs: Vec<&str> = mine.iter().map(|r| r.headers["cseq"].as_str()).collect();
        assert_eq!(cseqs, ["1", "2", "3", "4", "5", "6"]);
        assert!(mine[2..].iter().all(|r| {
            r.headers
                .get("authorization")
                .is_some_and(|a| a.starts_with(r#"Digest username="iTunes", realm="raop""#))
        }));
    }
    let mut writer = opened.link.sound.writer;
    writer.flush();
    until("a flush", || m.st().flushes.len() == 1, 3000).await;
    assert!(
        m.st()
            .requests
            .last()
            .expect("flush")
            .headers
            .contains_key("authorization")
    );
    opened.session.close().await;
    assert_eq!(m.st().requests.last().expect("teardown").method, "TEARDOWN");
    assert_eq!(m.st().errors, Vec::<String>::new());
    m.close();
}

#[tokio::test(flavor = "local")]
async fn a_digest_challenge_without_a_quoted_realm_is_refused() {
    let _serial = SERIAL.lock().await;
    let m = Mock::start(MockOptions {
        password: Some("secret".into()),
        unquoted_realm: true,
        ..MockOptions::default()
    });
    let map = txt(SHAIRPORT, &[("et", "0"), ("ek", "0"), ("pw", "true")]);
    let result = open(&client(), target(m.port, map, Some("secret")), 1.0, "").await;
    let Err(error) = result else {
        panic!("refused")
    };
    assert_eq!(error.code, ErrorCode::AuthFailed);
    assert_eq!(error.message, "Kitchen did not accept the password.");
    assert_eq!(
        m.st().methods(),
        ["OPTIONS", "ANNOUNCE"],
        "no answer to the challenge"
    );
    m.close();
}

#[tokio::test(flavor = "local")]
async fn busy_receiver_pairing_only_receiver_auth_setup_retry_unreachable_host() {
    let _serial = SERIAL.lock().await;
    let raop = client();
    let busy = Mock::start(MockOptions {
        busy: true,
        ..MockOptions::default()
    });
    let Err(error) = open(&raop, target(busy.port, clear_txt(), None), 1.0, "").await else {
        panic!("busy")
    };
    assert_eq!(error.code, ErrorCode::Busy);
    assert!(error.message.contains("another device"));
    busy.close();

    let pairing = RaopTarget {
        host: "127.0.0.1".into(),
        port: 1,
        name: "TV".into(),
        txt: txt(&[("am", "AudioAccessory5,1")], &[]),
        password: None,
    };
    assert_eq!(
        code_of(open(&raop, pairing, 1.0, "").await),
        ErrorCode::Unsupported
    );

    let mfi = Mock::start(MockOptions {
        need_auth_setup: true,
        ..MockOptions::default()
    });
    let map = txt(&[("et", "0,4"), ("am", "Speaker1,1"), ("cn", "0,1")], &[]);
    let opened = open(&raop, target(mfi.port, map, None), 1.0, "")
        .await
        .expect("open");
    {
        let st = mfi.st();
        assert_eq!(st.connections, 2);
        assert_eq!(
            st.methods(),
            [
                "OPTIONS",
                "ANNOUNCE",
                "OPTIONS",
                "POST",
                "ANNOUNCE",
                "SETUP",
                "RECORD",
                "SET_PARAMETER"
            ]
        );
        assert_eq!(st.requests[3].uri, "/auth-setup");
        assert_eq!(st.requests[3].body.len(), 33);
    }
    opened.session.close().await;
    mfi.close();

    let blocked = Mock::start(MockOptions {
        need_auth_setup: true,
        ..MockOptions::default()
    });
    assert_eq!(
        code_of(open(&raop, target(blocked.port, clear_txt(), None), 1.0, "").await),
        ErrorCode::Unsupported
    );
    blocked.close();

    let port = {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.local_addr().expect("address").port()
    };
    let gone = RaopTarget {
        host: "127.0.0.1".into(),
        port,
        name: "Gone".into(),
        txt: BTreeMap::new(),
        password: None,
    };
    let Err(error) = Raop::new().open(gone, 1.0, String::new()).await else {
        panic!("unreachable")
    };
    assert_eq!(error.code, ErrorCode::Unreachable);
}

#[tokio::test(flavor = "local")]
async fn a_receiver_that_stops_answering_or_garbles_the_protocol_fails_open_cleanly() {
    let _serial = SERIAL.lock().await;
    let quick = Raop::with_options(RaopOptions {
        request_timeout: Duration::from_millis(200),
        ..options()
    });
    let silent = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = silent.local_addr().expect("address").port();
    let holder = std::thread::spawn(move || {
        let (stream, _) = silent.accept().expect("accept");
        std::thread::sleep(Duration::from_millis(600));
        drop(stream);
    });
    let mute = RaopTarget {
        host: "127.0.0.1".into(),
        port,
        name: "Mute".into(),
        txt: BTreeMap::new(),
        password: None,
    };
    let Err(error) = open(&quick, mute, 1.0, "").await else {
        panic!("silent")
    };
    assert_eq!(error.code, ErrorCode::Unreachable);
    assert!(
        error.message.contains("stopped answering"),
        "{}",
        error.message
    );
    let _ = holder.join();

    let garbage = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = garbage.local_addr().expect("address").port();
    let server = std::thread::spawn(move || {
        use std::io::{Read, Write};
        let (mut stream, _) = garbage.accept().expect("accept");
        let mut buffer = [0u8; 1024];
        if stream.read(&mut buffer).is_ok_and(|n| n > 0) {
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\n\r\n");
        }
        std::thread::sleep(Duration::from_millis(300));
    });
    let odd = RaopTarget {
        host: "127.0.0.1".into(),
        port,
        name: "Odd".into(),
        txt: BTreeMap::new(),
        password: None,
    };
    assert_eq!(
        code_of(open(&quick, odd, 1.0, "").await),
        ErrorCode::Rejected
    );
    let _ = server.join();
}

#[tokio::test(flavor = "local")]
async fn close_stops_sound_without_waiting_for_a_pending_volume_request() {
    let _serial = SERIAL.lock().await;
    let receiver = Mock::start(MockOptions {
        ignore_volume_changes: true,
        ..MockOptions::default()
    });
    let raop = Raop::with_options(RaopOptions {
        request_timeout: Duration::from_secs(5),
        teardown_timeout: Duration::from_millis(150),
        ..RaopOptions::default()
    });
    let opened = open(&raop, target(receiver.port, clear_txt(), None), 1.0, "")
        .await
        .unwrap();
    let session = opened.session;
    let volume = tokio::task::spawn_local(session.set_volume(0.5));
    until(
        "the pending volume request",
        || receiver.st().volumes.len() == 2,
        1000,
    )
    .await;
    tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(session.close(), session.close())
    })
    .await
    .expect("close has its own limit");
    let sent = session.stats().sent;
    sleep(100).await;
    assert_eq!(session.stats().sent, sent);
    let mut closed = opened.link.closed;
    assert_eq!(closed.recv().await, None);
    volume.await.unwrap().unwrap();
    receiver.close();
}

#[tokio::test(flavor = "local")]
async fn dropping_open_while_waiting_for_options_closes_the_socket() {
    use tokio::io::AsyncReadExt;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let raop = Raop::default();
    let port = listener.local_addr().unwrap().port();
    let mut opening = Box::pin(open(&raop, target(port, clear_txt(), None), 1.0, ""));
    let receive_options = async {
        let (mut peer, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            request.push(peer.read_u8().await.unwrap());
        }
        assert!(request.starts_with(b"OPTIONS * RTSP/1.0\r\n"));
        peer
    };
    let mut peer = tokio::select! {
        peer = tokio::time::timeout(Duration::from_secs(2), receive_options) => peer.unwrap(),
        _ = &mut opening => panic!("opening must wait for the receiver"),
    };
    drop(opening);
    let bytes = tokio::time::timeout(Duration::from_secs(1), peer.read(&mut [0; 1]))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(bytes, 0);
}

#[tokio::test(flavor = "local")]
async fn the_receiver_dropping_the_connection_is_reported_once_and_a_stalled_sender_bursts_or_restarts()
 {
    let _serial = SERIAL.lock().await;
    let m = Mock::start(MockOptions::default());
    let opened = open(&client(), target(m.port, clear_txt(), None), 1.0, "")
        .await
        .expect("open");
    let (session, mut closed) = (opened.session, opened.link.closed);
    let (writer, _) = feed(opened.link.sound.writer, 200, 1.0).await;

    // Blocking the core runtime does not block the dedicated pacer thread.
    let sent = session.stats().sent;
    std::thread::sleep(Duration::from_millis(350));
    assert!(session.stats().sent >= sent + 35);
    assert!(m.st().flushes.is_empty());

    // 300 ms late: the missed packets go out in a burst, no flush.
    let sent = session.stats().sent;
    let before = m.st().audio.len().saturating_sub(1);
    session.stall_sender(Duration::from_millis(300));
    sleep(500).await;
    assert_eq!(m.st().flushes.len(), 0, "a 300 ms stall is sent in a burst");
    assert!(
        session.stats().sent >= sent + 55,
        "the stream kept its rate: {:?}",
        session.stats()
    );
    {
        let st = m.st();
        let packets = &st.audio[before..];
        let gap = packets
            .windows(2)
            .position(|pair| pair[1].at - pair[0].at >= Duration::from_millis(200))
            .expect("the receiver saw the sender stall");
        assert!(packets[gap + 16].at - packets[gap + 1].at < Duration::from_millis(75));
        assert_eq!(st.errors, Vec::<String>::new());
    }

    // 700 ms late: flush and continue instead of bursting.
    session.stall_sender(Duration::from_millis(700));
    until(
        "a flush after the stall",
        || m.st().flushes.len() == 1,
        3000,
    )
    .await;
    let n = m.st().audio.len();
    until(
        "sound after the flush",
        || m.st().audio.len() > n + 10,
        3000,
    )
    .await;
    {
        let st = m.st();
        let flush = st.flushes[0];
        assert!(
            st.audio
                .iter()
                .any(|p| p.marker && p.seq == flush.seq && p.ts == flush.rtptime)
        );
        assert!(
            st.syncs
                .iter()
                .any(|s| s.first && s.head_ts == flush.rtptime)
        );
        assert_eq!(st.errors, Vec::<String>::new());
    }

    m.drop_connections();
    let event = tokio::time::timeout(Duration::from_secs(3), closed.recv())
        .await
        .expect("in time")
        .expect("an event");
    assert!(event.by_receiver);
    assert!(event.reason.contains("Kitchen"), "{}", event.reason);
    let sent = m.st().audio.len();
    sleep(80).await;
    assert_eq!(m.st().audio.len(), sent, "streaming stopped");
    session.close().await;
    session.close().await;
    assert_eq!(closed.recv().await, None::<RaopClosed>, "reported once");
    drop(writer);
    m.close();
}

#[tokio::test(flavor = "local")]
async fn drift_a_fast_source_is_trimmed_a_slow_one_is_padded_with_silence_the_rtp_clock_stays_steady()
 {
    let _serial = SERIAL.lock().await;
    let m = Mock::start(MockOptions::default());
    let small = Raop::with_options(RaopOptions {
        jitter_target: 3,
        jitter_high: 8,
        ..options()
    });
    let opened = open(&small, target(m.port, clear_txt(), None), 1.0, "")
        .await
        .expect("open");
    let session = opened.session;
    let (writer, fast) = feed(opened.link.sound.writer, 800, 1.3).await;
    assert!(session.stats().dropped > 0, "fast source: packets dropped");
    let before = session.stats().underruns;
    let (_writer, slow) = feed(writer, 800, 0.7).await;
    assert!(
        session.stats().underruns > before,
        "slow source: underruns filled with silence"
    );
    let all: Vec<Vec<i16>> = fast.into_iter().chain(slow).collect();
    assert!(match_in_order(&pcm_of(&m, 0), &all) > 100);
    assert_eq!(m.st().errors, Vec::<String>::new());
    assert_eq!(m.st().flushes.len(), 0);
    session.close().await;
    m.close();
}

/// The acceptance run of WP10: a minute of sound with a flush, a volume change and losses, and no
/// broken rule at the receiver.
#[tokio::test(flavor = "local")]
#[ignore = "runs 60 s"]
async fn a_minute_of_sound_breaks_no_rule() {
    let _serial = SERIAL.lock().await;
    let m = Mock::start(MockOptions {
        rsa: Some(test_key().private.clone()),
        drop_every: 50,
        auto_resend: true,
        ..MockOptions::default()
    });
    let opened = open(
        &client(),
        target(m.port, txt(SHAIRPORT, &[]), None),
        0.5,
        "Desk PC",
    )
    .await
    .expect("open");
    let mut writer = opened.link.sound.writer;
    let mut written = Vec::new();
    for round in 0..6 {
        let (back, mut more) = feed(writer, 10_000, 1.0).await;
        writer = back;
        written.append(&mut more);
        if round == 2 {
            writer.flush();
        }
        opened
            .session
            .set_volume(0.1 * f64::from(round))
            .await
            .expect("volume");
    }
    {
        let st = m.st();
        assert_eq!(st.errors, Vec::<String>::new());
        assert_eq!(st.flushes.len(), 1);
        assert!(
            st.resent.len() + 2 >= st.dropped.len(),
            "resent {} of {}",
            st.resent.len(),
            st.dropped.len()
        );
        let expected = 60_000.0 / (352.0 * 1000.0 / 44_100.0);
        let count = (st.audio.len() + st.dropped.len() + st.late as usize) as f64;
        assert!(
            (count - expected).abs() < 200.0,
            "packets {count}, expected about {expected}"
        );
    }
    assert!(match_in_order(&pcm_of(&m, 0), &written) > 7000);
    opened.session.close().await;
    m.close();
}

#[tokio::test(flavor = "local")]
#[ignore = "requires Node with TypeScript support and runs 60 s"]
async fn typescript_peer_reports_no_broken_rule_for_a_minute() {
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, BufReader};

    let _serial = SERIAL.lock().await;
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/peer.mts");
    let mut command = tokio::process::Command::new("node");
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let mut child = command
        .arg(script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("start the TypeScript receiver");
    let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
    let ready = tokio::time::timeout(Duration::from_secs(5), output.next_line())
        .await
        .unwrap()
        .unwrap()
        .expect("the receiver's address");
    let ready = farscreen_model::json::parse(&ready).unwrap();
    let port = u16::try_from(ready["port"].as_u64().unwrap()).unwrap();
    let mut opened = open(
        &Raop::default(),
        target(port, clear_txt(), Some("loopback-test")),
        0.5,
        "Desk PC",
    )
    .await
    .unwrap();
    let (writer, _) = feed(opened.link.sound.writer, 30_000, 1.0).await;
    let mut writer = writer;
    writer.flush();
    opened.session.set_volume(1.0).await.unwrap();
    let (_writer, _) = feed(writer, 30_000, 1.0).await;
    opened.session.close().await;
    assert_eq!(opened.link.closed.recv().await, None);

    drop(child.stdin.take());
    let report = tokio::time::timeout(Duration::from_secs(5), output.next_line())
        .await
        .unwrap()
        .unwrap()
        .expect("the receiver's report");
    assert!(
        tokio::time::timeout(Duration::from_secs(5), child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    let report = farscreen_model::json::parse(&report).unwrap();
    assert!(report["errors"].as_array().unwrap().is_empty(), "{report}");
    let count = |key| report[key].as_u64().unwrap();
    assert!(
        (7400..7700).contains(&(count("audio") + count("dropped"))),
        "{report}"
    );
    assert!(count("nonSilent") > 7000, "{report}");
    assert!(
        count("timing") >= 1 && report["timingValid"] == true,
        "{report}"
    );
    assert!(
        count("dropped") > 100 && count("resent") + 2 >= count("dropped"),
        "{report}"
    );
    assert_eq!(report["resendValid"], true, "{report}");
    assert!(count("keepAlives") >= 2, "{report}");
    assert_eq!(
        report["volumes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_f64().unwrap())
            .collect::<Vec<_>>(),
        [-15.0, 0.0]
    );
    assert_eq!(count("flushes"), 1, "{report}");
    assert_eq!(report["flushPositionValid"], true, "{report}");
    assert_eq!(report["lastRequest"], "TEARDOWN", "{report}");
    println!("TypeScript peer: {report}");
}
