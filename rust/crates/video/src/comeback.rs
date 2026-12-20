//! Finds out whether a graphics card that was given up works again, next to the running stream.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crossbeam_channel::{Receiver, TryRecvError};
use parking_lot::Mutex;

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
use crate::warm::{Closing, Kit};

/// How long one picture may take.
const PATIENCE: Duration = Duration::from_secs(3);

pub(crate) struct Comeback {
    /// Of the encoder. Ids of graphics cards change with a driver update.
    pub name: String,
    state: State,
}

enum State {
    Waiting(Timestamp),
    Trying {
        /// Disconnected without a result if it does not work.
        result: Receiver<Kit>,
        attempt: Arc<Attempt>,
        engine: VideoEngine,
    },
}

/// What a pipeline can do about its attempt: give it up. The thread notices that between two
/// steps, and after it no graphics device is held any more.
#[derive(Default)]
struct Attempt {
    given_up: AtomicBool,
    /// Dropped together with the last reference, which is that of the thread while it runs.
    closing: Mutex<Option<Closing>>,
}

impl Attempt {
    fn check(&self) -> Result<()> {
        match self.given_up.load(Ordering::Acquire) {
            true => Err(VideoError::NoEncoder("nobody waits for it".into())),
            false => Ok(()),
        }
    }
}

impl Drop for Comeback {
    /// Whoever lets go of the graphics cards has to wait for the thread, see [`Closing`].
    fn drop(&mut self) {
        if let State::Trying {
            attempt, engine, ..
        } = &self.state
        {
            *attempt.closing.lock() = Some(engine.warm().closing());
            attempt.given_up.store(true, Ordering::Release);
        }
    }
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
            State::Trying { result, .. } => match result.try_recv() {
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
        let attempt = Arc::new(Attempt::default());
        let name = self.name.clone();
        let state = State::Trying {
            result,
            attempt: Arc::clone(&attempt),
            engine: engine.clone(),
        };
        std::thread::Builder::new()
            .name("farscreen-comeback".into())
            .spawn(move || {
                let work = || try_out(&engine, &name, settings, &attempt);
                let kit = catch("the comeback thread", work);
                match kit.and_then(|kit| kit) {
                    // If the pipeline has ended, this closes the encoder.
                    Ok(kit) => drop(sender.send(kit)),
                    Err(err) => tracing::info!(%err, name, "still not usable"),
                }
                drop(sender);
                signal.set();
                // Last, when nothing else is left.
                drop(attempt);
            })
            .map_err(|err| VideoError::Thread(err.to_string()))?;
        self.state = state;
        Ok(())
    }
}

/// Opens a hardware encoder and has it encode one black picture.
fn try_out(
    engine: &VideoEngine,
    name: &str,
    settings: EncoderSettings,
    attempt: &Attempt,
) -> Result<Kit> {
    let runtime = Runtime::enter()?;
    catalog::forget();
    let adapters = adapters()?;
    let info = catalog::encoders(&adapters, None)
        .into_iter()
        .find(|info| info.name == name)
        .ok_or_else(|| VideoError::NoEncoder(format!("{name} is gone")))?;
    attempt.check()?;
    let adapter = adapters.iter().find(|a| Some(a.id) == info.adapter);
    let device = engine.device(adapter.context("find the graphics card")?)?;
    let manager = device_manager(&device)?;
    attempt.check()?;
    engine.faults().check(Spot::Open { hardware: true })?;
    let signal = Arc::new(Signal::new()?);
    let ignore = Box::new(|_, _| {});
    let encoder = Encoder::open(&info, settings, &manager, Arc::clone(&signal), ignore)?;
    let mut kit = Kit {
        encoder,
        manager,
        device,
        _runtime: runtime,
    };
    attempt.check()?;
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
        attempt.check()?;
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
