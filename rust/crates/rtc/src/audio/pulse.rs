//! The sound server, spoken to in PulseAudio's protocol, which PipeWire understands as well.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::fmt;
use std::os::fd::RawFd;
use std::rc::Rc;
use std::time::{Duration, Instant};

use libpulse_binding::callbacks::ListResult;
use libpulse_binding::context::introspect::SinkInfo;
use libpulse_binding::context::subscribe::InterestMaskSet;
use libpulse_binding::context::{Context, FlagSet, State};
use libpulse_binding::mainloop::api::Mainloop as _;
use libpulse_binding::mainloop::events::io::{FlagSet as IoFlags, IoEvent};
use libpulse_binding::mainloop::standard::{IterateResult, Mainloop};
use libpulse_binding::proplist::{Proplist, properties};
use libpulse_binding::sample::{Format, Spec};
use libpulse_binding::stream::Stream;
use libpulse_binding::time::MicroSeconds;
use libpulse_binding::volume::{ChannelVolumes, Volume};

use crate::error::{SystemError, SystemResult};

/// Longest wait for one answer. The server is on this computer and usually needs a millisecond.
pub(super) const LIMIT: Duration = Duration::from_secs(3);

/// What servers call the output they fall back to when there is no device at all.
const NO_DEVICE: &str = "auto_null";

/// An output that nobody hears, made by [`Connection::silence_route`].
const SILENT: &str = "farscreen_silent";
/// Its property with the name of the output it stands in for.
const INSTEAD_OF: &str = "farscreen.instead_of";

/// None: where libpulse looks for it.
#[cfg(not(test))]
fn server() -> Option<String> {
    None
}

/// Tests never talk to the server of the person at the computer.
#[cfg(test)]
fn server() -> Option<String> {
    Some((SERVER.lock().clone()).unwrap_or_else(|| "unix:/nonexistent".into()))
}

/// The server of the running test.
#[cfg(test)]
pub(super) static SERVER: parking_lot::Mutex<Option<String>> = parking_lot::Mutex::new(None);

/// An output of the sound server: a device, or something virtual.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Sink {
    pub name: String,
    pub muted: bool,
    /// Where the device is plugged in or which of its loudspeakers plays. Servers remember a mute
    /// switch for every port.
    pub port: Option<String>,
    /// The source that delivers what this output plays.
    pub monitor: Option<String>,
    pub monitor_index: u32,
    module: Option<u32>,
    /// The mute switch and the volume come before the monitor.
    monitor_is_late: bool,
    instead_of: Option<String>,
}

impl Sink {
    fn new(info: &SinkInfo<'_>) -> Option<Self> {
        let text = |text: &Option<Cow<'_, str>>| text.as_ref().map(|text| text.to_string());
        Some(Self {
            name: text(&info.name)?,
            muted: info.mute,
            port: info.active_port.as_ref().and_then(|port| text(&port.name)),
            monitor: text(&info.monitor_source_name),
            monitor_index: info.monitor_source,
            module: info.owner_module,
            monitor_is_late: info.proplist.get_str("monitor.channel-volumes").as_deref()
                == Some("true"),
            instead_of: info.proplist.get_str(INSTEAD_OF),
        })
    }
}

/// How an output is silenced while its monitor still carries the sound. As text it is a line of
/// the marker file of [`LocalMute`](super::LocalMute).
///
/// Measured with PipeWire 1.0.5: the monitor of a device is taken before volume and mute switch,
/// unless the property `monitor.channel-volumes` is set. With PulseAudio 16.1 a muted output has a
/// silent monitor, also when the device has a switch of its own (`soft_muted` in its `sink.c`).
/// There, an output that nobody hears becomes the default one for a while, and is captured instead.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Switch {
    Mute { sink: String, port: Option<String> },
    Route { sink: String },
}

impl Switch {
    /// None for an output that is not heard anyway.
    fn of(sink: &Sink, is_pipewire: bool) -> Option<Self> {
        let name = sink.name.clone();
        if let Some(instead_of) = &sink.instead_of {
            let sink = instead_of.clone();
            return Some(Self::Route { sink });
        }
        if name == NO_DEVICE {
            return None;
        }
        Some(if is_pipewire && !sink.monitor_is_late {
            Self::Mute {
                sink: name,
                port: sink.port.clone(),
            }
        } else {
            Self::Route { sink: name }
        })
    }

    pub fn parse(line: &str) -> Option<Self> {
        let mut parts = line.split('\t');
        let (kind, sink, port) = (parts.next()?, parts.next()?.to_owned(), parts.next());
        match (kind, port) {
            ("mute", port) => Some(Self::Mute {
                sink,
                port: port.map(str::to_owned),
            }),
            ("route", None) => Some(Self::Route { sink }),
            _ => None,
        }
    }
}

impl fmt::Display for Switch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Mute { sink, port: None } => write!(f, "mute\t{sink}"),
            Self::Mute {
                sink,
                port: Some(port),
            } => write!(f, "mute\t{sink}\t{port}"),
            Self::Route { sink } => write!(f, "route\t{sink}"),
        }
    }
}

/// All outputs at one moment.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct Outputs {
    is_pipewire: bool,
    default: Option<String>,
    sinks: Vec<Sink>,
}

impl Outputs {
    /// None when there is no output, or the server has not decided yet.
    pub fn default_sink(&self) -> Option<&Sink> {
        self.sink(self.default.as_deref()?)
    }

    pub fn sink(&self, name: &str) -> Option<&Sink> {
        self.sinks.iter().find(|sink| sink.name == name)
    }

    /// The outer None: this output is not known.
    pub fn switch(&self, sink: &str) -> Option<Option<Switch>> {
        Some(Switch::of(self.sink(sink)?, self.is_pipewire))
    }

    /// The silent output that stands in for `sink`.
    pub fn silent_for(&self, sink: &str) -> Option<&Sink> {
        let mut sinks = self.sinks.iter();
        sinks.find(|other| other.instead_of.as_deref() == Some(sink))
    }

    /// The same devices, whatever their switches are set to.
    pub fn is_same_choice(&self, other: &Self) -> bool {
        let without = |outputs: &Self| {
            let mut outputs = outputs.clone();
            outputs.sinks.iter_mut().for_each(|sink| sink.muted = false);
            outputs
        };
        without(self) == without(other)
    }
}

/// A connection to the server. It only does something while one of its functions runs.
pub(super) struct Connection {
    // Before the loop, which it uses until it is dropped.
    context: Context,
    mainloop: Mainloop,
    is_pipewire: bool,
}

/// Where the answer to a question arrives. Done without a value means that the server refused.
struct Reply<T>(Rc<RefCell<(Option<T>, bool)>>);

impl<T> Clone for Reply<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T> Reply<T> {
    fn new(value: Option<T>) -> Self {
        Self(Rc::new(RefCell::new((value, false))))
    }

    fn finish(&self, value: Option<T>) {
        *self.0.borrow_mut() = (value, true);
    }

    fn is_done(&self) -> bool {
        self.0.borrow().1
    }
}

impl Reply<()> {
    /// For calls that only say whether they worked.
    fn success(self) -> impl FnMut(bool) + 'static {
        move |worked| self.finish(worked.then_some(()))
    }
}

impl Connection {
    /// Never starts a server: where one is wanted, the system starts it when somebody connects.
    pub fn open() -> SystemResult<Self> {
        const WHAT: &str = "connect to the sound server";
        let refused = || SystemError::new(WHAT, "out of memory");
        let mut about = Proplist::new().ok_or_else(refused)?;
        for (key, value) in [
            (properties::APPLICATION_NAME, "Farscreen"),
            (properties::APPLICATION_ID, "app.farscreen.desktop"),
            (properties::APPLICATION_ICON_NAME, "app.farscreen"),
        ] {
            // Only a description. A mistake here is no reason to do without sound.
            let _ = about.set_str(key, value);
        }
        let mainloop = Mainloop::new().ok_or_else(refused)?;
        let mut context =
            Context::new_with_proplist(&mainloop, "Farscreen", &about).ok_or_else(refused)?;
        context
            .connect(server().as_deref(), FlagSet::NOAUTOSPAWN, None)
            .map_err(|err| SystemError::new(WHAT, err))?;
        let mut this = Self {
            context,
            mainloop,
            is_pipewire: false,
        };
        let limit = Instant::now() + LIMIT;
        while this.context.get_state() != State::Ready {
            this.wait(WHAT, limit)?;
        }
        this.is_pipewire = this.ask("ask the sound server", |context, reply| {
            context.introspect().get_server_info(move |info| {
                let name = info.server_name.as_deref().unwrap_or_default();
                reply.finish(Some(name.contains("PipeWire")));
            });
        })?;
        Ok(this)
    }

    /// Waits for something from the server and handles it. Returns at `until` at the latest. An
    /// error means that the connection is over.
    pub fn turn(&mut self, what: &'static str, until: Option<Instant>) -> SystemResult<()> {
        // Rounded up, or it would turn without a pause at the end.
        let left = until.map(|until| {
            let left = until.saturating_duration_since(Instant::now());
            MicroSeconds(left.as_micros() as u64 + 1)
        });
        let turned = (self.mainloop.prepare(left))
            .and_then(|()| self.mainloop.poll())
            .and_then(|_| self.mainloop.dispatch());
        turned.map_err(|err| SystemError::new(what, err))?;
        self.check(what)
    }

    /// Like [`turn`](Self::turn), but it is an error when the server takes longer than `limit`.
    pub fn wait(&mut self, what: &'static str, limit: Instant) -> SystemResult<()> {
        if Instant::now() >= limit {
            return Err(SystemError::new(what, "no answer"));
        }
        self.turn(what, Some(limit))
    }

    /// Handles what is there already.
    pub fn catch_up(&mut self, what: &'static str) -> SystemResult<()> {
        // A limit, in case the server says more all the time.
        for _ in 0..64 {
            match self.mainloop.iterate(false) {
                IterateResult::Success(0) => break,
                IterateResult::Success(_) => {}
                IterateResult::Quit(_) => return Err(SystemError::new(what, "the loop ended")),
                IterateResult::Err(err) => return Err(SystemError::new(what, err)),
            }
        }
        self.check(what)
    }

    /// Calls of a connection that is not ready return nothing, which the binding answers with a
    /// panic.
    fn check(&self, what: &'static str) -> SystemResult<()> {
        if self.context.get_state().is_good() {
            Ok(())
        } else {
            Err(self.error(what))
        }
    }

    pub fn error(&self, what: &'static str) -> SystemError {
        SystemError::new(what, self.context.errno())
    }

    fn ask<T>(
        &mut self,
        what: &'static str,
        question: impl FnOnce(&mut Context, Reply<T>),
    ) -> SystemResult<T> {
        self.check(what)?;
        let reply = Reply::new(None);
        question(&mut self.context, reply.clone());
        let limit = Instant::now() + LIMIT;
        while !reply.is_done() {
            self.wait(what, limit)?;
        }
        let value = reply.0.borrow_mut().0.take();
        value.ok_or_else(|| self.error(what))
    }

    pub fn outputs(&mut self) -> SystemResult<Outputs> {
        const WHAT: &str = "list the sound devices";
        let default = self.ask(WHAT, |context, reply| {
            context.introspect().get_server_info(move |info| {
                let name = info.default_sink_name.as_ref();
                // PipeWire says `@DEFAULT_SINK@` while there is none.
                let name = name.filter(|name| !name.starts_with('@'));
                reply.finish(Some(name.map(|name| name.to_string())));
            });
        })?;
        let sinks = self.ask(WHAT, |context, reply| {
            let mut sinks = Vec::new();
            (context.introspect()).get_sink_info_list(move |item| match item {
                ListResult::Item(info) => sinks.extend(Sink::new(info)),
                ListResult::End => reply.finish(Some(std::mem::take(&mut sinks))),
                ListResult::Error => reply.finish(None),
            });
        })?;
        Ok(Outputs {
            is_pipewire: self.is_pipewire,
            default,
            sinks,
        })
    }

    pub fn set_muted(&mut self, sink: &str, muted: bool) -> SystemResult<()> {
        self.ask("use a mute switch", |context, reply| {
            let done = Box::new(reply.success());
            (context.introspect()).set_sink_mute_by_name(sink, muted, Some(done));
        })
    }

    /// Lets everything play into an output that nobody hears, in place of `sink`. Programs follow
    /// the default output, except those for which the person chose a device.
    pub fn silence_route(&mut self, sink: &str) -> SystemResult<()> {
        const WHAT: &str = "make a silent output";
        if sink.contains(['\'', '"', '\\']) {
            return Err(SystemError::new(WHAT, "the device has an unusable name"));
        }
        let before = self.outputs()?;
        for old in before.sinks.iter().filter(|sink| sink.name == SILENT) {
            self.unload(old)?;
        }
        // PulseAudio answers first and removes it then. Until it has, the new one would get another
        // name.
        let limit = Instant::now() + LIMIT;
        while self.outputs()?.sink(SILENT).is_some() {
            if Instant::now() >= limit {
                return Err(SystemError::new(WHAT, "the old one stays"));
            }
            self.turn(WHAT, Some(Instant::now() + Duration::from_millis(5)))?;
        }
        let about = format!(
            "sink_name={SILENT} format=float32le rate=48000 channels=2 \
             sink_properties=\"device.description='Farscreen-(silent)' {INSTEAD_OF}='{sink}'\""
        );
        self.ask(WHAT, |context, reply| {
            (context.introspect()).load_module("module-null-sink", &about, move |index| {
                reply.finish((index != u32::MAX).then_some(()));
            });
        })?;
        let made = self.take_over(sink);
        if made.is_err() {
            self.restore_route(sink)?;
        }
        made
    }

    fn take_over(&mut self, sink: &str) -> SystemResult<()> {
        const WHAT: &str = "use the silent output";
        // Servers remember volumes by name, and what is sent should not depend on an old one.
        let mut full = ChannelVolumes::default();
        full.set(2, Volume::NORMAL);
        self.ask(WHAT, |context, reply| {
            let done = Box::new(reply.success());
            (context.introspect()).set_sink_volume_by_name(SILENT, &full, Some(done));
        })?;
        self.set_muted(SILENT, false)?;
        // Without the note of its purpose, nobody could undo it.
        if self.outputs()?.silent_for(sink).is_none() {
            return Err(SystemError::new(WHAT, "it is not the one that was made"));
        }
        self.set_default(SILENT)
    }

    /// Undoes [`silence_route`](Self::silence_route), also that of a program that crashed.
    pub fn restore_route(&mut self, sink: &str) -> SystemResult<()> {
        let outputs = self.outputs()?;
        let Some(silent) = outputs.silent_for(sink) else {
            return Ok(());
        };
        // Otherwise the person chose another output meanwhile. When the device is gone, the server
        // chooses one.
        let is_default = outputs.default.as_deref() == Some(SILENT);
        if is_default && outputs.sink(sink).is_some() {
            self.set_default(sink)?;
        }
        self.unload(silent)
    }

    fn unload(&mut self, silent: &Sink) -> SystemResult<()> {
        let Some(module) = silent.module else {
            return Err(SystemError::new("remove the silent output", "no module"));
        };
        self.ask("remove the silent output", |context, reply| {
            context.introspect().unload_module(module, reply.success());
        })
    }

    pub(super) fn set_default(&mut self, sink: &str) -> SystemResult<()> {
        self.ask("choose the default output", |context, reply| {
            context.set_default_sink(sink, reply.success());
        })
    }

    /// A device that can be unplugged.
    #[cfg(test)]
    pub fn add_test_output(&mut self, name: &str) -> SystemResult<u32> {
        let about = format!("sink_name={name}");
        self.ask("add an output", |context, reply| {
            (context.introspect()).load_module("module-null-sink", &about, move |index| {
                reply.finish((index != u32::MAX).then_some(index));
            });
        })
    }

    #[cfg(test)]
    pub fn remove_test_output(&mut self, module: u32) -> SystemResult<()> {
        self.ask("remove an output", |context, reply| {
            (context.introspect()).unload_module(module, reply.success());
        })
    }

    /// `news` becomes true when an output or the choice of the default one changes.
    pub fn subscribe(&mut self, news: Rc<Cell<bool>>) -> SystemResult<()> {
        self.context
            .set_subscribe_callback(Some(Box::new(move |_, _, _| news.set(true))));
        self.ask("watch the sound devices", |context, reply| {
            let what = InterestMaskSet::SINK | InterestMaskSet::SERVER;
            context.subscribe(what, reply.success());
        })
    }

    /// Lets [`turn`](Self::turn) also wait for `fd`. `ready` becomes true once it is readable.
    pub fn watch(&mut self, fd: RawFd, ready: Rc<Cell<bool>>) -> SystemResult<impl Drop + use<>> {
        let event: Option<IoEvent<_>> = self.mainloop.new_io_event(
            fd,
            IoFlags::INPUT,
            Box::new(move |_, _, _| ready.set(true)),
        );
        event.ok_or_else(|| SystemError::new("watch an event", "out of memory"))
    }

    /// Stereo in 32-bit floating point, not connected to a device yet.
    pub fn stream(&mut self, name: &str, sample_rate: u32) -> SystemResult<Stream> {
        self.check("open a sound stream")?;
        let spec = Spec {
            format: Format::FLOAT32NE,
            channels: 2,
            rate: sample_rate,
        };
        Stream::new(&mut self.context, name, &spec, None)
            .ok_or_else(|| self.error("open a sound stream"))
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.context.disconnect();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sink(name: &str) -> Sink {
        Sink {
            name: name.into(),
            muted: false,
            port: None,
            monitor: Some(format!("{name}.monitor")),
            monitor_index: 0,
            module: None,
            monitor_is_late: false,
            instead_of: None,
        }
    }

    #[test]
    fn only_a_switch_behind_the_monitor_is_used() {
        let speaker = Sink {
            port: Some("[Out] Speaker".into()),
            ..sink("a")
        };
        let line = |sink: &Sink, is_pipewire| {
            Switch::of(sink, is_pipewire).map_or(String::new(), |switch| switch.to_string())
        };
        assert_eq!(line(&speaker, true), "mute\ta\t[Out] Speaker");
        assert_eq!(line(&sink("a"), true), "mute\ta");
        assert_eq!(line(&speaker, false), "route\ta");
        let late = Sink {
            monitor_is_late: true,
            ..sink("a")
        };
        assert_eq!(line(&late, true), "route\ta");
        // Captured in place of "a", it is still "a" that has to be silent.
        let silent = Sink {
            instead_of: Some("a".into()),
            ..sink(SILENT)
        };
        assert_eq!(line(&silent, false), "route\ta");
        assert_eq!(line(&silent, true), "route\ta");
        assert_eq!(line(&sink(NO_DEVICE), true), "");
    }

    #[test]
    fn switches_survive_the_marker_file() {
        for line in ["mute\ta", "mute\ta\t[Out] Speaker", "route\ta b"] {
            assert_eq!(Switch::parse(line).unwrap().to_string(), line);
        }
        for line in ["", "mute", "route\ta\tb", "{0.0.0.00000000}.{1}"] {
            assert_eq!(Switch::parse(line), None, "{line}");
        }
    }
}
