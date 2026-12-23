//! Pure decisions: what to ask the engine for, given a source, a receiver and the settings.

use farscreen_core::{
    AudioParams, EngineCapabilities, EngineInput, FileInput, LiveFormat, LiveLimits, MirrorFormat,
    ReceiverDriver, Result, Shown, VideoParams, Want,
};
use farscreen_model::{
    ErrorCode, FarscreenError, PortalSource, Receiver, Settings, SettingsKey, SourceSpec,
    resolve_quality,
};

/// What a receiver gets when its driver names no limits.
pub const NO_LIMITS: LiveLimits = LiveLimits {
    max_width: 3840,
    max_height: 2160,
    max_fps: 60,
    max_video_kbps: 40_000,
};

/// Settings that change running live sessions.
pub const LIVE_SETTINGS: &[SettingsKey] = &[
    SettingsKey::Quality,
    SettingsKey::FrameRate,
    SettingsKey::MaxHeight,
    SettingsKey::SendAudio,
    SettingsKey::MuteLocalAudio,
    SettingsKey::UnderscanPercent,
    SettingsKey::PreferMotion,
];

/// What a live plan captures.
#[derive(Debug, Clone, PartialEq)]
pub enum PlanSource {
    /// A screen or a window.
    Desktop {
        /// The id of the screen or window.
        source_id: String,
    },
    /// The sound of this computer.
    Audio,
    /// A file that the engine plays.
    File(FileInput),
}

impl PlanSource {
    /// The plan source of a source that is not the queue.
    pub fn of(source: &SourceSpec) -> Option<Self> {
        match source {
            SourceSpec::Display { source_id, .. } | SourceSpec::Window { source_id } => {
                Some(Self::Desktop {
                    source_id: source_id.clone(),
                })
            }
            SourceSpec::Audio => Some(Self::Audio),
            SourceSpec::Media => None,
        }
    }
}

/// What to ask the engine for, and in which format the receiver gets it.
#[derive(Debug, Clone, PartialEq)]
pub struct LivePlan {
    /// What the engine captures or plays.
    pub input: EngineInput,
    /// The picture, if any.
    pub video: Option<VideoParams>,
    /// The sound, if any.
    pub audio: Option<AudioParams>,
    /// How the receiver gets it.
    pub format: LiveFormat,
    /// Equal keys mean the same encoded output.
    pub key: String,
}

impl LivePlan {
    fn key(
        format: &LiveFormat,
        input: &EngineInput,
        video: &Option<VideoParams>,
        audio: &Option<AudioParams>,
    ) -> String {
        format!("{:?}", (format, input, video, audio))
    }

    /// The screen or window that is captured.
    pub fn source_id(&self) -> Option<&str> {
        match &self.input {
            EngineInput::Desktop { source_id, .. } => Some(source_id),
            _ => None,
        }
    }

    /// The desktop's dialog that picks what is captured.
    pub fn portal(&self) -> Option<PortalSource> {
        self.source_id().and_then(PortalSource::of)
    }

    /// Takes over what the engine says that it shows. While it is still `asked` for this plan, only the
    /// answer to that counts, and not one to an earlier question. Returns whether the plan is what is
    /// shown now.
    pub fn follow(&mut self, shown: &Shown, asked: bool) -> bool {
        let EngineInput::Desktop { source_id, .. } = &mut self.input else {
            return false;
        };
        if *source_id == shown.source_id {
            return true;
        }
        if asked && shown.instead_of.as_ref() != Some(source_id) {
            return false;
        }
        source_id.clone_from(&shown.source_id);
        self.key = Self::key(&self.format, &self.input, &self.video, &self.audio);
        true
    }
}

/// Encoder limits from the settings within what the receiver takes.
pub fn video_params(settings: &Settings, limits: LiveLimits) -> VideoParams {
    let q = resolve_quality(settings.quality, settings.max_height, settings.frame_rate);
    let max_height = q.max_height.min(limits.max_height);
    VideoParams {
        max_height,
        // 16:9 of that height, rounded up to an even number.
        max_width: limits.max_width.min((max_height * 16).div_ceil(18) * 2),
        max_fps: q.fps.min(limits.max_fps),
        bitrate_kbps: q.video_kbps.min(limits.max_video_kbps),
        motion: settings.prefer_motion,
        underscan_percent: settings.underscan_percent.clamp(0.0, 10.0),
    }
}

/// The picture a mirroring receiver agreed to, within what the plan allows.
pub fn mirror_video(plan: VideoParams, format: MirrorFormat) -> VideoParams {
    VideoParams {
        max_width: plan.max_width.min(format.width),
        max_height: plan.max_height.min(format.height),
        max_fps: plan.max_fps.min(format.fps),
        bitrate_kbps: plan.bitrate_kbps.min(format.max_video_kbps),
        ..plan
    }
}

/// Everything a plan depends on.
pub struct PlanArgs<'a> {
    /// What to capture.
    pub source: &'a PlanSource,
    /// Who gets it.
    pub receiver: &'a Receiver,
    /// The driver of the receiver's family, for its formats.
    pub driver: &'a dyn ReceiverDriver,
    /// The user's quality settings.
    pub settings: &'a Settings,
    /// What the engine can encode.
    pub capabilities: &'a EngineCapabilities,
    /// Chooses one of the formats the receiver offers.
    pub pick_format: &'a dyn Fn(&[LiveFormat], &EngineCapabilities) -> Option<LiveFormat>,
}

/// Fails with `Unsupported` and a sentence for the user when nothing fits.
pub fn plan_live(args: &PlanArgs<'_>) -> Result<LivePlan> {
    let PlanArgs {
        source,
        receiver,
        driver,
        settings,
        capabilities,
        ..
    } = *args;
    let file = match source {
        PlanSource::File(file) => Some(file),
        _ => None,
    };
    let desktop = matches!(source, PlanSource::Desktop { .. });
    let caps = &receiver.capabilities;

    let video = (desktop || file.is_some_and(|f| f.has_video)) && caps.live_video;
    // Computer audio needs a working loopback capture; a file brings its own sound.
    let audio_available = file.is_some() || capabilities.system_audio;
    // A speaker can only play the sound of a screen, so "send audio" off makes no sense there.
    let audio = caps.live_audio && audio_available && (!desktop || settings.send_audio || !video);
    if !video && !audio {
        let why = if caps.live_audio && !audio_available {
            "The sound of this computer cannot be captured.".to_owned()
        } else if *source == PlanSource::Audio {
            format!("{} cannot play the sound of this computer.", receiver.name)
        } else {
            format!("{} cannot show a live screen.", receiver.name)
        };
        let text = match &receiver.note {
            Some(note) if !caps.live_audio => format!("{why} {note}"),
            _ => why,
        };
        return Err(FarscreenError::new(ErrorCode::Unsupported, text));
    }

    let mut wants = vec![Want { video, audio }];
    // Better a silent picture than none.
    if video && audio {
        wants.push(Want {
            video: true,
            audio: false,
        });
    }
    for want in wants {
        let formats = driver.live_formats(receiver, want);
        let Some(format) = (args.pick_format)(&formats, capabilities) else {
            continue;
        };
        let (carries_video, carries_audio) = carries(&format, want);
        let q = resolve_quality(settings.quality, settings.max_height, settings.frame_rate);
        let limits = driver.live_limits(receiver).unwrap_or(NO_LIMITS);
        let video = carries_video.then(|| video_params(settings, limits));
        let audio = carries_audio.then(|| AudioParams {
            bitrate_kbps: q.audio_kbps,
            mute_local: file.is_none() && settings.mute_local_audio,
        });
        let input = match source {
            PlanSource::File(file) => EngineInput::File(file.clone()),
            PlanSource::Desktop { source_id } if carries_video => EngineInput::Desktop {
                source_id: source_id.clone(),
                audio: carries_audio,
            },
            _ => EngineInput::Audio,
        };
        let key = LivePlan::key(&format, &input, &video, &audio);
        return Ok(LivePlan {
            input,
            video,
            audio,
            format,
            key,
        });
    }
    let text = format!(
        "{} does not support any live format this computer can produce.",
        receiver.name
    );
    Err(FarscreenError::new(ErrorCode::Unsupported, text))
}

/// Whether a format carries a picture and sound.
fn carries(format: &LiveFormat, want: Want) -> (bool, bool) {
    match *format {
        LiveFormat::WebRtc => (want.video, want.audio),
        LiveFormat::Http { video, audio, .. } | LiveFormat::Hls { video, audio, .. } => {
            (video, audio)
        }
        LiveFormat::Pcm { .. } => (false, true),
        LiveFormat::AirplayMirror { audio } => (true, audio),
    }
}

/// Whether a running consumer can switch from one plan to the other without being set up again.
pub fn same_shape(a: &LivePlan, b: &LivePlan) -> bool {
    a.format == b.format
        && a.video.is_some() == b.video.is_some()
        && a.audio.is_some() == b.audio.is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use farscreen_core::testing::{FakeDriver, receiver};
    use farscreen_core::{LiveContainer, ReceiverDriver};
    use farscreen_model::{FrameRate, QualityPreset, ReceiverFamily};

    const CAPS: EngineCapabilities = EngineCapabilities {
        video: true,
        system_audio: true,
    };

    fn first(formats: &[LiveFormat], _: &EngineCapabilities) -> Option<LiveFormat> {
        formats.first().cloned()
    }

    /// "planning respects limits of the receiver and falls back to a silent picture"
    #[test]
    fn planning_respects_limits_of_the_receiver_and_falls_back_to_a_silent_picture() {
        let tv = receiver("tv", ReceiverFamily::Cast);
        let driver = FakeDriver::new(ReceiverFamily::Cast);
        driver.limits.set(Some(LiveLimits {
            max_width: 1280,
            max_height: 720,
            max_fps: 30,
            max_video_kbps: 5000,
        }));
        // Only a silent picture is offered.
        *driver.formats.borrow_mut() = vec![LiveFormat::Http {
            container: LiveContainer::Mp4,
            video: true,
            audio: false,
        }];
        struct Silent(std::rc::Rc<FakeDriver>);
        impl ReceiverDriver for Silent {
            fn family(&self) -> ReceiverFamily {
                self.0.family()
            }
            fn live_formats(&self, r: &Receiver, want: Want) -> Vec<LiveFormat> {
                if want.audio {
                    Vec::new()
                } else {
                    self.0.live_formats(r, want)
                }
            }
            fn live_limits(&self, r: &Receiver) -> Option<LiveLimits> {
                self.0.live_limits(r)
            }
            fn media_support(
                &self,
                r: &Receiver,
                item: &farscreen_model::MediaItem,
            ) -> farscreen_core::MediaSupport {
                self.0.media_support(r, item)
            }
            fn connect(
                &self,
                r: Receiver,
                c: Option<farscreen_core::StoredCredential>,
            ) -> farscreen_core::Task<
                Result<
                    farscreen_core::Opened<
                        dyn farscreen_core::ReceiverConnection,
                        farscreen_core::ConnectionEvent,
                    >,
                >,
            > {
                self.0.connect(r, c)
            }
        }
        let silent = Silent(driver);
        let settings = Settings {
            quality: QualityPreset::Max,
            frame_rate: FrameRate::Fps60,
            prefer_motion: true,
            ..Settings::default()
        };
        let source = PlanSource::Desktop {
            source_id: "screen:1".into(),
        };
        let plan = plan_live(&PlanArgs {
            source: &source,
            receiver: &tv,
            driver: &silent,
            settings: &settings,
            capabilities: &CAPS,
            pick_format: &first,
        })
        .unwrap();
        assert_eq!(
            plan.video,
            Some(VideoParams {
                max_width: 1280,
                max_height: 720,
                max_fps: 30,
                bitrate_kbps: 5000,
                motion: true,
                underscan_percent: 0.0,
            })
        );
        assert_eq!(plan.audio, None);
        assert_eq!(
            plan.input,
            EngineInput::Desktop {
                source_id: "screen:1".into(),
                audio: false
            }
        );

        let error = plan_live(&PlanArgs {
            source: &PlanSource::Audio,
            receiver: &tv,
            driver: &silent,
            settings: &Settings::default(),
            capabilities: &EngineCapabilities {
                system_audio: false,
                ..CAPS
            },
            pick_format: &first,
        })
        .unwrap_err();
        assert!(error.message.contains("cannot be captured"), "{error}");
    }

    #[test]
    fn widths_follow_the_height() {
        let params = video_params(&Settings::default(), NO_LIMITS);
        assert_eq!((params.max_width, params.max_height), (1920, 1080));
        let small = video_params(
            &Settings {
                quality: QualityPreset::DataSaver,
                ..Settings::default()
            },
            NO_LIMITS,
        );
        assert_eq!((small.max_width, small.max_height), (1280, 720));
    }
}
