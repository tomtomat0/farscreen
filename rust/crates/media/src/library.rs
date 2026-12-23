//! The media library: the queue of files (kept across restarts as paths), probing, subtitles and
//! cover art. How a file reaches a receiver (`prepare`) and finding ffmpeg are package 15's.

use crate::formats::{ProbeInfo, SubtitleStream, by_extension, extension_of, file_name};
use crate::languages::language_name;
use crate::probe::{apply_ffprobe, display_title, probe_headers};
use crate::queue::{PlayOrder, Random};
use crate::source::FileSource;
use crate::subtitles::{Sidecar, find_sidecars, unique_labels};
use farscreen_core::{
    BaseDeps, Events, HttpService, MediaLibrary, PreparedMedia, ReceiverDriver, Result, Task,
    blocking, ids, spawn_logged,
};
use farscreen_model::{
    AudioTrackInfo, Command, CommandOrigin, CommandType, ErrorCode, FarscreenError, MediaItem,
    MediaKind, MediaQueueState, NoticeLevel, PlaybackStatus, Receiver, RepeatMode, SubtitleOrigin,
    SubtitleTrack, ToolsInfo,
};
use futures_util::future::{FutureExt, LocalBoxFuture, Shared};
use futures_util::{StreamExt, stream};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::collections::HashMap;
use std::future::ready;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::Arc;

const QUEUE_KEY: &str = "media.queue";
const MAX_QUEUE: usize = 5000;
const MAX_ADD: usize = 1000;
/// Longest path Windows takes, in UTF-16 units. Linux takes less and says so itself.
const MAX_PATH: usize = 32767;
const PROBE_CONCURRENCY: usize = 3;
const MAX_ART_BYTES: u64 = 4 * 1024 * 1024;
const ART_NAMES: [&str; 5] = ["cover", "folder", "front", "albumart", "album"];
const NOT_UTF8: &str =
    "The name of this file or of its folder is not UTF-8 text. Rename it, then add it again.";
const CLOSING: &str = "Farscreen is closing.";

/// Whether Windows can decode one kind of track of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decodable {
    /// None found, or Windows does not know this kind of track.
    Missing,
    /// There is one, but no decoder for it here.
    Unreadable,
    /// Its beginning was decoded.
    Ready,
}

/// What Windows can decode of a file: the answer of codec's `FileReader::probe`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Decoded {
    /// The first sound track.
    pub sound: Decodable,
    /// The first picture track; cover art of music is not one.
    pub picture: Decodable,
}

/// Asks Media Foundation about a file. app hands in codec's `FileReader::probe` (section 5.3),
/// so media does not depend on codec. It may block for up to 5 s, so it runs on the pool.
pub type DecodeProbe = Arc<dyn Fn(&Path) -> Option<Decoded> + Send + Sync>;

/// Runs ffprobe on a file and returns its JSON. Package 15 sets it once ffprobe is found.
pub(crate) type Ffprobe = Rc<dyn Fn(PathBuf) -> Task<Option<Value>>>;

/// What the library is made with.
pub struct MediaDeps {
    /// The basic services.
    pub base: BaseDeps,
    /// Publishes files, subtitles and cover art for receivers (package 15).
    pub http: Rc<dyn HttpService>,
    /// Whether Windows can play a file here (package 15).
    pub decode_probe: DecodeProbe,
}

/// Choices for tests.
#[derive(Default)]
pub struct MediaOptions {
    /// Shuffles; system randomness when `None`.
    pub random: Option<Random>,
}

/// A file in the queue with what probing found.
#[derive(Clone)]
pub(crate) struct Entry {
    pub item: MediaItem,
    pub info: ProbeInfo,
    pub sidecars: Vec<Sidecar>,
    /// A picture next to the file (cover.jpg, <name>.jpg).
    pub art: Option<PathBuf>,
}

/// A probed file before it gets an id.
struct Probed {
    path: String,
    size: u64,
    info: ProbeInfo,
    sidecars: Vec<Sidecar>,
    art: Option<PathBuf>,
}

type Restore = Shared<LocalBoxFuture<'static, ()>>;

struct State {
    entries: HashMap<String, Entry>,
    /// The public items in the user's order.
    list: Vec<MediaItem>,
    order: PlayOrder,
    subtitle: Option<String>,
    tools: ToolsInfo,
    ffprobe: Option<Ffprobe>,
    restore: Option<Restore>,
    /// The saved queue is only written once it has been read back.
    restore_done: bool,
    closed: bool,
}

/// The queue of files. Lives on the core thread.
pub struct Library {
    me: Weak<Library>,
    deps: MediaDeps,
    state: RefCell<State>,
    events: Events<()>,
    /// Package 15: tools, encoders and deliveries.
    pub(crate) delivery: Rc<crate::prepare::Delivery>,
}

impl Library {
    /// Registers the queue commands and the `tools` slice. Does no I/O: the saved queue is read
    /// on the first `add` or `refresh_tools`.
    pub fn new(deps: MediaDeps, options: MediaOptions) -> Rc<Self> {
        let order = options
            .random
            .map_or_else(PlayOrder::default, PlayOrder::new);
        let library = Rc::new_cyclic(|me| Self {
            me: me.clone(),
            deps,
            state: RefCell::new(State {
                entries: HashMap::new(),
                list: Vec::new(),
                order,
                subtitle: None,
                tools: ToolsInfo::default(),
                ffprobe: None,
                restore: None,
                restore_done: false,
                closed: false,
            }),
            events: Events::new(),
            delivery: crate::prepare::Delivery::new(),
        });
        let base = &library.deps.base;
        base.state.provide("tools", {
            let me = Rc::downgrade(&library);
            move |state| {
                if let Some(me) = me.upgrade() {
                    state.tools = me.tools();
                }
            }
        });
        let types = [
            CommandType::MediaAdd,
            CommandType::MediaRemove,
            CommandType::MediaClear,
            CommandType::MediaMove,
            CommandType::MediaSetRepeat,
            CommandType::MediaSetShuffle,
        ];
        let me = Rc::downgrade(&library);
        base.bus.register(&types, move |command, _origin| {
            let Some(me) = me.upgrade() else {
                return Box::pin(ready(Err(FarscreenError::new(
                    ErrorCode::Cancelled,
                    CLOSING,
                ))));
            };
            me.command(command)
        });
        library
    }

    /// The item ids of the current queue, in the user's order (tests, diagnostics).
    pub fn items(&self) -> Vec<MediaItem> {
        self.state.borrow().list.clone()
    }

    /// The item that is loaded.
    pub fn current_id(&self) -> Option<String> {
        self.state.borrow().order.current.clone()
    }

    /// The repeat mode.
    pub fn repeat(&self) -> RepeatMode {
        self.state.borrow().order.repeat
    }

    /// Stops all work: later results are dropped and nothing is saved any more.
    pub fn close(&self) {
        self.state.borrow_mut().closed = true;
        self.delivery.close();
    }

    // ---- seams for package 15 ---------------------------------------------------------------------

    /// What ffmpeg detection found. Embedded subtitles appear or go with ffmpeg.
    pub(crate) fn set_tools(&self, tools: ToolsInfo, ffprobe: Option<Ffprobe>) {
        let mut state = self.state.borrow_mut();
        let ffmpeg_changed = state.tools.ffmpeg_path != tools.ffmpeg_path;
        state.tools = tools;
        state.ffprobe = ffprobe;
        if ffmpeg_changed {
            let tools = state.tools.clone();
            for (id, e) in &mut state.entries {
                let (path, size) = (e.item.path.clone(), e.item.size_bytes);
                e.item = build_item(id, &path, size, &e.info, &e.sidecars, &tools);
            }
            let subtitle = state.subtitle.clone();
            if subtitle.is_some_and(|s| track_owner(&state, &s).is_none()) {
                state.subtitle = None;
            }
            let changed = !state.entries.is_empty();
            drop(state);
            if changed {
                self.changed();
            }
        } else {
            drop(state);
        }
        self.deps.base.state.invalidate();
    }

    /// A file of the queue with what probing found.
    pub(crate) fn entry(&self, item_id: &str) -> Option<Entry> {
        self.state.borrow().entries.get(item_id).cloned()
    }

    // ---- inside -------------------------------------------------------------------------------------

    fn command(&self, command: Command) -> Task<Result<()>> {
        let done = |result| -> Task<Result<()>> { Box::pin(ready(result)) };
        match command {
            Command::MediaAdd { paths, play } => {
                let (Some(me), false) = (self.me.upgrade(), paths.is_empty()) else {
                    let error = FarscreenError::new(ErrorCode::Invalid, "No files were given.");
                    return done(Err(error));
                };
                Box::pin(async move { me.add_command(paths, play == Some(true)).await })
            }
            Command::MediaRemove { item_id } => {
                self.remove(&item_id);
                done(Ok(()))
            }
            Command::MediaClear => {
                self.clear();
                done(Ok(()))
            }
            Command::MediaMove { item_id, to_index } => {
                if !self.state.borrow().entries.contains_key(&item_id) {
                    let text = "This file is no longer in the queue.";
                    return done(Err(FarscreenError::new(ErrorCode::Invalid, text)));
                }
                self.move_item(&item_id, to_index);
                done(Ok(()))
            }
            Command::MediaSetRepeat { repeat } => {
                self.set_repeat(repeat);
                done(Ok(()))
            }
            Command::MediaSetShuffle { shuffle } => {
                self.set_shuffle(shuffle);
                done(Ok(()))
            }
            _ => done(Ok(())),
        }
    }

    async fn add_command(&self, paths: Vec<String>, play: bool) -> Result<()> {
        let results = self
            .add_paths(paths.into_iter().map(PathBuf::from).collect())
            .await;
        let (failed, added): (Vec<_>, Vec<_>) =
            results.into_iter().partition(|r| r.error.is_some());
        let first = failed.first().and_then(|f| f.error.clone());
        let Some(added) = added.first() else {
            let first = first.unwrap_or_else(|| "Nothing could be added.".into());
            let text = if failed.len() > 1 {
                format!("None of the {} files could be added. {first}", failed.len())
            } else {
                first
            };
            return Err(FarscreenError::new(ErrorCode::Invalid, text));
        };
        if let Some(first) = first {
            let text = if failed.len() == 1 {
                first
            } else {
                format!("{} files were skipped. {first}", failed.len())
            };
            self.deps.base.notices.add(NoticeLevel::Warning, text, None);
        }
        if play {
            let command = Command::MediaPlay {
                item_id: Some(added.id.clone()),
            };
            let result = self
                .deps
                .base
                .bus
                .execute(command, CommandOrigin::Internal)
                .await;
            if !result.ok {
                let code = result.error_code.unwrap_or(ErrorCode::Internal);
                return Err(FarscreenError::new(code, result.error.unwrap_or_default()));
            }
        }
        Ok(())
    }

    /// Probes and adds files; failures come back as items with `error`.
    async fn add_paths(&self, paths: Vec<PathBuf>) -> Vec<MediaItem> {
        // The saved queue comes first.
        let started = self.state.borrow().restore.is_some();
        if !started && !self.state.borrow().closed {
            self.start_restore();
        }
        self.restored().await;
        let mut list: Vec<String> = Vec::new();
        let mut wanted = Vec::new();
        for path in paths.iter().take(MAX_ADD) {
            list.push(path.to_string_lossy().into_owned());
            wanted.push(path.clone());
        }
        let mut results = self.probe_all(wanted).await;
        for extra in paths.iter().skip(MAX_ADD) {
            list.push(extra.to_string_lossy().into_owned());
            results.push(Err(format!("Only {MAX_ADD} files can be added at once.")));
        }
        if self.state.borrow().closed {
            return list.iter().map(|p| failed_item(p, CLOSING)).collect();
        }
        let mut out = Vec::new();
        let mut added = Vec::new();
        for (path, result) in list.iter().zip(results) {
            let probed = match result {
                Ok(probed) => probed,
                Err(error) => {
                    out.push(failed_item(path, &error));
                    continue;
                }
            };
            if self.state.borrow().entries.len() >= MAX_QUEUE {
                let text = "The queue is full. Remove some files first.";
                out.push(failed_item(path, text));
                continue;
            }
            let item = self.store_entry(probed);
            added.push(item.id.clone());
            out.push(item);
        }
        if !added.is_empty() {
            self.state.borrow_mut().order.add(&added);
            self.changed();
        }
        out
    }

    fn store_entry(&self, p: Probed) -> MediaItem {
        let id = ids::random_id(9);
        let mut state = self.state.borrow_mut();
        let item = build_item(&id, &p.path, p.size, &p.info, &p.sidecars, &state.tools);
        let entry = Entry {
            item: item.clone(),
            info: p.info,
            sidecars: p.sidecars,
            art: p.art,
        };
        state.entries.insert(id, entry);
        item
    }

    /// Probes up to three files at a time; the results keep the order of `paths`.
    async fn probe_all(&self, paths: Vec<PathBuf>) -> Vec<std::result::Result<Probed, String>> {
        stream::iter(paths)
            .map(|path| self.probe(path))
            .buffered(PROBE_CONCURRENCY)
            .collect()
            .await
    }

    async fn probe(&self, path: PathBuf) -> std::result::Result<Probed, String> {
        if self.state.borrow().closed {
            return Err(CLOSING.into());
        }
        let Some(text) = path
            .to_str()
            .map(str::to_owned)
            .filter(|p| !p.is_empty() && !p.contains('\0') && p.encode_utf16().count() <= MAX_PATH)
        else {
            // Commands, the saved queue and ffmpeg's arguments are text.
            if cfg!(target_os = "linux") && path.to_str().is_none() {
                return Err(NOT_UTF8.into());
            }
            return Err("That is not a valid file name.".into());
        };
        let name = file_name(&text).to_owned();
        if !path.is_absolute() {
            return Err(format!("\"{name}\" is not a file on this computer."));
        }
        let headers = {
            let (path, text) = (path.clone(), text.clone());
            blocking(move || Ok(read_headers(&path, &text)))
        };
        let (size, mut probed) = headers.await.map_err(|e| e.message)??;
        let by_ext = by_extension(&extension_of(&text));
        let ffprobe = self.state.borrow().ffprobe.clone();
        if let Some(ffprobe) = ffprobe {
            // An empty file stays refused; a damaged one with a known extension may be rescued.
            let rescue = size > 0
                && by_ext.is_some()
                && matches!(&probed, Err(e) if e.code == ErrorCode::Invalid);
            let wanted = match &probed {
                Ok(info) => info.kind != MediaKind::Image,
                Err(_) => rescue,
            };
            if wanted {
                match (ffprobe(path.clone()).await, &probed, by_ext) {
                    (Some(json), Ok(info), _) => probed = Ok(apply_ffprobe(info, &json)),
                    (Some(json), Err(_), Some(e)) => {
                        let base = ProbeInfo::empty(e.container, e.kind, e.mime);
                        let merged = apply_ffprobe(&base, &json);
                        if merged.video.is_some() || !merged.audio.is_empty() {
                            probed = Ok(merged);
                        }
                    }
                    (None, Ok(_), _) => {
                        tracing::debug!("ffprobe could not read {name}; using the file headers");
                    }
                    _ => {}
                }
            }
        }
        let info = probed.map_err(|e| e.message)?;
        let kind = info.kind;
        let (sidecars, art) = blocking(move || {
            let sidecars = if kind == MediaKind::Video {
                find_sidecars(&path)
            } else {
                Vec::new()
            };
            let art = (kind != MediaKind::Image)
                .then(|| find_art(&path, kind == MediaKind::Audio))
                .flatten();
            Ok((sidecars, art))
        })
        .await
        .map_err(|e| e.message)?;
        Ok(Probed {
            path: text,
            size,
            info,
            sidecars,
            art,
        })
    }

    /// Starts reading the saved queue back, once.
    fn start_restore(&self) {
        let Some(me) = self.me.upgrade() else { return };
        let restore: Restore = async move { me.restore().await }.boxed_local().shared();
        self.state.borrow_mut().restore = Some(restore.clone());
        spawn_logged("restoring the media queue", restore.map(Ok));
    }

    /// Waits for the restore that is under way.
    async fn restored(&self) {
        let restore = self.state.borrow().restore.clone();
        if let Some(restore) = restore {
            restore.await;
        }
    }

    async fn restore(&self) {
        let saved = self.deps.base.store.value(QUEUE_KEY);
        let saved = saved.as_ref().and_then(Value::as_object);
        let paths: Vec<PathBuf> = saved
            .and_then(|s| s.get("paths"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .take(MAX_QUEUE)
            .collect();
        let total = paths.len();
        let results = self.probe_all(paths).await;
        if self.state.borrow().closed {
            self.state.borrow_mut().restore_done = true;
            return;
        }
        let mut ids = Vec::new();
        for probed in results.into_iter().flatten() {
            if self.state.borrow().entries.len() < MAX_QUEUE {
                ids.push(self.store_entry(probed).id);
            }
        }
        {
            let mut state = self.state.borrow_mut();
            state.order.add(&ids);
            match saved.and_then(|s| s.get("repeat")).and_then(Value::as_str) {
                Some("all") => state.order.repeat = RepeatMode::All,
                Some("one") => state.order.repeat = RepeatMode::One,
                _ => {}
            }
            if saved.and_then(|s| s.get("shuffle")) == Some(&Value::Bool(true)) {
                state.order.set_shuffle(true);
            }
            state.restore_done = true;
        }
        if total > 0 {
            let dropped = total - ids.len();
            let note = if dropped > 0 {
                format!(", {dropped} no longer available")
            } else {
                String::new()
            };
            tracing::info!("queue restored: {} files{note}", ids.len());
        }
        self.changed();
    }

    /// Rebuilds the list, saves it and tells the listeners.
    fn changed(&self) {
        let mut state = self.state.borrow_mut();
        let list: Vec<MediaItem> = state
            .order
            .ids
            .iter()
            .filter_map(|id| Some(state.entries.get(id)?.item.clone()))
            .collect();
        state.list = list;
        let save = (state.restore_done && !state.closed).then(|| {
            let paths: Vec<&str> = state.list.iter().map(|i| i.path.as_str()).collect();
            json!({
                "version": 1,
                "paths": paths,
                "repeat": state.order.repeat,
                "shuffle": state.order.shuffle(),
            })
        });
        drop(state);
        if let Some(value) = save {
            self.deps.base.store.set_value(QUEUE_KEY, Some(value));
        }
        self.events.emit(());
    }

    fn move_item(&self, item_id: &str, to: i64) {
        let moved = self.state.borrow_mut().order.move_to(item_id, to);
        if moved {
            self.changed();
        }
    }

    fn playable(state: &State, id: &str) -> bool {
        state
            .entries
            .get(id)
            .is_some_and(|e| e.item.error.is_none())
    }
}

/// The id of the item that owns subtitle track `subtitle_id`, if it is still there.
fn track_owner(state: &State, subtitle_id: &str) -> Option<String> {
    let owner = subtitle_id.split('.').next()?;
    let entry = state.entries.get(owner)?;
    entry
        .item
        .subtitles
        .iter()
        .any(|t| t.id == subtitle_id)
        .then(|| owner.to_owned())
}

fn track(state: &State, subtitle_id: &str) -> Option<SubtitleTrack> {
    let owner = track_owner(state, subtitle_id)?;
    let item = &state.entries.get(&owner)?.item;
    item.subtitles.iter().find(|t| t.id == subtitle_id).cloned()
}

impl MediaLibrary for Library {
    fn queue(&self) -> MediaQueueState {
        let state = self.state.borrow();
        MediaQueueState {
            items: state.list.clone(),
            current_id: state.order.current.clone(),
            repeat: state.order.repeat,
            shuffle: state.order.shuffle(),
            subtitle_id: state.subtitle.clone(),
            playback: PlaybackStatus::IDLE,
        }
    }

    fn tools(&self) -> ToolsInfo {
        self.state.borrow().tools.clone()
    }

    fn add(&self, paths: Vec<PathBuf>) -> Task<Result<Vec<MediaItem>>> {
        let Some(me) = self.me.upgrade() else {
            return Box::pin(ready(Err(FarscreenError::new(
                ErrorCode::Cancelled,
                CLOSING,
            ))));
        };
        Box::pin(async move { Ok(me.add_paths(paths).await) })
    }

    fn remove(&self, item_id: &str) {
        let mut state = self.state.borrow_mut();
        if !state.entries.contains_key(item_id) {
            return;
        }
        let subtitle = state.subtitle.clone();
        if subtitle.is_some_and(|s| track_owner(&state, &s).as_deref() == Some(item_id)) {
            state.subtitle = None;
        }
        state.order.remove(item_id);
        state.entries.remove(item_id);
        drop(state);
        self.changed();
    }

    fn clear(&self) {
        let mut state = self.state.borrow_mut();
        if state.entries.is_empty() && state.order.current.is_none() {
            return;
        }
        state.order.clear();
        state.entries.clear();
        state.subtitle = None;
        drop(state);
        self.changed();
    }

    fn move_to(&self, item_id: &str, index: usize) {
        self.move_item(item_id, i64::try_from(index).unwrap_or(i64::MAX));
    }

    fn get(&self, item_id: &str) -> Option<MediaItem> {
        let state = self.state.borrow();
        state.entries.get(item_id).map(|e| e.item.clone())
    }

    fn set_current(&self, item_id: Option<&str>) {
        let mut state = self.state.borrow_mut();
        let id = item_id
            .filter(|id| state.entries.contains_key(*id))
            .map(str::to_owned);
        if id == state.order.current {
            return;
        }
        let previous = state.subtitle.as_deref().and_then(|s| track(&state, s));
        state.order.set_current(id.clone());
        // Keep the subtitle language the user picked when the next file has it.
        if let (Some(id), Some(subtitle)) = (&id, state.subtitle.clone())
            && track_owner(&state, &subtitle).as_ref() != Some(id)
        {
            let language = previous.and_then(|t| t.language);
            let next = language.and_then(|language| {
                let item = &state.entries.get(id)?.item;
                let same = item
                    .subtitles
                    .iter()
                    .find(|t| t.language.as_ref() == Some(&language));
                same.map(|t| t.id.clone())
            });
            state.subtitle = next;
        }
        drop(state);
        self.events.emit(());
    }

    fn set_repeat(&self, repeat: RepeatMode) {
        let mut state = self.state.borrow_mut();
        if repeat == state.order.repeat {
            return;
        }
        state.order.repeat = repeat;
        drop(state);
        self.changed();
    }

    fn set_shuffle(&self, shuffle: bool) {
        let mut state = self.state.borrow_mut();
        if shuffle == state.order.shuffle() {
            return;
        }
        state.order.set_shuffle(shuffle);
        drop(state);
        self.changed();
    }

    fn set_subtitle(&self, subtitle_id: Option<&str>) {
        let mut state = self.state.borrow_mut();
        let id = match subtitle_id {
            None => None,
            Some(s) if track_owner(&state, s).is_some() => Some(s.to_owned()),
            Some(_) => state.subtitle.clone(),
        };
        if id == state.subtitle {
            return;
        }
        state.subtitle = id;
        drop(state);
        self.events.emit(());
    }

    fn next_item(&self, manual: bool) -> Option<MediaItem> {
        let state = self.state.borrow();
        let id = state.order.next(manual, |id| Self::playable(&state, id))?;
        state.entries.get(&id).map(|e| e.item.clone())
    }

    fn previous_item(&self) -> Option<MediaItem> {
        let state = self.state.borrow();
        let id = state.order.previous(|id| Self::playable(&state, id))?;
        state.entries.get(&id).map(|e| e.item.clone())
    }

    /// Decides how the file reaches the receiver (package 15, `prepare.rs`).
    fn prepare(
        &self,
        item: &MediaItem,
        receiver: &Receiver,
        driver: Rc<dyn ReceiverDriver>,
        start_sec: f64,
    ) -> Task<Result<PreparedMedia>> {
        let state = self.state.borrow();
        if state.closed {
            let reason = CLOSING.to_owned();
            return Box::pin(ready(Ok(PreparedMedia::Unsupported { reason })));
        }
        let ask = crate::prepare::Ask {
            http: self.deps.http.clone(),
            store: self.deps.base.store.clone(),
            decode_probe: self.deps.decode_probe.clone(),
            entry: self.entry(&item.id),
            subtitle: state.subtitle.clone(),
            tools: state.tools.clone(),
        };
        drop(state);
        let delivery = self.delivery.clone();
        let (item, receiver) = (item.clone(), receiver.clone());
        Box::pin(crate::prepare::prepare(
            delivery, ask, item, receiver, driver, start_sec,
        ))
    }

    /// Looks for ffmpeg (package 15, `prepare.rs`), then reads the saved queue back once.
    fn refresh_tools(&self) -> Task<ToolsInfo> {
        let tools = self.state.borrow().tools.clone();
        let me = self.me.clone();
        let apply = Rc::new(move |tools: ToolsInfo, ffprobe: Option<Ffprobe>| {
            if let Some(me) = me.upgrade() {
                me.set_tools(tools, ffprobe);
            }
        });
        let me = self.me.clone();
        let after = Rc::new(move || {
            let Some(me) = me.upgrade() else { return };
            let state = me.state.borrow();
            let start = state.restore.is_none() && !state.closed;
            drop(state);
            if start {
                me.start_restore();
            }
        });
        self.delivery.refresh(tools, apply, after)
    }

    fn events(&self) -> &Events<()> {
        &self.events
    }
}

// ---- helpers ----------------------------------------------------------------------------------------

/// The size of a file and what its headers say.
type Headers = (u64, std::result::Result<ProbeInfo, FarscreenError>);

/// Size and header probe of a file. The outer error is final; the inner one may still be rescued
/// by ffprobe.
fn read_headers(path: &Path, text: &str) -> std::result::Result<Headers, String> {
    let name = file_name(text);
    let meta = std::fs::metadata(path).map_err(|_| format!("\"{name}\" could not be found."))?;
    if meta.is_dir() {
        return Err(format!(
            "\"{name}\" is a folder. Add the files inside it instead."
        ));
    }
    if !meta.is_file() {
        return Err(format!("\"{name}\" is not a regular file."));
    }
    let src = FileSource::open(path)
        .map_err(|_| format!("\"{name}\" could not be opened. It may be in use or protected."))?;
    Ok((meta.len(), probe_headers(&src, text)))
}

/// An item for a file that could not be added.
fn failed_item(path: &str, error: &str) -> MediaItem {
    let name = match file_name(path) {
        "" => "file",
        name => name,
    };
    let by_ext = by_extension(&extension_of(path));
    MediaItem {
        id: ids::random_id(9),
        path: path.to_owned(),
        name: name.to_owned(),
        title: name.to_owned(),
        kind: by_ext.map_or(MediaKind::Video, |e| e.kind),
        size_bytes: 0,
        mime: by_ext
            .map_or("application/octet-stream", |e| e.mime)
            .to_owned(),
        duration_sec: None,
        width: None,
        height: None,
        video_codec: None,
        audio_codec: None,
        audio_channels: None,
        audio_tracks: None,
        subtitles: Vec::new(),
        error: Some(error.to_owned()),
    }
}

fn embedded_label(s: &SubtitleStream, i: usize) -> String {
    let mut label = s
        .title
        .clone()
        .or_else(|| language_name(s.language.as_deref()).map(str::to_owned))
        .unwrap_or_else(|| format!("Track {}", i + 1));
    if s.forced && !label.to_lowercase().contains("forced") {
        label.push_str(" (forced)");
    }
    label
}

/// The public view of a probed file. Embedded subtitles are listed only with ffmpeg, which
/// extracts them.
fn build_item(
    id: &str,
    path: &str,
    size: u64,
    info: &ProbeInfo,
    sidecars: &[Sidecar],
    tools: &ToolsInfo,
) -> MediaItem {
    let video = info.kind == MediaKind::Video;
    let mut subtitles: Vec<SubtitleTrack> = Vec::new();
    if video {
        for (i, s) in sidecars.iter().enumerate() {
            subtitles.push(SubtitleTrack {
                id: format!("{id}.s{i}"),
                label: s.label.clone(),
                language: s.language.clone(),
                origin: SubtitleOrigin::Sidecar,
            });
        }
        if tools.ffmpeg_path.is_some() {
            for (i, s) in info.text_subtitles().into_iter().enumerate() {
                subtitles.push(SubtitleTrack {
                    id: format!("{id}.e{i}"),
                    label: embedded_label(s, i),
                    language: s.language.clone(),
                    origin: SubtitleOrigin::Embedded,
                });
            }
        }
        unique_labels(&mut subtitles);
    }
    let size_of = info
        .video
        .as_ref()
        .and_then(|v| Some((v.width?, v.height?)));
    let audio = info.audio.first();
    let tracks = info
        .audio
        .iter()
        .take(32)
        .zip(0u32..)
        .map(|(a, index)| AudioTrackInfo {
            index,
            codec: a.codec.clone().unwrap_or_else(|| "unknown".into()),
            channels: a.channels.unwrap_or(0),
            language: a.language.clone(),
            title: a.title.clone(),
        });
    MediaItem {
        id: id.to_owned(),
        path: path.to_owned(),
        name: file_name(path).to_owned(),
        title: display_title(info, path),
        kind: info.kind,
        size_bytes: size,
        mime: info.mime.clone(),
        duration_sec: info.duration_sec.map(|d| (d * 1000.0).round() / 1000.0),
        width: size_of.map(|s| s.0),
        height: size_of.map(|s| s.1),
        video_codec: info
            .video
            .as_ref()
            .and_then(|v| v.codec.clone())
            .filter(|_| video),
        audio_codec: audio.and_then(|a| a.codec.clone()),
        audio_channels: audio.and_then(|a| a.channels),
        audio_tracks: (!info.audio.is_empty()).then(|| tracks.collect()),
        subtitles,
        error: None,
    }
}

/// cover.jpg or folder.jpg for music, `<name>.jpg` next to any file.
fn find_art(path: &Path, music: bool) -> Option<PathBuf> {
    let dir = path.parent()?;
    let base = path.file_stem()?.to_string_lossy().to_lowercase();
    let is_picture = |n: &str| {
        let ext = extension_of(n);
        ext == "jpg" || ext == "jpeg" || ext == "png"
    };
    let pictures: Vec<String> = std::fs::read_dir(dir)
        .ok()?
        .take(20_000)
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| is_picture(n))
        .collect();
    let stem = |n: &str| {
        Path::new(n)
            .file_stem()
            .map(|s| s.to_string_lossy().to_lowercase())
            .unwrap_or_default()
    };
    let pick = pictures.iter().find(|n| stem(n) == base).or_else(|| {
        let named = |a: &&str| pictures.iter().find(|n| stem(n) == *a);
        music.then(|| ART_NAMES.iter().find_map(named)).flatten()
    })?;
    let full = dir.join(pick);
    let meta = std::fs::metadata(&full).ok()?;
    (meta.is_file() && meta.len() > 0 && meta.len() <= MAX_ART_BYTES).then_some(full)
}

#[cfg(test)]
mod tests;
