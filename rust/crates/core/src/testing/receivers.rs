use super::{Answers, FakeWriter, listed};
use crate::{
    ConnectionEvent, ConnectionFeatures, EventSender, Events, LiveContainer, LiveFormat,
    LiveLimits, LoadRequest, MdnsService, MediaSink, MediaSupport, MirrorEvent, MirrorFormat,
    MirrorLink, Opened, PairingFlow, PcmLink, RaopClient, RaopClosed, RaopLink, RaopNeeds,
    RaopSession, RaopTarget, ReceiverConnection, ReceiverDraft, ReceiverDriver, ReceiverRegistry,
    RegistryEvent, Result, RtcChannel, RtcChannelEvent, RtcLink, SsdpDevice, StoredCredential,
    Task, Want, events,
};
use farscreen_model::{
    DiscoverySource, ErrorCode, FarscreenError, MediaItem, Receiver, ReceiverFamily, RtcSignal,
};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::future::ready;
use std::rc::{Rc, Weak};

// ---- registry ------------------------------------------------------------------------------------------

#[derive(Default)]
pub struct FakeRegistry {
    list: RefCell<Vec<Receiver>>,
    pub in_use: RefCell<BTreeSet<String>>,
    /// Receivers that `refresh_paired` will find paired.
    pub paired: RefCell<BTreeSet<String>>,
    events: Events<RegistryEvent>,
}

impl FakeRegistry {
    pub fn new() -> Rc<Self> {
        Rc::default()
    }

    /// Adds or replaces a receiver.
    pub fn add(&self, receiver: Receiver) {
        let mut list = self.list.borrow_mut();
        let old = list.iter().position(|r| r.id == receiver.id);
        let was_online = old.is_some_and(|i| list[i].online);
        match old {
            Some(i) => list[i] = receiver.clone(),
            None => list.push(receiver.clone()),
        }
        drop(list);
        let online = receiver.online;
        if online != was_online {
            let receiver = Rc::new(receiver);
            self.events.emit(if online {
                RegistryEvent::Online(receiver)
            } else {
                RegistryEvent::Offline(receiver)
            });
        }
        self.events.emit(RegistryEvent::Changed);
    }
}

impl ReceiverRegistry for FakeRegistry {
    fn list(&self) -> Vec<Receiver> {
        self.list.borrow().clone()
    }
    fn get(&self, id: &str) -> Option<Receiver> {
        self.list.borrow().iter().find(|r| r.id == id).cloned()
    }
    fn upsert(&self, draft: ReceiverDraft, source: DiscoverySource) -> Receiver {
        let mut receiver = listed(draft, source);
        receiver.paired = self.paired.borrow().contains(&receiver.id);
        self.add(receiver.clone());
        receiver
    }
    fn mark_offline(&self, id: &str) {
        if let Some(receiver) = self.get(id) {
            self.add(Receiver {
                online: false,
                ..receiver
            });
        }
    }
    fn remove(&self, id: &str) {
        self.list.borrow_mut().retain(|r| r.id != id);
        self.events.emit(RegistryEvent::Changed);
    }
    fn refresh_paired(&self, id: &str) {
        if let Some(receiver) = self.get(id) {
            let paired = self.paired.borrow().contains(id);
            self.add(Receiver { paired, ..receiver });
        }
    }
    fn set_in_use(&self, id: &str, in_use: bool) {
        let mut all = self.in_use.borrow_mut();
        if in_use {
            all.insert(id.to_owned());
        } else {
            all.remove(id);
        }
    }
    fn events(&self) -> &Events<RegistryEvent> {
        &self.events
    }
}

// ---- driver --------------------------------------------------------------------------------------------

/// Accepts every receiver of its family, and remembers the connections.
pub struct FakeDriver {
    me: Weak<Self>,
    family: ReceiverFamily,
    /// The credential that each `connect` got.
    pub credentials: RefCell<Vec<Option<StoredCredential>>>,
    pub connections: RefCell<Vec<Rc<FakeConnection>>>,
    pub connect_answers: Answers,
    /// For every code that is typed.
    pub pairing_answers: Answers,
    pub codes: RefCell<Vec<String>>,
    pub formats: RefCell<Vec<LiveFormat>>,
    pub limits: Cell<Option<LiveLimits>>,
    pub media_support: RefCell<MediaSupport>,
    /// What `probe` finds.
    pub probed: RefCell<Vec<ReceiverDraft>>,
}

impl FakeDriver {
    pub fn new(family: ReceiverFamily) -> Rc<Self> {
        let http = |container| LiveFormat::Http {
            container,
            video: true,
            audio: true,
        };
        let format = match family {
            ReceiverFamily::Browser => LiveFormat::WebRtc,
            ReceiverFamily::Cast => http(LiveContainer::Mp4),
            ReceiverFamily::Dlna => http(LiveContainer::MpegTs),
            ReceiverFamily::Airplay => LiveFormat::Pcm {
                sample_rate: 44_100,
                block_frames: 352,
            },
        };
        Rc::new_cyclic(|me| Self {
            me: me.clone(),
            family,
            credentials: RefCell::default(),
            connections: RefCell::default(),
            connect_answers: Answers::default(),
            pairing_answers: Answers::default(),
            codes: RefCell::default(),
            formats: RefCell::new(vec![format]),
            limits: Cell::new(None),
            media_support: RefCell::new(MediaSupport::Direct {
                mime: "video/mp4".into(),
            }),
            probed: RefCell::default(),
        })
    }

    /// The connection opened last.
    ///
    /// # Panics
    /// When there is none.
    pub fn last(&self) -> Rc<FakeConnection> {
        let connections = self.connections.borrow();
        connections.last().expect("a connection was opened").clone()
    }

    fn me(&self) -> Rc<Self> {
        self.me.upgrade().expect("it is being used")
    }
}

impl ReceiverDriver for FakeDriver {
    fn family(&self) -> ReceiverFamily {
        self.family
    }
    fn mdns_types(&self) -> &'static [&'static str] {
        &["_fake._tcp.local"]
    }
    /// Takes the id from the TXT entry `id`.
    fn draft_from_mdns(
        &self,
        service: &MdnsService,
        _existing: Option<&Receiver>,
    ) -> Option<ReceiverDraft> {
        let id = service.txt.get("id")?;
        Some(super::receiver_draft(id, self.family))
    }
    /// Finds the first of `probed`.
    fn draft_from_ssdp(&self, _device: SsdpDevice) -> Task<Result<Option<ReceiverDraft>>> {
        Box::pin(ready(Ok(self.probed.borrow().first().cloned())))
    }
    fn probe(&self, _host: String) -> Task<Result<Vec<ReceiverDraft>>> {
        Box::pin(ready(Ok(self.probed.borrow().clone())))
    }
    fn live_formats(&self, _receiver: &Receiver, want: Want) -> Vec<LiveFormat> {
        let mut formats = self.formats.borrow().clone();
        for format in &mut formats {
            if let LiveFormat::Http { video, audio, .. } | LiveFormat::Hls { video, audio, .. } =
                format
            {
                (*video, *audio) = (want.video, want.audio);
            }
        }
        formats
    }
    fn live_limits(&self, _receiver: &Receiver) -> Option<LiveLimits> {
        self.limits.get()
    }
    fn media_support(&self, _receiver: &Receiver, _item: &MediaItem) -> MediaSupport {
        self.media_support.borrow().clone()
    }
    fn connect(
        &self,
        receiver: Receiver,
        credential: Option<StoredCredential>,
    ) -> Task<Result<Opened<dyn ReceiverConnection, ConnectionEvent>>> {
        let me = self.me();
        Box::pin(async move {
            me.credentials.borrow_mut().push(credential);
            me.connect_answers.next().await?;
            let (send, events) = events();
            let connection = FakeConnection::new(receiver, send);
            me.connections.borrow_mut().push(connection.clone());
            let handle: Rc<dyn ReceiverConnection> = Rc::new(ConnectionHandle(connection));
            Ok(Opened { handle, events })
        })
    }
    fn begin_pairing(&self, _receiver: Receiver) -> Task<Result<Box<dyn PairingFlow>>> {
        let me = self.me();
        Box::pin(async move { Ok(Box::new(FakePairing(me)) as Box<dyn PairingFlow>) })
    }
}

/// Any code is right until `pairing_answers` says otherwise.
struct FakePairing(Rc<FakeDriver>);

impl PairingFlow for FakePairing {
    fn submit(self: Box<Self>, code: String) -> Task<Result<StoredCredential>> {
        Box::pin(async move {
            self.0.codes.borrow_mut().push(code.clone());
            self.0.pairing_answers.next().await?;
            Ok(StoredCredential {
                password: None,
                pairing: Some(BTreeMap::from([("code".into(), code)])),
            })
        })
    }
}

// ---- connection ---------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub enum ConnectionCall {
    Load(Box<LoadRequest>),
    Play,
    Pause,
    Seek(f64),
    Stop,
    Volume(f64),
    Muted(bool),
    Subtitle(Option<usize>),
    OpenPcm { sample_rate: u32, block_frames: u32 },
    OpenRtc { session_id: String, want: Want },
    OpenMirror { want: MirrorFormat, audio: bool },
    Close,
}

/// Can do everything, until the test changes `features`.
pub struct FakeConnection {
    pub receiver: Receiver,
    pub calls: RefCell<Vec<ConnectionCall>>,
    pub features: Cell<ConnectionFeatures>,
    /// For `load`.
    pub load_answers: Answers,
    /// For `play`, `pause`, `seek`, `stop` and `set_subtitle`.
    pub control_answers: Answers,
    /// For `set_volume` and `set_muted`.
    pub volume_answers: Answers,
    /// For `open_pcm`, `open_rtc` and `open_mirror`.
    pub open_answers: Answers,
    pub channels: RefCell<Vec<Rc<FakeChannel>>>,
    /// Of sound links and mirrors.
    pub sinks: RefCell<Vec<Rc<FakeSink>>>,
    /// The receiver refuses the sound of a mirror.
    pub silent_mirror: Cell<bool>,
    /// Closed, or its last handle was dropped.
    pub gone: Cell<bool>,
    pub events: EventSender<ConnectionEvent>,
}

impl FakeConnection {
    fn new(receiver: Receiver, events: EventSender<ConnectionEvent>) -> Rc<Self> {
        Rc::new(Self {
            receiver,
            calls: RefCell::default(),
            features: Cell::new(ConnectionFeatures {
                subtitle: true,
                pcm: true,
                rtc: true,
                mirror: true,
            }),
            load_answers: Answers::default(),
            control_answers: Answers::default(),
            volume_answers: Answers::default(),
            open_answers: Answers::default(),
            channels: RefCell::default(),
            sinks: RefCell::default(),
            silent_mirror: Cell::new(false),
            gone: Cell::new(false),
            events,
        })
    }

    /// The receiver or the network ends the connection.
    pub fn close(&self, by_receiver: bool, reason: &str) {
        self.gone.set(true);
        self.events.send(ConnectionEvent::Closed {
            by_receiver,
            reason: reason.into(),
        });
    }

    fn sink(&self) -> Rc<FakeSink> {
        let sink = Rc::new(FakeSink::default());
        self.sinks.borrow_mut().push(sink.clone());
        sink
    }
}

struct ConnectionHandle(Rc<FakeConnection>);

impl ConnectionHandle {
    fn call(&self, call: ConnectionCall, answers: &Answers) -> Task<Result<()>> {
        let (connection, answers) = (self.0.clone(), answers.clone());
        Box::pin(async move {
            connection.calls.borrow_mut().push(call);
            if connection.gone.get() {
                let text = "The connection is closed.";
                return Err(FarscreenError::new(ErrorCode::Closed, text));
            }
            answers.next().await
        })
    }

    fn control(&self, call: ConnectionCall) -> Task<Result<()>> {
        self.call(call, &self.0.control_answers)
    }
}

impl ReceiverConnection for ConnectionHandle {
    fn features(&self) -> ConnectionFeatures {
        self.0.features.get()
    }
    fn load(&self, request: LoadRequest) -> Task<Result<()>> {
        let call = ConnectionCall::Load(Box::new(request));
        self.call(call, &self.0.load_answers)
    }
    fn play(&self) -> Task<Result<()>> {
        self.control(ConnectionCall::Play)
    }
    fn pause(&self) -> Task<Result<()>> {
        self.control(ConnectionCall::Pause)
    }
    fn seek(&self, position_sec: f64) -> Task<Result<()>> {
        self.control(ConnectionCall::Seek(position_sec))
    }
    fn stop(&self) -> Task<Result<()>> {
        self.control(ConnectionCall::Stop)
    }
    fn set_volume(&self, level: f64) -> Task<Result<()>> {
        self.call(ConnectionCall::Volume(level), &self.0.volume_answers)
    }
    fn set_muted(&self, muted: bool) -> Task<Result<()>> {
        self.call(ConnectionCall::Muted(muted), &self.0.volume_answers)
    }
    fn set_subtitle(&self, index: Option<usize>) -> Task<Result<()>> {
        self.control(ConnectionCall::Subtitle(index))
    }
    fn open_pcm(&self, sample_rate: u32, block_frames: u32) -> Task<Result<PcmLink>> {
        let call = ConnectionCall::OpenPcm {
            sample_rate,
            block_frames,
        };
        let opened = self.call(call, &self.0.open_answers);
        let connection = self.0.clone();
        Box::pin(async move {
            opened.await?;
            let sink = connection.sink();
            Ok(PcmLink {
                sound: sink.written.sound(sample_rate, block_frames),
                sink,
            })
        })
    }
    fn open_rtc(
        &self,
        session_id: String,
        want: Want,
    ) -> Task<Result<Opened<dyn RtcChannel, RtcChannelEvent>>> {
        let call = ConnectionCall::OpenRtc { session_id, want };
        let opened = self.call(call, &self.0.open_answers);
        let connection = self.0.clone();
        Box::pin(async move {
            opened.await?;
            let (send, events) = events();
            let channel = Rc::new(FakeChannel {
                sent: RefCell::default(),
                paused: RefCell::default(),
                closed: Cell::new(false),
                events: send,
            });
            connection.channels.borrow_mut().push(channel.clone());
            let handle: Rc<dyn RtcChannel> = channel;
            Ok(Opened { handle, events })
        })
    }
    fn open_mirror(&self, want: MirrorFormat, audio: bool) -> Task<Result<MirrorLink>> {
        let call = ConnectionCall::OpenMirror { want, audio };
        let opened = self.call(call, &self.0.open_answers);
        let connection = self.0.clone();
        Box::pin(async move {
            opened.await?;
            let sink = connection.sink();
            let (send, events) = events();
            *sink.mirror.borrow_mut() = Some(send);
            let with_sound = audio && !connection.silent_mirror.get();
            Ok(MirrorLink {
                format: want,
                video: Box::new(sink.written.clone()),
                sound: with_sound.then(|| sink.written.sound(44_100, 352)),
                sink,
                events,
            })
        })
    }
    fn close(&self) -> Task<()> {
        let connection = self.0.clone();
        Box::pin(async move {
            connection.calls.borrow_mut().push(ConnectionCall::Close);
            connection.gone.set(true);
        })
    }
}

impl Drop for ConnectionHandle {
    fn drop(&mut self) {
        self.0.gone.set(true);
    }
}

/// The receiver's end of a sound link or a mirror.
#[derive(Default)]
pub struct FakeSink {
    pub written: FakeWriter,
    pub closed: Rc<Cell<bool>>,
    /// Set for mirrors.
    pub mirror: RefCell<Option<EventSender<MirrorEvent>>>,
}

impl MediaSink for FakeSink {
    fn close(&self) -> Task<()> {
        let closed = self.closed.clone();
        Box::pin(async move { closed.set(true) })
    }
}

pub struct FakeChannel {
    pub sent: RefCell<Vec<RtcSignal>>,
    pub paused: RefCell<Vec<bool>>,
    pub closed: Cell<bool>,
    pub events: EventSender<RtcChannelEvent>,
}

impl RtcChannel for FakeChannel {
    fn send(&self, signal: RtcSignal) {
        self.sent.borrow_mut().push(signal);
    }
    fn set_paused(&self, paused: bool) {
        self.paused.borrow_mut().push(paused);
    }
    fn close(&self) {
        self.closed.set(true);
        self.events.send(RtcChannelEvent::Link(RtcLink::Closed));
    }
}

// ---- AirPlay 1 sound ------------------------------------------------------------------------------------

#[derive(Default)]
pub struct FakeRaop {
    me: Weak<Self>,
    pub open_answers: Answers,
    /// What `can_stream` answers instead of yes.
    pub needs: RefCell<Option<(RaopNeeds, String)>>,
    pub targets: RefCell<Vec<RaopTarget>>,
    pub sessions: RefCell<Vec<Rc<FakeRaopSession>>>,
}

impl FakeRaop {
    pub fn new() -> Rc<Self> {
        Rc::new_cyclic(|me| Self {
            me: me.clone(),
            ..Self::default()
        })
    }
}

impl RaopClient for FakeRaop {
    fn can_stream(&self, _txt: &BTreeMap<String, String>) -> Result<(), (RaopNeeds, String)> {
        self.needs.borrow().clone().map_or(Ok(()), Err)
    }
    fn open(
        &self,
        target: RaopTarget,
        volume: f64,
        _client_name: String,
    ) -> Task<Result<RaopLink>> {
        let me = self.me.upgrade().expect("it is being used");
        Box::pin(async move {
            me.targets.borrow_mut().push(target);
            me.open_answers.next().await?;
            let (send, closed) = events();
            let session = Rc::new(FakeRaopSession {
                volumes: Rc::new(RefCell::new(vec![volume])),
                written: FakeWriter::default(),
                closed: Rc::default(),
                events: send,
            });
            me.sessions.borrow_mut().push(session.clone());
            Ok(RaopLink {
                sound: session.written.sound(44_100, 352),
                session,
                closed,
            })
        })
    }
}

pub struct FakeRaopSession {
    /// The one at the start, then every change.
    pub volumes: Rc<RefCell<Vec<f64>>>,
    pub written: FakeWriter,
    pub closed: Rc<Cell<bool>>,
    pub events: EventSender<RaopClosed>,
}

impl RaopSession for FakeRaopSession {
    fn set_volume(&self, level: f64) -> Task<Result<()>> {
        let volumes = self.volumes.clone();
        Box::pin(async move {
            volumes.borrow_mut().push(level);
            Ok(())
        })
    }
    fn close(&self) -> Task<()> {
        let closed = self.closed.clone();
        Box::pin(async move { closed.set(true) })
    }
}
