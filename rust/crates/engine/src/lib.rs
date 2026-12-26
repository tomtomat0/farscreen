//! Pipelines, sources, thumbnails and previews.
//!
//! [`Engine`] is the [`EngineClient`] of the app: every pipeline is a handle on the core thread
//! that sends messages to one control thread, which owns everything of video, rtc and codec and
//! is the only place where they are opened, changed and dropped. Pictures and sound go from the
//! media threads to their writers without touching the core thread. [`Sources`] lists screens
//! and windows with thumbnails.

#![deny(clippy::await_holding_refcell_ref)]

mod backend;
mod client;
mod clock;
mod control;
mod convert;
mod ffmpeg;
mod player;
mod sources;
mod thumbs;

#[cfg(test)]
mod tests;

use std::ops::RangeInclusive;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use farscreen_core::{
    DecoderFactory, EngineCapabilities, EngineClient, Events, Opened, Pipeline, PipelineEvent,
    PipelineSpec, PreviewReady, Result, Task,
};

#[cfg(target_os = "linux")]
use farscreen_model::{PortalSource, SourceSpec};
#[cfg(target_os = "linux")]
use farscreen_video::portal::Choice;
use farscreen_video::{EncoderInfo, VideoError};

pub use sources::{List, Sources};
pub use thumbs::{Grab, grab};

use backend::RealBackend;
use client::Client;

/// How the engine is set up.
#[derive(Debug, Clone)]
pub struct EngineOptions {
    /// Where rtc's `LocalMute` keeps its marker (3.2, rule 10). Without it, `mute_local` is
    /// ignored. Tests pass None: the real switch belongs to whoever sits at the computer.
    pub mute_marker: Option<PathBuf>,
    /// Offer the addresses of this computer's networks to WebRTC viewers, besides 127.0.0.1.
    /// Tests turn it off, because Windows asks about the firewall otherwise.
    pub rtc_network: bool,
    /// Local ports for WebRTC; None lets the system choose.
    pub rtc_ports: Option<RangeInclusive<u16>>,
}

impl Default for EngineOptions {
    fn default() -> Self {
        Self {
            mute_marker: None,
            rtc_network: true,
            rtc_ports: None,
        }
    }
}

/// The engine of the app. Starts its control thread on first use; dropping it ends that thread
/// without waiting.
pub struct Engine {
    client: Client<RealBackend>,
}

impl Engine {
    #[cfg(target_os = "linux")]
    fn may_ask(&self, source: &SourceSpec, allow: fn(Choice)) {
        let Some(portal) = source.portal() else {
            farscreen_video::portal::nothing_chosen();
            return;
        };
        allow(match portal {
            PortalSource::Chosen => Choice::Last,
            PortalSource::New => Choice::New,
            PortalSource::Virtual => Choice::Virtual,
        });
        if portal == PortalSource::New {
            // In turn with the starts, and without a thread there is nothing to ask again for.
            self.client.job(RealBackend::ask_again);
        }
    }

    /// Must be called on the core thread, inside its runtime. Files that need ffmpeg are
    /// refused as `Unsupported`; see [`Engine::with_decoder`].
    pub fn new(options: EngineOptions) -> Rc<Self> {
        Self::build(options, None)
    }

    /// Like [`Engine::new`], and plays files that need ffmpeg with `decoder`, which app gets from
    /// media (`farscreen_media::decoder_factory`, section 5.2).
    pub fn with_decoder(options: EngineOptions, decoder: DecoderFactory) -> Rc<Self> {
        Self::build(options, Some(decoder))
    }

    fn build(options: EngineOptions, decoder: Option<DecoderFactory>) -> Rc<Self> {
        let options = Arc::new(options);
        let probe = Arc::new(probe);
        let client = Client::new(move |post| RealBackend::new(post, options, decoder), probe);
        Rc::new(Self { client })
    }
}

/// What this computer can do: looking for encoders takes about a second the first time.
fn probe() -> EngineCapabilities {
    let video = can_encode(farscreen_video::VideoEngine::encoders(None));
    // Process loopback exists from Windows 10 2004 on, the device's loopback always, and PipeWire
    // and PulseAudio have a monitor of every output: sound can be taken wherever there is a sound
    // device, and its absence shows when a pipeline starts.
    EngineCapabilities {
        video,
        system_audio: true,
    }
}

/// This is asked once, so a computer that is only busy now must not count as one without encoders.
fn can_encode(found: std::result::Result<Vec<EncoderInfo>, VideoError>) -> bool {
    match found {
        Ok(encoders) => !encoders.is_empty(),
        #[cfg(target_os = "linux")]
        Err(err @ VideoError::Busy(_)) => {
            tracing::warn!(%err, "the encoders could not be tested");
            true
        }
        Err(err) => {
            tracing::warn!(%err, "no H.264 encoder was found");
            false
        }
    }
}

impl EngineClient for Engine {
    fn capabilities(&self) -> Task<EngineCapabilities> {
        self.client.capabilities()
    }

    fn known_capabilities(&self) -> Option<EngineCapabilities> {
        self.client.known_capabilities()
    }

    fn start(&self, spec: PipelineSpec) -> Task<Result<Opened<dyn Pipeline, PipelineEvent>>> {
        self.client.start(spec)
    }

    #[cfg(target_os = "linux")]
    fn nothing_chosen(&self) {
        farscreen_video::portal::nothing_chosen();
    }

    #[cfg(target_os = "linux")]
    fn source_chosen(&self, source: &SourceSpec) {
        self.may_ask(source, farscreen_video::portal::may_ask);
    }

    #[cfg(target_os = "linux")]
    fn source_tried_again(&self, source: &SourceSpec) {
        self.may_ask(source, farscreen_video::portal::may_ask_again);
    }

    fn set_preview_sources(&self, sources: &[String], every: Duration, max_width: u32) {
        self.client.set_preview_sources(sources, every, max_width);
    }

    fn preview(&self, source_id: &str) -> Option<(Bytes, u64)> {
        self.client.preview(source_id)
    }

    fn previews(&self) -> &Events<PreviewReady> {
        self.client.previews()
    }

    fn stop_all(&self) -> Task<()> {
        self.client.stop_all()
    }

    fn allow_start(&self) {
        self.client.allow_start();
    }
}
