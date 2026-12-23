//! Tests with a sound server of their own: PipeWire with WirePlumber and pipewire-pulse, or
//! PulseAudio. The outputs are not real, nothing is heard, and the server of whoever sits at the
//! computer is never touched.

use std::f64::consts::TAU;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use libpulse_binding::operation::{self, Operation};
use libpulse_binding::stream::{FlagSet, SeekMode, State};
use parking_lot::{Mutex, MutexGuard};

use super::pulse::{Connection, SERVER, Switch};
use super::*;

const RATE: f64 = 48_000.0;
/// For the one who sets [`SERVER`].
static ALONE: Mutex<()> = Mutex::new(());
/// See [`Server::is_up`].
static UP: AtomicBool = AtomicBool::new(false);
/// Between the clicks of the player.
const CLICKS: u64 = 24_000;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    PipeWire,
    PulseAudio,
}

/// Has two outputs, `a` and `b`, which behave like devices as far as the server can do that.
struct Server {
    kind: Kind,
    folder: PathBuf,
    children: Vec<Child>,
    _alone: MutexGuard<'static, ()>,
}

fn ms(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let began = Instant::now();
    while !done() {
        if began.elapsed() > ms(15_000) {
            let outputs = Connection::open().and_then(|mut server| server.outputs());
            panic!("still waiting: {what}. {outputs:#?}");
        }
        thread::sleep(ms(20));
    }
}

impl Server {
    fn start(kind: Kind) -> Self {
        let alone = ALONE.lock();
        let _ = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_test_writer()
            .try_init();
        // A short path, because sockets are in it.
        let folder = std::env::temp_dir().join(format!("farscreen-sound-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir_all(folder.join("home")).unwrap();
        let write = |path: &str, text: &str| {
            let path = folder.join("home/.config").join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        };
        let device = |name: &str, priority: u32| {
            format!(
                "{{ factory = adapter args = {{ factory.name = support.null-audio-sink \
                 node.name = {name} media.class = Audio/Sink audio.position = [ FL FR ] \
                 priority.session = {priority} object.linger = true }} }}"
            )
        };
        write(
            "pipewire/pipewire.conf.d/outputs.conf",
            &format!(
                "context.objects = [ {} {} ]",
                device("a", 1000),
                device("b", 900)
            ),
        );
        // Without a login manager, the Bluetooth part of WirePlumber 0.4 ends it.
        write("wireplumber/bluetooth.lua.d/90-enable-all.lua", "--");
        write(
            "pulse.pa",
            "load-module module-native-protocol-unix\n\
             load-module module-null-sink sink_name=a\n\
             load-module module-null-sink sink_name=b\n\
             load-module module-always-sink\n\
             load-module module-suspend-on-idle timeout=1\n\
             set-default-sink a\n",
        );
        *SERVER.lock() = Some(format!("unix:{}/pulse/native", folder.display()));
        let mut this = Self {
            kind,
            folder,
            children: Vec::new(),
            _alone: alone,
        };
        this.go();
        this
    }

    /// Whether everything is up. PipeWire 1.0.5 can stop answering for good when a program begins
    /// to play before the session manager is there. Recording at that time does no harm.
    fn is_up() -> bool {
        UP.load(Ordering::Acquire)
    }

    fn run(&mut self, program: &str, arguments: &[&str]) {
        let home = self.folder.join("home");
        let log = fs::File::create(self.folder.join(format!("{program}.log"))).unwrap();
        let child = Command::new(program)
            .args(arguments)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_STATE_HOME", home.join(".state"))
            .env("XDG_RUNTIME_DIR", &self.folder)
            .env(
                "DBUS_SESSION_BUS_ADDRESS",
                format!("unix:path={}/bus", self.folder.display()),
            )
            .env_remove("DISPLAY")
            .env_remove("PULSE_SERVER")
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn();
        let child = child.unwrap_or_else(|err| panic!("{program}: {err}"));
        self.children.push(child);
    }

    fn go(&mut self) {
        if self.kind == Kind::PulseAudio {
            let config = self.folder.join("home/.config/pulse.pa");
            let config = config.to_string_lossy().into_owned();
            self.run(
                "pulseaudio",
                &[
                    "-n",
                    "--daemonize=no",
                    "--exit-idle-time=-1",
                    "--use-pid-file=no",
                    "-F",
                    &config,
                ],
            );
        } else {
            let bus = format!("--address=unix:path={}/bus", self.folder.display());
            self.run("dbus-daemon", &["--session", "--nofork", &bus]);
            let ready = |path: PathBuf| until("a socket", || path.exists());
            ready(self.folder.join("bus"));
            self.run("pipewire", &[]);
            ready(self.folder.join("pipewire-0"));
            self.run("wireplumber", &[]);
            self.run("pipewire-pulse", &[]);
        }
        until("the outputs", || {
            Connection::open()
                .and_then(|mut server| server.outputs())
                .is_ok_and(|outputs| {
                    outputs.default_sink().is_some() && outputs.sink("b").is_some()
                })
        });
        until("a default output", || {
            self.control().set_default("a").is_ok()
        });
        self.wait_for_default("a");
        UP.store(true, Ordering::Release);
    }

    fn stop(&mut self) {
        UP.store(false, Ordering::Release);
        for mut child in self.children.drain(..).rev() {
            let _ = child.kill();
            let _ = child.wait();
        }
        for socket in ["pulse/native", "pipewire-0", "bus"] {
            let _ = fs::remove_file(self.folder.join(socket));
        }
    }

    /// To the program that speaks PulseAudio's protocol.
    fn signal(&self, signal: i32) {
        let pid = self.children.last().unwrap().id();
        // SAFETY: a plain call for a child that was not waited for yet.
        assert_eq!(unsafe { libc::kill(pid as i32, signal) }, 0);
    }

    /// A server that has just started may be too busy for the first answer.
    fn control(&self) -> Connection {
        let mut opened = None;
        until("a connection", || {
            opened = Connection::open().ok();
            opened.is_some()
        });
        opened.unwrap()
    }

    fn default(&self) -> Option<String> {
        let outputs = self.control().outputs().unwrap();
        outputs.default_sink().map(|sink| sink.name.clone())
    }

    fn wait_for_default(&self, name: &str) {
        until(name, || self.default().as_deref() == Some(name));
    }

    /// The line of the marker file that silences `sink`.
    fn switch(&self, sink: &str) -> Switch {
        let outputs = self.control().outputs().unwrap();
        outputs.switch(sink).unwrap().unwrap()
    }

    /// Nothing plays into it for some seconds.
    fn is_silent(&self, sink: &str) -> bool {
        let address = format!("--server=unix:{}/pulse/native", self.folder.display());
        let file = self.folder.join("recorded");
        let mut recorder = Command::new("parec")
            .args([
                &address,
                "--raw",
                "--latency-msec=30",
                &format!("--device={sink}.monitor"),
            ])
            .stdout(fs::File::create(&file).unwrap())
            .spawn()
            .unwrap();
        // PulseAudio had filled the output for up to two seconds, which passes first.
        thread::sleep(ms(4000));
        recorder.kill().unwrap();
        recorder.wait().unwrap();
        let recorded = fs::read(&file).unwrap();
        println!("{} bytes from {sink}", recorded.len());
        assert!(recorded.len() > 48_000);
        recorded.iter().all(|byte| *byte == 0)
    }

    /// Neither muted nor replaced.
    fn is_as_before(&self, sink: &str) -> bool {
        let outputs = self.control().outputs().unwrap();
        let default = outputs.default_sink();
        default.is_some_and(|sink| !sink.muted && sink.name != "farscreen_silent")
            && outputs.sink(sink).is_some_and(|sink| !sink.muted)
            && outputs.silent_for(sink).is_none()
    }

    /// Like [`is_as_before`](Self::is_as_before), whichever output is the default one.
    fn is_as_before_unless_default(&self, sink: &str) -> bool {
        let outputs = self.control().outputs().unwrap();
        outputs.sink(sink).is_some_and(|sink| !sink.muted) && outputs.silent_for(sink).is_none()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
        *SERVER.lock() = None;
        if !thread::panicking() {
            let _ = fs::remove_dir_all(&self.folder);
        }
    }
}

/// A program that plays into the default output, until it is dropped. Starts again when the server
/// goes away.
struct Player {
    end: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    progress: Arc<Mutex<Vec<Progress>>>,
}

/// What the server said at `at`: this byte leaves its queue now and is heard `later`.
#[derive(Clone, Copy)]
struct Progress {
    at: Instant,
    byte: i64,
    later: Duration,
}

impl Progress {
    fn heard(&self, byte: i64) -> Instant {
        let away = Duration::from_secs_f64((byte - self.byte).unsigned_abs() as f64 / 8.0 / RATE);
        let now = self.at + self.later;
        if byte >= self.byte {
            now + away
        } else {
            now - away
        }
    }
}

impl Player {
    fn start(signal: fn(u64) -> f32) -> Self {
        let (end, progress) = (Arc::new(AtomicBool::new(false)), Arc::default());
        let (for_thread, told) = (end.clone(), Arc::clone(&progress));
        let thread = thread::spawn(move || {
            while !for_thread.load(Ordering::Acquire) {
                if Server::is_up() {
                    let _ = play(signal, &for_thread, &told);
                }
                thread::sleep(ms(50));
            }
        });
        Self {
            end,
            thread: Some(thread),
            progress,
        }
    }

    /// When each click was heard, by the last answer of the server before that. Not by
    /// `get_latency`: between two answers it goes on at a speed that it guesses from the first ones,
    /// which was wrong by 100 ms after some seconds when they came late.
    fn clicks(&self) -> Vec<Instant> {
        let progress = self.progress.lock();
        let heard = |click: u64| {
            let byte = (click * CLICKS * 8) as i64;
            let mut before = progress.iter().rev();
            before.find_map(|p| Some(p.heard(byte)).filter(|heard| *heard >= p.at))
        };
        let last = progress.last().map_or(0, |p| p.byte as u64 / 8 / CLICKS);
        (1..=last).filter_map(heard).collect()
    }

    fn tone() -> Self {
        Self::start(|n| ((n % 48) as f64 / 48.0 * TAU).sin() as f32 * 0.25)
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.end.store(true, Ordering::Release);
        let _ = self.thread.take().unwrap().join();
    }
}

fn play(
    signal: fn(u64) -> f32,
    end: &AtomicBool,
    progress: &Mutex<Vec<Progress>>,
) -> crate::error::SystemResult<()> {
    const WHAT: &str = "play";
    let mut server = Connection::open()?;
    // Dropped before the connection.
    let mut stream = server.stream("Test", RATE as u32)?;
    let failed = |err| crate::error::SystemError::new(WHAT, err);
    let buffers = libpulse_binding::def::BufferAttr {
        maxlength: u32::MAX,
        tlength: 48_000 / 10 * 8,
        prebuf: u32::MAX,
        minreq: 48_000 / 50 * 8,
        fragsize: u32::MAX,
    };
    stream
        .connect_playback(None, Some(&buffers), FlagSet::NOFLAGS, None, None)
        .map_err(failed)?;
    let (mut n, mut ask) = (0u64, Instant::now());
    // libpulse has room for 32 questions, and a server that hangs answers none.
    let mut asked = None;
    while !end.load(Ordering::Acquire) {
        server.turn(WHAT, Some(Instant::now() + ms(5)))?;
        match stream.get_state() {
            State::Ready => {}
            State::Unconnected | State::Creating => continue,
            State::Failed | State::Terminated => return Err(server.error(WHAT)),
        }
        let waits = |asked: &Operation<_>| asked.get_state() == operation::State::Running;
        if Instant::now() >= ask && !asked.as_ref().is_some_and(waits) {
            ask = Instant::now() + ms(50);
            asked = Some(stream.update_timing_info(None));
        }
        if let Some(info) = stream.get_timing_info() {
            let mut progress = progress.lock();
            if progress
                .last()
                .is_none_or(|last| last.byte != info.read_index)
            {
                progress.push(Progress {
                    at: Instant::now() - Duration::from_micros(info.timestamp.age().0),
                    byte: info.read_index,
                    later: Duration::from_micros(info.sink_usec.0),
                });
            }
        }
        let frames = stream.writable_size().unwrap_or(0) as u64 / 8;
        if frames == 0 {
            continue;
        }
        let data: Vec<u8> = (n..n + frames)
            .flat_map(|n| [signal(n); 2])
            .flat_map(f32::to_ne_bytes)
            .collect();
        stream
            .write_copy(&data, 0, SeekMode::Relative)
            .map_err(failed)?;
        n += frames;
    }
    Ok(())
}

#[derive(Default)]
struct Heard {
    /// The left side.
    samples: Vec<f32>,
    /// Of every block: index of the first sample, when it was played, and when it came.
    blocks: Vec<(usize, Instant, Instant)>,
    silent: usize,
}

struct Listener {
    audio: SystemAudio,
    heard: Arc<Mutex<Heard>>,
    subscription: Option<Subscription>,
}

impl Listener {
    fn new(marker: Option<&Path>) -> Self {
        let mute = marker.map(LocalMute::new);
        let audio = SystemAudio::new(SoundSource::Programs, mute).unwrap();
        let mut this = Self {
            audio,
            heard: Arc::default(),
            subscription: None,
        };
        this.listen(marker.is_some());
        this
    }

    fn listen(&mut self, mute_local: bool) {
        let heard = self.heard.clone();
        let sink = move |block: PcmBlock<'_>| {
            let mut heard = heard.lock();
            let begin = heard.samples.len();
            assert_eq!(block.frame_index as usize, begin);
            heard
                .samples
                .extend(block.samples.iter().step_by(2).copied());
            (heard.blocks).push((begin, block.captured, Instant::now()));
            heard.silent += usize::from(block.silent);
        };
        let spec = PcmSpec {
            sample_rate: RATE as u32,
            block_frames: 480,
            mute_local,
        };
        self.subscription = Some(self.audio.subscribe(spec, Box::new(sink)).unwrap());
    }

    fn wait_for_tone(&self) {
        until("the tone", || {
            thread::sleep(ms(200));
            let heard = self.heard.lock();
            let end = &heard.samples[heard.samples.len().saturating_sub(4800)..];
            end.len() == 4800 && is_tone(end)
        });
    }

    /// Silent blocks at the end of the next `time`.
    fn hear_quiet(&self, time: Duration) -> usize {
        let before = self.heard.lock().silent;
        thread::sleep(time);
        self.heard.lock().silent - before
    }

    /// One second of what comes now.
    fn last_second(&self) -> Vec<f32> {
        let begin = self.heard.lock().samples.len();
        until("a second of sound", || {
            self.heard.lock().samples.len() >= begin + 48_000
        });
        self.heard.lock().samples[begin..begin + 48_000].to_vec()
    }
}

/// The tone of [`Player::tone`] without any interruption: right level, and every period is like
/// the one before.
fn is_tone(samples: &[f32]) -> bool {
    let peak = samples.iter().fold(0f32, |peak, s| peak.max(s.abs()));
    let mut periods = samples.iter().zip(&samples[48..]);
    (0.24..0.26).contains(&peak) && periods.all(|(a, b)| (a - b).abs() < 0.01)
}

fn hertz(samples: &[f32]) -> f64 {
    let ups: Vec<f64> = (samples.windows(2).enumerate())
        .filter(|(_, w)| w[0] < 0.0 && w[1] >= 0.0)
        .map(|(n, w)| n as f64 + f64::from(-w[0] / (w[1] - w[0])))
        .collect();
    (ups.len() - 1) as f64 / (ups[ups.len() - 1] - ups[0]) * RATE
}

fn tone_and_silence(kind: Kind) {
    let _server = Server::start(kind);
    let listener = Listener::new(None);
    listener.audio.wait_ready(ms(5000)).unwrap();
    let began = Instant::now();
    thread::sleep(ms(1500));
    {
        // Nothing plays, and still there are blocks.
        let heard = listener.heard.lock();
        let seconds = heard.samples.len() as f64 / RATE;
        assert!(seconds > began.elapsed().as_secs_f64() - 0.1, "{seconds}");
        assert_eq!(heard.silent, heard.blocks.len());
    }
    let player = Player::tone();
    listener.wait_for_tone();
    // On a busy machine, the player or the server may be late now and then.
    let mut clean = 0;
    until("three seconds without an interruption", || {
        let second = listener.last_second();
        let hertz = hertz(&second);
        let peak = second.iter().fold(0f32, |peak, s| peak.max(s.abs()));
        println!("{kind:?}: {hertz:.3} Hz, peak {peak:.4}");
        let right = (hertz - 1000.0).abs() < 0.5 && is_tone(&second);
        clean = if right { clean + 1 } else { 0 };
        clean == 3
    });
    println!(
        "{:?}",
        listener.subscription.as_ref().map(Subscription::health)
    );
    drop(player);
    thread::sleep(ms(1000));
    assert!(listener.last_second().iter().all(|s| *s == 0.0));
}

/// Two programs could play in sync with what was captured: `captured` is when it was heard here.
fn times(kind: Kind) {
    let _server = Server::start(kind);
    let player = Player::start(|n| if n % CLICKS < 24 { 0.25 } else { 0.0 });
    let listener = Listener::new(None);
    thread::sleep(ms(8000));
    let heard = listener.heard.clone();
    drop(listener);
    let heard = heard.lock();
    let clicks = player.clicks();
    let (mut errors, mut delays) = (Vec::new(), Vec::new());
    let mut quiet = 0;
    for (n, sample) in heard.samples.iter().enumerate() {
        if sample.abs() < 0.1 {
            quiet += 1;
            continue;
        }
        if std::mem::take(&mut quiet) < 5000 {
            continue;
        }
        let block = heard.blocks.partition_point(|block| block.0 <= n) - 1;
        let (begin, captured, came) = heard.blocks[block];
        let captured = captured + Duration::from_secs_f64((n - begin) as f64 / RATE);
        let error = |click: &Instant| {
            let sign = if captured > *click { 1.0 } else { -1.0 };
            let (a, b) = (captured.max(*click), captured.min(*click));
            sign * (a - b).as_secs_f64() * 1000.0
        };
        let best = clicks.iter().map(error);
        let Some(best) = best.min_by(|a, b| a.abs().total_cmp(&b.abs())) else {
            continue;
        };
        // The time in the block is part of what a listener waits for.
        let (later, before) = (came >= captured, captured.min(came));
        let delay = (captured.max(came) - before).as_secs_f64() * 1000.0;
        errors.push(best);
        delays.push(if later { delay } else { -delay });
    }
    println!("{kind:?}: captured minus heard, in ms: {errors:.1?}");
    println!("{kind:?}: delivered after captured, in ms: {delays:.1?}");
    assert!(errors.len() >= 10, "{}", errors.len());
    let settled = &errors[errors.len() / 2..];
    // PipeWire 0.3.48 of Ubuntu 22.04 tells its delay less exactly: up to 60 ms were measured.
    let old = kind == Kind::PipeWire && pipewire_before_1();
    let limit = if old { 80.0 } else { 25.0 };
    assert!(settled.iter().all(|error| error.abs() < limit));
}

fn pipewire_before_1() -> bool {
    let said = Command::new("pipewire").arg("--version").output().unwrap();
    // "Linked with libpipewire 0.3.48"
    String::from_utf8_lossy(&said.stdout).contains("libpipewire 0.")
}

fn follows(kind: Kind) {
    let mut server = Server::start(kind);
    let listener = Listener::new(None);
    let _player = Player::tone();
    listener.wait_for_tone();

    server.control().set_default("b").unwrap();
    server.wait_for_default("b");
    thread::sleep(ms(600));
    listener.wait_for_tone();
    println!("{kind:?}: followed to b");

    // A device that is unplugged: the server chooses another one.
    let module = server.control().add_test_output("c").unwrap();
    server.control().set_default("c").unwrap();
    server.wait_for_default("c");
    thread::sleep(ms(600));
    listener.wait_for_tone();
    println!("{kind:?}: followed to c");
    server.control().remove_test_output(module).unwrap();
    until("another default", || {
        matches!(server.default().as_deref(), Some("a" | "b"))
    });
    thread::sleep(ms(600));
    listener.wait_for_tone();
    println!("{kind:?}: c is gone, now {:?}", server.default());

    server.stop();
    let quiet = listener.hear_quiet(ms(2000));
    println!("{kind:?}: {quiet} blocks without a server in 2 s");
    assert!(quiet > 180);
    server.go();
    let began = Instant::now();
    listener.wait_for_tone();
    println!(
        "{kind:?}: heard again {:?} after the restart",
        began.elapsed()
    );
}

fn mutes(kind: Kind) {
    let server = Server::start(kind);
    let marker = server.folder.join("muted");
    let _player = Player::tone();
    let mut listener = Listener::new(Some(&marker));
    listener.wait_for_tone();
    let line = server.switch("a").to_string();
    println!("{kind:?}: {line:?}");
    until("silence here", || !server.is_as_before("a"));
    assert_eq!(fs::read_to_string(&marker).unwrap(), line);
    thread::sleep(ms(1000));
    assert!(is_tone(&listener.last_second()), "muted what is sent, too");
    if let Switch::Route { .. } = server.switch("a") {
        assert!(server.is_silent("a"));
    }

    // Another output becomes the default one meanwhile.
    server.control().set_default("b").unwrap();
    until("silence on b", || {
        !server.is_as_before("b") && server.is_as_before_unless_default("a")
    });
    thread::sleep(ms(1500));
    assert!(is_tone(&listener.last_second()));
    let line = server.switch("b").to_string();
    assert_eq!(fs::read_to_string(&marker).unwrap(), line);

    listener.subscription = None;
    until("sound here", || server.is_as_before("b"));
    assert_eq!(server.default().as_deref(), Some("b"));
    until("no marker", || !marker.exists());
    assert!(!server.is_silent("b"));

    // And again, ended by the end of the program.
    listener.heard = Arc::default();
    listener.listen(true);
    until("silence here", || !server.is_as_before("b"));
    drop(listener);
    assert!(server.is_as_before("b") && !marker.exists());
}

fn repairs_a_crash(kind: Kind) {
    let mut server = Server::start(kind);
    let marker = server.folder.join("muted");
    let line = server.switch("a").to_string();
    let mut mute = LocalMute::new(&marker);
    mute.silence(Some(&line));
    std::mem::forget(mute);
    assert!(!server.is_as_before("a"));
    assert!(marker.exists());
    LocalMute::new(&marker).restore();
    assert!(server.is_as_before("a") && !marker.exists());
    assert_eq!(server.default().as_deref(), Some("a"));

    // The person muted it, so it stays so.
    if kind == Kind::PipeWire {
        server.control().set_muted("a", true).unwrap();
        let mut mute = LocalMute::new(&marker);
        mute.silence(Some(&line));
        drop(mute);
        assert!(server.control().outputs().unwrap().sink("a").unwrap().muted);
        server.control().set_muted("a", false).unwrap();
    }

    // The device is gone when the program starts again.
    let module = server.control().add_test_output("c").unwrap();
    server.control().set_default("c").unwrap();
    server.wait_for_default("c");
    let line = server.switch("c").to_string();
    let mut mute = LocalMute::new(&marker);
    mute.silence(Some(&line));
    std::mem::forget(mute);
    server.control().remove_test_output(module).unwrap();
    thread::sleep(ms(300));
    LocalMute::new(&marker).restore();
    until("an output that is heard", || {
        matches!(server.default().as_deref(), Some("a" | "b"))
    });
    assert!(!marker.exists());

    // Without a server, nothing is known, so nothing is forgotten.
    server.control().set_default("a").unwrap();
    server.wait_for_default("a");
    let line = server.switch("a").to_string();
    let mut mute = LocalMute::new(&marker);
    mute.silence(Some(&line));
    std::mem::forget(mute);
    server.stop();
    LocalMute::new(&marker).restore();
    assert_eq!(fs::read_to_string(&marker).unwrap(), line);
    server.go();
    LocalMute::new(&marker).restore();
    assert!(server.is_as_before("a") && !marker.exists());
}

/// The server stops answering while this computer is silenced, for example in a debugger.
fn hangs(kind: Kind) {
    let server = Server::start(kind);
    let marker = server.folder.join("muted");
    let _player = Player::tone();
    let mut listener = Listener::new(Some(&marker));
    until("sound", || is_tone(&listener.last_second()));
    until("silence here", || !server.is_as_before("a"));

    // Without anybody who listens, the capture itself goes on trying.
    server.signal(libc::SIGSTOP);
    listener.subscription = None;
    thread::sleep(ms(3500));
    server.signal(libc::SIGCONT);
    until("sound here", || server.is_as_before("a"));
    until("no marker", || !marker.exists());

    listener.heard = Arc::default();
    listener.listen(true);
    until("silence again", || !server.is_as_before("a"));
    server.signal(libc::SIGSTOP);
    let began = Instant::now();
    drop(listener);
    let took = began.elapsed();
    println!("{kind:?}: ended after {took:?}");
    assert!(took < ms(1000), "{took:?}");
    assert!(marker.exists());
    // Long enough for the first try to fail.
    thread::sleep(ms(4000));
    server.signal(libc::SIGCONT);
    until("sound here", || server.is_as_before("a"));
    until("no marker", || !marker.exists());

    // The next capture comes before the last one has cleaned up.
    let listener = Listener::new(Some(&marker));
    until("silence once more", || !server.is_as_before("a"));
    server.signal(libc::SIGSTOP);
    drop(listener);
    let listener = Listener::new(Some(&marker));
    thread::sleep(ms(1000));
    server.signal(libc::SIGCONT);
    until("sound of the next one", || is_tone(&listener.last_second()));
    until("silence for the next one", || !server.is_as_before("a"));
    let line = server.switch("a").to_string();
    // The one before must not undo it any more.
    thread::sleep(ms(3000));
    assert!(!server.is_as_before("a"));
    assert_eq!(fs::read_to_string(&marker).unwrap(), line);
    drop(listener);
    until("sound at the end", || server.is_as_before("a"));
    until("no marker at the end", || !marker.exists());
}

/// Headphones that were silenced and then unplugged stay in the marker file. That must not keep the
/// thread busy.
fn rests_while_a_silenced_device_is_gone(kind: Kind) {
    let server = Server::start(kind);
    let marker = server.folder.join("muted");
    fs::write(&marker, "mute\tgone").unwrap();
    let line = server.switch("a").to_string();
    let mut listener = Listener::new(Some(&marker));
    // Without anybody who listens, it plans another try, and that time passes while somebody does.
    listener.subscription = None;
    thread::sleep(ms(400));
    listener.heard = Arc::default();
    listener.listen(true);
    thread::sleep(ms(1500));
    let used = || {
        let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
        // SAFETY: it writes the one struct it is given, for which zeros are fine.
        let usage = unsafe {
            assert_eq!(libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()), 0);
            usage.assume_init()
        };
        let time = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6;
        time(usage.ru_utime) + time(usage.ru_stime)
    };
    let before = used();
    thread::sleep(ms(2000));
    let busy = used() - before;
    println!("{kind:?}: {busy:.2} s of processor time in 2 s");
    assert!(busy < 0.6, "{busy}");
    let marked = fs::read_to_string(&marker).unwrap();
    assert_eq!(marked, format!("mute\tgone\n{line}"));
}

/// The thread that stops a capture also stops everything else, so it cannot wait for this.
#[test]
fn a_server_that_never_answers_does_not_hold_up_the_end() {
    let _alone = ALONE.lock();
    let folder = std::env::temp_dir().join(format!("farscreen-deaf-{}", std::process::id()));
    fs::create_dir_all(&folder).unwrap();
    let socket = folder.join("native");
    let _deaf = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    *SERVER.lock() = Some(format!("unix:{}", socket.display()));
    let marker = folder.join("muted");
    fs::write(&marker, "mute\ta").unwrap();
    let listener = Listener::new(Some(&marker));
    thread::sleep(ms(200));
    let began = Instant::now();
    drop(listener);
    let took = began.elapsed();
    *SERVER.lock() = None;
    assert_eq!(fs::read_to_string(&marker).unwrap(), "mute\ta");
    let _ = fs::remove_dir_all(&folder);
    assert!(took < ms(1000), "{took:?}");
}

macro_rules! live {
    ($($name:ident)*) => {
        mod pipewire {
            $(#[test]
            #[ignore = "needs pipewire, wireplumber and pipewire-pulse"]
            fn $name() {
                super::$name(super::Kind::PipeWire);
            })*
        }

        mod pulseaudio {
            $(#[test]
            #[ignore = "needs pulseaudio"]
            fn $name() {
                super::$name(super::Kind::PulseAudio);
            })*
        }
    };
}

live!(tone_and_silence times follows mutes repairs_a_crash hangs rests_while_a_silenced_device_is_gone);
