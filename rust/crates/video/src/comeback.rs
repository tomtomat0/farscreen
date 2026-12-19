//! Finds out whether a graphics card that was given up works again, next to the running stream.

use std::sync::Arc;
use std::time::Duration;

use crossbeam_channel::{Receiver, TryRecvError};

use crate::capture::Picture;
use crate::catalog;
use crate::clock::Timestamp;
use crate::convert::Converter;
use crate::d3d::adapters;
use crate::encoder::{Encoder, EncoderSettings, Tag};
use crate::error::{Context, Result, VideoError, catch};
use crate::faults::Spot;
use crate::geometry::Size;
use crate::mf::{Runtime, device_manager};
use crate::pipeline::VideoEngine;
use crate::signal::{PreciseTimer, Signal};
use crate::warm::Kit;

/// How long one picture may take.
const PATIENCE: Duration = Duration::from_secs(3);

pub(crate) struct Comeback {
    /// Of the encoder. Ids of graphics cards change with a driver update.
    pub name: String,
    state: State,
}

enum State {
    Waiting(Timestamp),
    /// Disconnected without a result if it does not work.
    Trying(Receiver<Kit>),
}

pub(crate) enum News {
    Nothing,
    /// It is time to call [`Comeback::begin`].
    Due,
    Works(Box<Kit>),
    Failed,
}

impl Comeback {
    pub fn new(name: String, at: Timestamp) -> Self {
        let state = State::Waiting(at);
        Self { name, state }
    }

    pub fn poll(&self) -> News {
        match &self.state {
            State::Waiting(at) if Timestamp::now() >= *at => News::Due,
            State::Waiting(_) => News::Nothing,
            State::Trying(result) => match result.try_recv() {
                Ok(kit) => News::Works(Box::new(kit)),
                Err(TryRecvError::Empty) => News::Nothing,
                Err(TryRecvError::Disconnected) => News::Failed,
            },
        }
    }

    /// Nobody waits for the thread: a driver that blocks it must not hold up anything else. Sets
    /// `signal` when there is a result.
    pub fn begin(
        &mut self,
        engine: VideoEngine,
        settings: EncoderSettings,
        signal: Arc<Signal>,
    ) -> Result<()> {
        let (sender, result) = crossbeam_channel::bounded(1);
        let name = self.name.clone();
        std::thread::Builder::new()
            .name("farscreen-comeback".into())
            .spawn(move || {
                let kit = catch("the comeback thread", || try_out(&engine, &name, settings));
                match kit.and_then(|kit| kit) {
                    // If the pipeline has ended, this closes the encoder.
                    Ok(kit) => drop(sender.send(kit)),
                    Err(err) => tracing::info!(%err, name, "still not usable"),
                }
                drop(sender);
                signal.set();
            })
            .map_err(|err| VideoError::Thread(err.to_string()))?;
        self.state = State::Trying(result);
        Ok(())
    }
}

/// Opens a hardware encoder and has it encode one black picture.
fn try_out(engine: &VideoEngine, name: &str, settings: EncoderSettings) -> Result<Kit> {
    let _runtime = Runtime::enter()?;
    catalog::forget();
    let adapters = adapters()?;
    let info = catalog::encoders(&adapters, None)
        .into_iter()
        .find(|info| info.name == name)
        .ok_or_else(|| VideoError::NoEncoder(format!("{name} is gone")))?;
    let adapter = adapters.iter().find(|a| Some(a.id) == info.adapter);
    let device = engine.device(adapter.context("find the graphics card")?)?;
    let manager = device_manager(&device)?;
    engine.faults().check(Spot::Open { hardware: true })?;
    let signal = Arc::new(Signal::new()?);
    let ignore = Box::new(|_, _| {});
    let encoder = Encoder::open(&info, settings, &manager, Arc::clone(&signal), ignore)?;
    let mut kit = Kit {
        encoder,
        manager,
        device,
    };
    let mut converter = Converter::new(
        Arc::clone(&kit.device),
        &kit.manager,
        settings.size,
        settings.fps,
        Encoder::memory(&info),
    )?;
    let black = Picture::black(&kit.device, Size::new(640, 360))?;
    let still = converter.convert(&black, 0.0)?;
    let still = still.context("get a texture for the encoder")?;

    let timer = PreciseTimer::new()?;
    let start = Timestamp::now();
    let mut sent = false;
    while !kit.encoder.has_delivered() {
        if let Some(err) = kit.encoder.take_failure() {
            return Err(err);
        }
        let now = Timestamp::now();
        if now.since(start) > PATIENCE {
            return Err(VideoError::EncoderStalled(info.name));
        }
        if !sent && kit.encoder.is_ready() {
            let tag = Tag {
                time: now,
                picture_time: now,
                repeated: false,
            };
            let duration = Duration::from_millis(33);
            kit.encoder.encode(&still, duration, tag, true)?;
            sent = true;
        }
        timer.wait(&signal, now + Duration::from_millis(50));
    }
    kit.encoder.quiet()?;
    Ok(kit)
}
