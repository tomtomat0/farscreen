//! Computer sound as the audio track of a connection.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use crate::AudioError;
use crate::audio::{
    CaptureHealth, OPUS_BLOCK_FRAMES, OPUS_SAMPLE_RATE, OpusEncoder, PcmSpec, Subscription,
    SystemAudio,
};
use crate::rtc::{AudioPacket, MediaSender};

/// Encodes computer sound for one connection until it is dropped.
pub struct SoundTrack {
    subscription: Subscription,
    kbps: Arc<AtomicU32>,
}

impl SoundTrack {
    pub fn start(
        audio: &SystemAudio,
        media: MediaSender,
        kbps: u32,
        mute_local: bool,
    ) -> Result<Self, AudioError> {
        let mut encoder = OpusEncoder::new(kbps)?;
        let wanted = Arc::new(AtomicU32::new(kbps));
        let mut current = kbps;
        let spec = PcmSpec {
            sample_rate: OPUS_SAMPLE_RATE,
            block_frames: OPUS_BLOCK_FRAMES,
            mute_local,
        };
        let shared = wanted.clone();
        let subscription = audio.subscribe(spec, move |block| {
            let kbps = shared.load(Ordering::Relaxed);
            if kbps != current && encoder.set_bitrate(kbps).is_ok() {
                current = kbps;
            }
            match encoder.encode(block.samples) {
                Ok(data) => {
                    media.audio(AudioPacket {
                        data,
                        frame_index: block.frame_index,
                        captured: block.captured,
                    });
                }
                Err(err) => tracing::warn!(%err, "sound was not encoded"),
            }
        })?;
        Ok(Self {
            subscription,
            kbps: wanted,
        })
    }

    pub fn set_bitrate(&self, kbps: u32) {
        self.kbps.store(kbps, Ordering::Relaxed);
    }

    /// While paused, the track goes on with silence.
    pub fn set_paused(&self, paused: bool) {
        self.subscription.set_paused(paused);
    }

    pub fn health(&self) -> CaptureHealth {
        self.subscription.health()
    }
}
