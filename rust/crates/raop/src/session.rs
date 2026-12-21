//! One session: OPTIONS, [auth-setup], ANNOUNCE, SETUP, RECORD, volume, then sound in real time
//! until `close()` (TEARDOWN) or until the receiver goes away.

use crate::pacer::{self, FlushAt, PacerHandle, PacerSetup, StreamSetup, StreamStats};
use crate::packets::{SessionClock, timing_reply, volume_body};
use crate::plan::{Codec, Crypto, Plan, can_stream, plan_for};
use crate::rtsp::{self, Lost, Request, Response, Rtsp, RtspOptions};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use farscreen_core::{
    EventSender, Lease, PcmTarget, RaopClient, RaopClosed, RaopLink, RaopNeeds, RaopSession,
    RaopTarget, Result, Task, events, spawn_scoped,
};
use farscreen_crypto::raop::{AudioCipher, RsaKey, auth_setup_body};
use farscreen_crypto::system_random;
use farscreen_model::{ErrorCode, FarscreenError};
use std::collections::BTreeMap;
use std::io;
use std::net::{IpAddr, UdpSocket};
use std::rc::Rc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

/// Settings; [`Default`] has the values of the program, tests change them.
#[derive(Clone)]
pub struct RaopOptions {
    /// Latency in sync packets, in frames. Receivers add 11025 on top, so 11025 gives about 0.5 s
    /// on receivers like shairport-sync.
    pub sync_latency: u32,
    /// Time between sync packets.
    pub sync_interval: Duration,
    /// Time between keep-alive requests.
    pub keep_alive: Duration,
    /// Longest wait for the TCP connection.
    pub connect_timeout: Duration,
    /// Longest wait for one RTSP answer.
    pub request_timeout: Duration,
    /// Longest wait for the TEARDOWN answer when closing.
    pub teardown_timeout: Duration,
    /// In place of the AirPort Express key (tests use a key of their own).
    pub rsa_key: Option<Rc<RsaKey>>,
    /// The jitter buffer starts after this many packets of 352 pairs ...
    pub jitter_target: usize,
    /// ... and drops back to it above this many.
    pub jitter_high: usize,
}

impl Default for RaopOptions {
    fn default() -> Self {
        Self {
            sync_latency: 11_025,
            sync_interval: Duration::from_secs(1),
            keep_alive: Duration::from_secs(25),
            connect_timeout: Duration::from_secs(5),
            request_timeout: Duration::from_secs(5),
            teardown_timeout: Duration::from_secs(1),
            rsa_key: None,
            jitter_target: 5,
            jitter_high: 32,
        }
    }
}

/// The AirPlay 1 sound client, core's [`RaopClient`].
#[derive(Clone, Default)]
pub struct Raop {
    options: RaopOptions,
}

/// A session as [`Raop::open_session`] gives it: the link for the pipeline and the session itself.
pub struct OpenedSession {
    /// What the pipeline sends sound to.
    pub link: RaopLink,
    /// The session, for stats and tests.
    pub session: Rc<Session>,
}

impl Raop {
    /// With the settings of the program.
    pub fn new() -> Self {
        Self::default()
    }

    /// With other settings.
    pub fn with_options(options: RaopOptions) -> Self {
        Self { options }
    }

    /// Like [`RaopClient::open`], with access to the concrete session. Sound starts at once:
    /// silence until the writer gets samples, and whenever it runs dry.
    pub fn open_session(
        &self,
        target: RaopTarget,
        volume: f64,
        client_name: String,
    ) -> Task<Result<OpenedSession>> {
        let options = self.options.clone();
        Box::pin(async move { open(target, volume, client_name, options).await })
    }
}

impl RaopClient for Raop {
    fn can_stream(
        &self,
        txt: &BTreeMap<String, String>,
    ) -> std::result::Result<(), (RaopNeeds, String)> {
        can_stream(txt)
    }

    fn open(&self, target: RaopTarget, volume: f64, client_name: String) -> Task<Result<RaopLink>> {
        let opening = self.open_session(target, volume, client_name);
        Box::pin(async move { Ok(opening.await?.link) })
    }
}

/// ANNOUNCE was refused with 403 by a receiver that lists MFi: try again with auth-setup.
enum Failed {
    RetryWithAuthSetup,
    Error(FarscreenError),
}

impl From<FarscreenError> for Failed {
    fn from(error: FarscreenError) -> Self {
        Self::Error(error)
    }
}

fn pairing_refused(name: &str) -> FarscreenError {
    FarscreenError::new(
        ErrorCode::Unsupported,
        format!(
            "{name} refused the connection. It may require pairing, which Farscreen does not support yet."
        ),
    )
}

fn status_error(name: &str, step: &str, response: &Response) -> FarscreenError {
    match response.code {
        453 => FarscreenError::new(
            ErrorCode::Busy,
            format!("{name} is playing audio from another device."),
        ),
        403 => pairing_refused(name),
        code => FarscreenError::new(
            ErrorCode::Rejected,
            format!("{name} refused to {step} (error {code})."),
        ),
    }
}

/// Values of the `Transport` header, names in lower case.
pub fn parse_transport(value: &str) -> BTreeMap<String, String> {
    value
        .split(';')
        .filter_map(|part| {
            let (name, value) = part.split_once('=')?;
            let name = name.trim();
            (!name.is_empty()).then(|| (name.to_ascii_lowercase(), value.trim().to_owned()))
        })
        .collect()
}

fn port(value: Option<&String>) -> Option<u16> {
    value?.parse::<u16>().ok().filter(|port| *port > 0)
}

const ALAC_FMTP: &str =
    "a=rtpmap:96 AppleLossless\r\na=fmtp:96 352 0 16 40 10 14 2 255 0 0 44100\r\n";
const L16_FMTP: &str = "a=rtpmap:96 L16/44100/2\r\n";

fn sdp(rtsp: &Rtsp, plan: &Plan, cipher: Option<&AudioCipher>) -> String {
    let address = |ip: IpAddr| match ip {
        IpAddr::V4(v4) => format!("IN IP4 {v4}"),
        IpAddr::V6(v6) => format!("IN IP6 {v6}"),
    };
    let mut sdp = format!(
        "v=0\r\no=iTunes {} 0 {}\r\ns=iTunes\r\nc={}\r\nt=0 0\r\nm=audio 0 RTP/AVP 96\r\n",
        rtsp.session_id(),
        address(rtsp.local()),
        address(rtsp.remote())
    );
    sdp.push_str(match plan.codec {
        Codec::Alac => ALAC_FMTP,
        Codec::L16 => L16_FMTP,
    });
    if let Some(cipher) = cipher {
        sdp.push_str(&format!(
            "a=rsaaeskey:{}\r\na=aesiv:{}\r\n",
            STANDARD_NO_PAD.encode(&cipher.wrapped_key),
            STANDARD_NO_PAD.encode(cipher.iv)
        ));
    }
    sdp
}

fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0; N];
    system_random(&mut bytes);
    bytes
}

fn client_header(name: &str) -> String {
    let units: Vec<_> = name
        .encode_utf16()
        .take(100)
        .map(|unit| match unit {
            0x0a | 0x0d => 0x20,
            _ => unit,
        })
        .collect();
    String::from_utf16_lossy(&units)
}

async fn open(
    target: RaopTarget,
    volume: f64,
    client_name: String,
    options: RaopOptions,
) -> Result<OpenedSession> {
    let plan = plan_for(&target.txt)
        .map_err(|(_, reason)| FarscreenError::new(ErrorCode::Unsupported, reason))?;
    let name = if target.name.is_empty() {
        target.host.clone()
    } else {
        target.name.clone()
    };
    if target.port == 0 {
        return Err(FarscreenError::new(
            ErrorCode::Invalid,
            format!("{name} has no valid AirPlay port."),
        ));
    }
    let try_once = |force| attempt(&target, &name, plan, force, volume, &client_name, &options);
    match try_once(false).await {
        Ok(opened) => Ok(opened),
        Err(Failed::Error(error)) => Err(error),
        Err(Failed::RetryWithAuthSetup) => {
            tracing::info!("{name} refused ANNOUNCE, retrying with auth-setup");
            match try_once(true).await {
                Ok(opened) => Ok(opened),
                Err(Failed::Error(error)) => Err(error),
                Err(Failed::RetryWithAuthSetup) => Err(pairing_refused(&name)),
            }
        }
    }
}

/// Windows' error for a datagram larger than the receive buffer.
const WSAEMSGSIZE: i32 = 10040;

/// Answers timing requests from the receiver; must run before SETUP.
async fn answer_timing(socket: UdpSocket, clock: SessionClock, receiver: IpAddr) -> Result<()> {
    let internal = |error: io::Error| {
        FarscreenError::new(ErrorCode::Internal, "The timing socket failed.").with_source(error)
    };
    socket.set_nonblocking(true).map_err(internal)?;
    let socket = tokio::net::UdpSocket::from_std(socket).map_err(internal)?;
    let mut buffer = [0u8; 128];
    loop {
        match socket.recv_from(&mut buffer).await {
            Ok((size, from)) => {
                if from.ip().to_canonical() != receiver {
                    continue;
                }
                if let Some(reply) = timing_reply(&buffer[..size], clock.now()) {
                    let _ = socket.send_to(&reply, from).await;
                }
            }
            // Windows reports an ICMP answer to an earlier send here, and a datagram larger than
            // the buffer (from anybody); the socket still works.
            Err(error)
                if error.kind() == io::ErrorKind::ConnectionReset
                    || error.raw_os_error() == Some(WSAEMSGSIZE) => {}
            Err(error) => return Err(internal(error)),
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn attempt(
    target: &RaopTarget,
    name: &str,
    plan: Plan,
    force_auth_setup: bool,
    volume: f64,
    client_name: &str,
    options: &RaopOptions,
) -> std::result::Result<OpenedSession, Failed> {
    let unreachable = |error: io::Error| {
        FarscreenError::new(
            ErrorCode::Unreachable,
            format!("Could not start AirPlay audio on {name}."),
        )
        .with_source(error)
    };
    let clock = SessionClock::new();
    let stream = rtsp::connect(&target.host, target.port, options.connect_timeout, name).await?;
    let (client, lost) = Rtsp::new(
        stream,
        RtspOptions {
            name: name.to_owned(),
            password: target.password.clone(),
            digest_uppercase: plan.digest_uppercase,
            request_timeout: options.request_timeout,
        },
    )
    .map_err(unreachable)?;
    // Sockets on the address that reaches the receiver, never on all of them.
    let audio = UdpSocket::bind(client.local_udp()).map_err(unreachable)?;
    let control = UdpSocket::bind(client.local_udp()).map_err(unreachable)?;
    let timing = UdpSocket::bind(client.local_udp()).map_err(unreachable)?;
    let control_port = control.local_addr().map_err(unreachable)?.port();
    let timing_port = timing.local_addr().map_err(unreachable)?.port();
    let timing = spawn_scoped("RAOP timing", answer_timing(timing, clock, client.remote()));

    let first = client.request(Request::new("OPTIONS").uri("*")).await?;
    if first.code == 453 {
        return Err(status_error(name, "connect", &first).into());
    }

    if plan.auth_setup || force_auth_setup {
        let body = auth_setup_body(system_random).map_err(|error| {
            FarscreenError::new(
                ErrorCode::Internal,
                "Could not prepare the AirPlay connection.",
            )
            .with_source(error)
        })?;
        let request = Request::new("POST")
            .uri("/auth-setup")
            .body("application/octet-stream", body.to_vec());
        let response = client.request(request).await?;
        if response.code != 200 {
            tracing::debug!("auth-setup answered {}", response.code);
        }
    }

    let cipher = match plan.crypto {
        Crypto::Clear => None,
        Crypto::Rsa => {
            let encryption = |error| {
                FarscreenError::new(ErrorCode::Internal, "Could not encrypt the sound.")
                    .with_source(error)
            };
            let cipher = match &options.rsa_key {
                Some(key) => AudioCipher::new(key, system_random),
                None => AudioCipher::new(&RsaKey::airport().map_err(encryption)?, system_random),
            };
            Some(cipher.map_err(encryption)?)
        }
    };
    let client_name = client_header(client_name);
    let mut announce =
        Request::new("ANNOUNCE").body("application/sdp", sdp(&client, &plan, cipher.as_ref()));
    if !client_name.is_empty() {
        announce = announce.header("X-Apple-Client-Name", client_name);
    }
    let announced = client.request(announce).await?;
    if announced.code == 403 && plan.mfi && !plan.auth_setup && !force_auth_setup {
        return Err(Failed::RetryWithAuthSetup);
    }
    if announced.code != 200 {
        return Err(status_error(name, "start the audio session", &announced).into());
    }

    let transport = format!(
        "RTP/AVP/UDP;unicast;interleaved=0-1;mode=record;control_port={control_port};timing_port={timing_port}"
    );
    let setup = client
        .request(Request::new("SETUP").header("Transport", transport))
        .await?;
    if setup.code != 200 {
        return Err(status_error(name, "set up the audio stream", &setup).into());
    }
    let ports = parse_transport(setup.header("transport").unwrap_or_default());
    let (Some(audio_port), Some(receiver_control)) = (
        port(ports.get("server_port")),
        port(ports.get("control_port")),
    ) else {
        return Err(FarscreenError::new(
            ErrorCode::Rejected,
            format!("{name} did not say where to send the audio."),
        )
        .into());
    };
    let token = setup
        .header("session")
        .unwrap_or_default()
        .split(';')
        .next()
        .unwrap_or_default()
        .trim();
    if !token.is_empty() && !token.contains(['\r', '\n']) {
        client.set_session(token.to_owned());
    }
    if setup.header("audio-jack-status").is_some_and(|status| {
        status
            .trim_start()
            .to_ascii_lowercase()
            .starts_with("disconnected")
    }) {
        tracing::warn!("{name} reports that nothing is plugged into its audio output");
    }

    let seq_start = u16::from_be_bytes(random());
    let rtp_start = u32::from_be_bytes(random());
    let packet_ms = 352.0 * 1000.0 / 44_100.0;
    let sync_every = (options.sync_interval.as_secs_f64() * 1000.0 / packet_ms)
        .round()
        .max(1.0) as u64;
    let encrypted = cipher.is_some();
    let stream = StreamSetup {
        codec: plan.codec,
        cipher,
        ssrc: u32::from_be_bytes(random()),
        seq_start,
        rtp_start,
        sync_every,
        sync_latency: options.sync_latency,
    };

    let record = client
        .request(
            Request::new("RECORD")
                .header("Range", "npt=0-")
                .header("RTP-Info", format!("seq={seq_start};rtptime={rtp_start}")),
        )
        .await?;
    if record.code != 200 {
        return Err(status_error(name, "start playing", &record).into());
    }
    let latency = record
        .header("audio-latency")
        .map(|frames| format!(", receiver latency {frames} frames"))
        .unwrap_or_default();
    tracing::info!(
        "streaming to {name} ({}{}{latency})",
        match plan.codec {
            Codec::Alac => "alac",
            Codec::L16 => "l16",
        },
        if encrypted { ", encrypted" } else { "" }
    );

    let (writer, input) = pacer::writer();
    let (to_session, flushes) = mpsc::channel(4);
    let pacer = pacer::start(
        PacerSetup {
            audio,
            control,
            receiver: client.remote_udp(),
            audio_port,
            control_port: receiver_control,
            stream,
            clock,
            jitter_target: options.jitter_target,
            jitter_high: options.jitter_high,
            to_session,
        },
        input,
    )
    .map_err(unreachable)?;
    let (closed_sender, closed) = events();
    let session = Session::start(SessionParts {
        name: name.to_owned(),
        rtsp: client.clone(),
        pacer,
        flushes,
        lost,
        closed: closed_sender,
        timing,
        keep_alive: options.keep_alive,
        teardown_timeout: options.teardown_timeout,
    });

    let set_volume = async {
        let response = client
            .request(Request::new("SET_PARAMETER").body("text/parameters", volume_body(volume)))
            .await?;
        if response.code != 200 {
            tracing::debug!("initial volume answered {}", response.code);
        }
        if !client.is_open() {
            return Err(FarscreenError::new(
                ErrorCode::Closed,
                format!("{name} closed the connection."),
            ));
        }
        Ok(())
    };
    if let Err(error) = set_volume.await {
        session.close().await;
        return Err(error.into());
    }
    let link = RaopLink {
        sound: PcmTarget {
            sample_rate: 44_100,
            block_frames: 352,
            writer: Box::new(writer),
        },
        session: session.clone(),
        closed,
    };
    Ok(OpenedSession { link, session })
}

/// What the session task gets.
struct SessionParts {
    name: String,
    rtsp: Rtsp,
    pacer: PacerHandle,
    flushes: mpsc::Receiver<FlushAt>,
    lost: oneshot::Receiver<Lost>,
    closed: EventSender<RaopClosed>,
    timing: Lease,
    keep_alive: Duration,
    teardown_timeout: Duration,
}

type VolumeOrder = (f64, oneshot::Sender<Result<()>>);

/// A running session. The pipeline writes through the writer of its link; this end changes the
/// volume and closes. Dropping it stops the sound without saying goodbye.
pub struct Session {
    orders: mpsc::Sender<VolumeOrder>,
    shutdown: mpsc::Sender<()>,
    counters: std::sync::Arc<pacer::Counters>,
    pacer: crossbeam_channel::Sender<pacer::Command>,
    _task: Lease,
}

impl Session {
    fn start(parts: SessionParts) -> Rc<Self> {
        let (orders, mailbox) = mpsc::channel(16);
        let (shutdown, close) = mpsc::channel(1);
        let counters = parts.pacer.counters.clone();
        let pacer = parts.pacer.commands();
        let task = spawn_scoped("RAOP session", run(parts, mailbox, close));
        Rc::new(Self {
            orders,
            shutdown,
            counters,
            pacer,
            _task: task,
        })
    }

    /// Counters of the stream so far.
    pub fn stats(&self) -> StreamStats {
        self.counters.read()
    }

    /// Test seam: the sending thread sleeps for `time`, as on a stalled computer.
    #[doc(hidden)]
    pub fn stall_sender(&self, time: Duration) {
        let _ = self.pacer.try_send(pacer::Command::Stall(time));
    }
}

impl RaopSession for Session {
    fn set_volume(&self, level: f64) -> Task<Result<()>> {
        let orders = self.orders.clone();
        Box::pin(async move {
            let (reply, answer) = oneshot::channel();
            if orders.send((level, reply)).await.is_err() {
                // Closed: nothing to change.
                return Ok(());
            }
            answer.await.unwrap_or(Ok(()))
        })
    }

    fn close(&self) -> Task<()> {
        let shutdown = self.shutdown.clone();
        Box::pin(async move {
            let _ = shutdown.try_send(());
            shutdown.closed().await;
        })
    }
}

async fn run(
    parts: SessionParts,
    mut mailbox: mpsc::Receiver<VolumeOrder>,
    mut close: mpsc::Receiver<()>,
) -> Result<()> {
    let SessionParts {
        name,
        rtsp,
        mut pacer,
        mut flushes,
        mut lost,
        closed,
        timing,
        keep_alive,
        teardown_timeout,
    } = parts;
    let start = tokio::time::Instant::now() + keep_alive;
    let mut keep_alive = tokio::time::interval_at(start, keep_alive);
    keep_alive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let active = async {
        loop {
            tokio::select! {
                Some((level, reply)) = mailbox.recv() => {
                    let request = Request::new("SET_PARAMETER").body("text/parameters", volume_body(level));
                    let result = match rtsp.request(request).await {
                        Ok(response) if response.code == 200 => Ok(()),
                        Ok(response) => Err(status_error(&name, "change the volume", &response)),
                        Err(error) => Err(error),
                    };
                    let _ = reply.send(result);
                },
                gone = &mut lost => return gone.ok(),
                Some(at) = flushes.recv() => {
                    let request = Request::new("FLUSH")
                        .header("RTP-Info", format!("seq={};rtptime={}", at.seq, at.ts));
                    match rtsp.request(request).await {
                        Ok(response) if response.code != 200 => tracing::debug!("FLUSH answered {}", response.code),
                        Ok(_) => {}
                        Err(error) => tracing::debug!("FLUSH failed: {error}"),
                    }
                    if rtsp.is_open() {
                        pacer.resume();
                    }
                },
                _ = keep_alive.tick() => {
                    if let Err(error) = rtsp.request(Request::new("OPTIONS").uri("*")).await {
                        tracing::debug!("keep-alive failed: {error}");
                    }
                },
            }
        }
    };
    // Close has its own deadline even when a request is stuck. RTSP owns the pending write.
    let (teardown, gone) = tokio::select! {
        biased;
        order = close.recv() => (order.is_some(), None),
        gone = active => (false, gone),
    };
    drop(mailbox);
    pacer.stop(Duration::from_millis(500)).await;
    let stats = pacer.counters.read();
    tracing::info!(
        "closing (sent {}, resent {}, underruns {}, dropped {})",
        stats.sent,
        stats.resent,
        stats.underruns,
        stats.dropped
    );
    if teardown && rtsp.is_open() {
        let mut teardown = Request::new("TEARDOWN");
        teardown.timeout = Some(teardown_timeout);
        let _ = tokio::time::timeout(
            teardown_timeout + Duration::from_millis(200),
            rtsp.request(teardown),
        )
        .await;
    }
    drop(rtsp);
    drop(timing);
    if let Some(gone) = gone {
        tracing::info!("session lost: {}", gone.reason);
        closed.send(RaopClosed {
            by_receiver: gone.by_peer,
            reason: format!("The AirPlay session with {name} ended: {}", gone.reason),
        });
    }
    drop(closed);
    drop(close);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_name_uses_the_reference_utf16_limit() {
        let prefix = format!("{} ", "x".repeat(98));
        let input = format!("{}\n📺 Extra", "x".repeat(98));
        assert_eq!(client_header(&input), format!("{prefix}�"));
    }

    #[test]
    fn transport_values() {
        let values = parse_transport("RTP/AVP/UDP;unicast;control_port=6001;Server_Port=6000");
        assert_eq!(values.len(), 2);
        assert_eq!(values["control_port"], "6001");
        assert_eq!(values["server_port"], "6000");
        assert_eq!(port(values.get("server_port")), Some(6000));
        assert_eq!(port(Some(&"0".to_owned())), None);
        assert_eq!(port(Some(&"70000".to_owned())), None);
    }

    /// Anybody can send a datagram larger than the buffer to the timing port; Windows reports it
    /// as an error (WSAEMSGSIZE) and the socket goes on working, so the answers must go on too.
    #[tokio::test(flavor = "local")]
    async fn timing_answers_go_on_after_an_oversized_datagram() {
        let socket = UdpSocket::bind("127.0.0.1:0").expect("bind");
        let port = socket.local_addr().expect("address").port();
        let _task = spawn_scoped(
            "RAOP timing",
            answer_timing(socket, SessionClock::new(), IpAddr::from([127, 0, 0, 1])),
        );
        let peer = tokio::net::UdpSocket::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let to = ("127.0.0.1", port);
        let mut request = [0u8; 32];
        request[0] = 0x80;
        request[1] = 0xd2;
        request[24..].fill(0xab);
        let mut answer = [0u8; 64];
        for round in 0..2 {
            peer.send_to(&request, to).await.expect("send");
            let (size, _) =
                tokio::time::timeout(Duration::from_secs(2), peer.recv_from(&mut answer))
                    .await
                    .unwrap_or_else(|_| panic!("no timing answer in round {round}"))
                    .expect("receive");
            assert_eq!(size, 32);
            assert_eq!(answer[8..16], [0xab; 8]);
            peer.send_to(&[0u8; 600], to).await.expect("send");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}
