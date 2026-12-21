use crate::{CastTimings, error};
use farscreen_core::{LoadRequest, Result, WallClock};
use farscreen_model::{ErrorCode, MediaKind, PlaybackState, PlaybackStatus};
use serde_json::{Value, json};
use tokio::sync::oneshot;
use tokio::time::Instant;

pub(crate) type Reply = oneshot::Sender<Result<()>>;

pub(crate) fn base_mime(mime: &str) -> String {
    mime.split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}

pub(crate) fn finite(value: f64) -> Option<f64> {
    value.is_finite().then_some(value)
}

pub(crate) fn number(value: &Value) -> Option<f64> {
    value.as_f64().and_then(finite)
}

pub(crate) fn build_load(request: &LoadRequest, session_id: &str) -> Value {
    let content_type = base_mime(&request.mime);
    let metadata_type = match request.kind {
        MediaKind::Image => 4,
        MediaKind::Audio => 3,
        MediaKind::Video => 0,
    };
    let mut metadata = json!({
        "metadataType": metadata_type,
        "title": request.title.chars().take(200).collect::<String>()
    });
    if let Some(art) = request.art_url.as_deref().filter(|s| !s.is_empty()) {
        metadata["images"] = json!([{"url": art}]);
    }
    let mut media = json!({
        "contentId": request.url,
        "contentType": content_type,
        "streamType": if request.live { "LIVE" } else { "BUFFERED" },
        "metadata": metadata
    });
    if request.live && content_type.contains("mpegurl") {
        // The default receiver otherwise expects MPEG-TS segments.
        media["hlsSegmentFormat"] = json!("fmp4");
        media["hlsVideoSegmentFormat"] = json!("fmp4");
    }
    if let Some(duration) = duration(request) {
        media["duration"] = json!(duration);
    }
    if !request.subtitles.is_empty() {
        let tracks: Vec<_> = request.subtitles.iter().take(32).enumerate().map(|(i, subtitle)| {
            json!({
                "trackId": i + 1, "type": "TEXT", "subtype": "SUBTITLES",
                "trackContentId": subtitle.url, "trackContentType": "text/vtt",
                "name": subtitle.label.chars().take(100).collect::<String>(),
                "language": subtitle.language.as_deref().filter(|s| !s.is_empty()).unwrap_or("und")
            })
        }).collect();
        media["tracks"] = json!(tracks);
        media["textTrackStyle"] = json!({
            "foregroundColor": "#FFFFFFFF", "backgroundColor": "#00000000",
            "edgeType": "OUTLINE", "edgeColor": "#000000FF", "fontScale": 1,
            "fontGenericFamily": "SANS_SERIF"
        });
    }
    let mut body = json!({
        "type": "LOAD", "sessionId": session_id, "media": media,
        "autoplay": true, "currentTime": start(request)
    });
    if let Some(index) = request
        .active_subtitle
        .filter(|&i| i < request.subtitles.len().min(32))
    {
        body["activeTrackIds"] = json!([index + 1]);
    }
    body
}

fn duration(request: &LoadRequest) -> Option<f64> {
    request
        .duration_sec
        .and_then(finite)
        .filter(|&v| v > 0.0 && !request.live)
}

fn start(request: &LoadRequest) -> f64 {
    request
        .start_sec
        .and_then(finite)
        .filter(|&v| v > 0.0 && !request.live && request.seekable)
        .unwrap_or_default()
}

pub(crate) struct Loading {
    pub(crate) reply: Option<Reply>,
    pub(crate) soft: Instant,
    pub(crate) hard: Instant,
}

impl Loading {
    pub(crate) fn accept(&mut self) {
        if let Some(reply) = self.reply.take() {
            let _ = reply.send(Ok(()));
        }
    }

    pub(crate) fn fail(&mut self, code: ErrorCode, message: impl Into<String>) {
        if let Some(reply) = self.reply.take() {
            let _ = reply.send(Err(error(code, message)));
        }
    }
}

pub(crate) struct Media {
    pub(crate) request: LoadRequest,
    pub(crate) generation: u32,
    pub(crate) id: Option<u64>,
    pub(crate) loading: Option<Loading>,
    pub(crate) tick: Instant,
    pub(crate) sync: Instant,
    last: PlaybackStatus,
    sampled: Instant,
    duration: Option<f64>,
    rate: f64,
    has_played: bool,
}

pub(crate) enum Update {
    Ignore,
    Status(PlaybackState, f64),
    End(PlaybackState, f64),
    Error(f64),
    Takeover,
}

impl Media {
    pub(crate) fn new(
        request: LoadRequest,
        generation: u32,
        reply: Reply,
        timings: CastTimings,
    ) -> Self {
        let now = Instant::now();
        Self {
            request,
            generation,
            id: None,
            loading: Some(Loading {
                reply: Some(reply),
                soft: now + timings.load_accept,
                hard: now + timings.load,
            }),
            tick: now + timings.tick,
            sync: now + timings.sync,
            last: PlaybackStatus::IDLE,
            sampled: now,
            duration: None,
            rate: 1.0,
            has_played: false,
        }
    }

    pub(crate) fn initial(&mut self, clock: &dyn WallClock) -> PlaybackStatus {
        self.status(PlaybackState::Loading, start(&self.request), None, clock)
    }

    pub(crate) fn status(
        &mut self,
        state: PlaybackState,
        position_sec: f64,
        error: Option<String>,
        clock: &dyn WallClock,
    ) -> PlaybackStatus {
        self.last = PlaybackStatus {
            state,
            position_sec,
            duration_sec: if self.request.live {
                None
            } else {
                self.duration.or_else(|| duration(&self.request))
            },
            at: clock.now_ms(),
            error,
        };
        self.sampled = Instant::now();
        self.last.clone()
    }

    pub(crate) fn progress(&mut self, clock: &dyn WallClock) -> Option<PlaybackStatus> {
        if self.last.state != PlaybackState::Playing {
            return None;
        }
        let position = self.last.position_sec + self.sampled.elapsed().as_secs_f64() * self.rate;
        let position = self.last.duration_sec.map_or(position, |d| position.min(d));
        Some(self.status(PlaybackState::Playing, position, None, clock))
    }

    pub(crate) fn position(&self) -> f64 {
        self.last.position_sec
    }

    pub(crate) fn apply(&mut self, entry: &Value) -> Update {
        if let Some(d) = number(&entry["media"]["duration"]).filter(|&d| d > 0.0) {
            self.duration = Some(d);
        }
        if let Some(rate) = number(&entry["playbackRate"]).filter(|&r| r > 0.0 && r <= 16.0) {
            self.rate = rate;
        }
        let pos = number(&entry["currentTime"])
            .filter(|&p| p >= 0.0)
            .unwrap_or(self.position());
        match entry["playerState"].as_str() {
            Some("PLAYING") => {
                self.has_played = true;
                Update::Status(PlaybackState::Playing, pos)
            }
            Some("PAUSED") => {
                self.has_played = true;
                Update::Status(PlaybackState::Paused, pos)
            }
            Some("LOADING") => Update::Status(PlaybackState::Loading, pos),
            Some("BUFFERING") if self.has_played => Update::Status(PlaybackState::Buffering, pos),
            Some("BUFFERING") => Update::Status(PlaybackState::Loading, pos),
            Some("IDLE") => match entry["idleReason"].as_str() {
                Some("FINISHED") => Update::End(PlaybackState::Ended, self.duration.unwrap_or(pos)),
                Some("CANCELLED") => Update::End(PlaybackState::Idle, pos),
                Some("INTERRUPTED") if self.loading.is_none() => Update::Takeover,
                Some("ERROR") => Update::Error(pos),
                _ => Update::Ignore,
            },
            _ => Update::Ignore,
        }
    }
}
