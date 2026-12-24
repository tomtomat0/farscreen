//! Live streams over HTTP, and the media queue.

use super::newer_player;
use crate::{
    AudioParams, EngineCapabilities, EngineInput, Event, Events, FileInput, Lease, LiveFormat,
    LoadRequest, Opened, PipelineChange, PlayerAction, PlayerStatus, ReceiverDriver, Result, Shown,
    Task, VideoParams,
};
use farscreen_model::{
    FarscreenError, MediaItem, MediaQueueState, Receiver, RepeatMode, SessionStats, ToolsInfo,
};
use std::net::IpAddr;
use std::path::PathBuf;
use std::rc::Rc;

#[derive(Debug, Clone, PartialEq)]
pub struct LiveStreamRequest {
    /// `Http` or `Hls`.
    pub format: LiveFormat,
    pub input: EngineInput,
    pub video: Option<VideoParams>,
    pub audio: Option<AudioParams>,
    /// As in [`PipelineSpec`](crate::PipelineSpec).
    pub paused: bool,
}

#[derive(Debug, Clone)]
pub enum LiveStreamEvent {
    /// How many devices are reading.
    Clients(usize),
    /// This device began to read.
    Fetched(IpAddr),
    /// The stream changed so much that receivers must load it again. `None`: all of them.
    Reload(Option<IpAddr>),
    /// Complete every time: what is `None` is not known, also when it was before.
    Stats(SessionStats),
    Player(PlayerStatus),
    /// The same as [`PipelineEvent::Shows`](crate::PipelineEvent).
    Shows(Shown),
    /// The last event, with the same meaning as [`PipelineEvent::Stopped`](crate::PipelineEvent):
    /// `None` after `stop`, `SourceGone` when the captured window or screen is gone, and any other
    /// error is a failure. A file that is over does not end the stream; `Player` tells that.
    ///
    /// In TypeScript `ended` without an error meant that the source is gone, and `stop` was silent.
    Ended(Option<Rc<FarscreenError>>),
}

impl Event for LiveStreamEvent {
    fn replaces(&self, older: &Self) -> bool {
        match (self, older) {
            (Self::Clients(_), Self::Clients(_)) | (Self::Stats(_), Self::Stats(_)) => true,
            (Self::Fetched(a), Self::Fetched(b)) => a == b,
            (Self::Reload(a), Self::Reload(b)) => a == b,
            (Self::Player(new), Self::Player(old)) => newer_player(new, old),
            _ => false,
        }
    }

    fn comes_after(&self, older: &Self) -> bool {
        matches!((self, older), (Self::Player(_), Self::Player(_)))
    }

    fn is_last(&self) -> bool {
        matches!(self, Self::Ended(_))
    }
}

/// A stream that receivers fetch. It has one listener; `sessions` shares it between receivers and
/// passes the events on.
pub trait LiveStream {
    fn id(&self) -> &str;
    /// A new URL on every call, as `remote` reaches us.
    fn url_for(&self, remote: Option<IpAddr>) -> String;
    /// Changes with the content: a picture can come or go.
    fn mime(&self) -> String;
    fn is_hls(&self) -> bool;
    fn has_video(&self) -> bool;
    fn update(&self, change: PipelineChange);
    fn set_paused(&self, paused: bool);
    fn player(&self, action: PlayerAction);
    fn stop(&self) -> Task<()>;
}

pub trait LiveStreamService {
    /// Returns when there is something to fetch. Fails with `SourceGone` when the captured window
    /// or screen disappears before that.
    fn create(
        &self,
        request: LiveStreamRequest,
    ) -> Task<Result<Opened<dyn LiveStream, LiveStreamEvent>>>;
    /// The first that this PC can make.
    fn pick_format(&self, formats: &[LiveFormat], can: &EngineCapabilities) -> Option<LiveFormat>;
}

// ---- the queue ------------------------------------------------------------------------------------------

/// How a file will reach a receiver.
#[derive(Debug)]
pub enum PreparedMedia {
    /// Dropping the lease ends the conversion and withdraws the URLs.
    Url {
        request: LoadRequest,
        converted: bool,
        lease: Lease,
    },
    /// Play it here and send it live.
    Recapture {
        input: FileInput,
    },
    Unsupported {
        reason: String,
    },
}

pub trait MediaLibrary {
    /// Without `playback`, which belongs to the sessions.
    fn queue(&self) -> MediaQueueState;
    fn tools(&self) -> ToolsInfo;
    fn add(&self, paths: Vec<PathBuf>) -> Task<Result<Vec<MediaItem>>>;
    fn remove(&self, item_id: &str);
    fn clear(&self);
    fn move_to(&self, item_id: &str, index: usize);
    fn get(&self, item_id: &str) -> Option<MediaItem>;
    fn set_current(&self, item_id: Option<&str>);
    fn set_repeat(&self, repeat: RepeatMode);
    fn set_shuffle(&self, shuffle: bool);
    fn set_subtitle(&self, subtitle_id: Option<&str>);
    /// `manual`: the user asked, so "repeat one" goes on to the next.
    fn next_item(&self, manual: bool) -> Option<MediaItem>;
    fn previous_item(&self) -> Option<MediaItem>;
    fn prepare(
        &self,
        item: &MediaItem,
        receiver: &Receiver,
        driver: Rc<dyn ReceiverDriver>,
        start_sec: f64,
    ) -> Task<Result<PreparedMedia>>;
    /// Looks for ffmpeg again.
    fn refresh_tools(&self) -> Task<ToolsInfo>;
    fn events(&self) -> &Events<()>;
}
