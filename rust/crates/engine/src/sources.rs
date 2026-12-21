//! Screens and windows that can be sent, with thumbnails ([`SourcesService`]).

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use farscreen_core::{
    BaseDeps, Events, Lease, SourcesService, StateHub, Task, blocking, spawn_scoped,
};
use farscreen_model::{CaptureSource, CaptureSourceKind, CommandType};
use farscreen_video::sources::SourceInfo;
use futures_util::FutureExt;
use futures_util::future::Shared;
use tokio::time::Instant;

use crate::thumbs::{Grab, Thumbnailer};

/// Lists what can be captured. Blocks for a few milliseconds.
pub type List = Arc<dyn Fn() -> Vec<SourceInfo> + Send + Sync>;

/// Rest between two passes while somebody watches.
const WATCH_EVERY: Duration = Duration::from_secs(4);

/// The last thumbnail of a source and its version.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Thumb {
    pub jpeg: Bytes,
    pub version: u64,
}

/// The list as people see it, from what video found and the thumbnails of this pass. Updates
/// `kept` in place: a version moves only when the picture changed, and a source that gave no
/// picture this time keeps its last one. Sources that are gone lose theirs.
pub(crate) fn build(
    found: &[SourceInfo],
    grabbed: &HashMap<String, Option<Bytes>>,
    kept: &mut HashMap<String, Thumb>,
) -> Vec<CaptureSource> {
    let mut seen = HashSet::new();
    let mut list = Vec::new();
    for source in found {
        if !seen.insert(source.id.as_str()) {
            continue;
        }
        let jpeg = grabbed.get(&source.id).cloned().flatten();
        let thumb_version = keep_thumbnail(kept, &source.id, jpeg);
        let display = source.display.as_ref();
        list.push(CaptureSource {
            kind: match display {
                Some(_) => CaptureSourceKind::Display,
                None => CaptureSourceKind::Window,
            },
            source_id: source.id.clone(),
            name: source.name.clone(),
            display_id: display.map(|d| d.id.clone()),
            width: display.map(|d| d.width),
            height: display.map(|d| d.height),
            primary: display.map(|d| d.primary),
            r#virtual: display.and_then(|d| d.is_virtual.then_some(true)),
            thumb_version,
        });
    }
    kept.retain(|id, _| seen.contains(id.as_str()));
    list
}

fn keep_thumbnail(kept: &mut HashMap<String, Thumb>, id: &str, jpeg: Option<Bytes>) -> u64 {
    let old = kept.get(id);
    // Protected content and some full-screen programs give no picture: keep the last one.
    let Some(jpeg) = jpeg.filter(|jpeg| !jpeg.is_empty()) else {
        return old.map_or(0, |old| old.version);
    };
    if let Some(old) = old.filter(|old| old.jpeg == jpeg) {
        return old.version;
    }
    let version = old.map_or(0, |old| old.version) + 1;
    kept.insert(id.to_owned(), Thumb { jpeg, version });
    version
}

/// [`SourcesService`] with video's enumeration and thumbnails of its own.
pub struct Sources {
    inner: Rc<Inner>,
}

struct Inner {
    list_sources: List,
    thumbs: Rc<Thumbnailer>,
    list: RefCell<Vec<CaptureSource>>,
    kept: RefCell<HashMap<String, Thumb>>,
    running: RefCell<Option<Shared<Task<Vec<CaptureSource>>>>>,
    watching: RefCell<Option<Lease>>,
    events: Events<()>,
    state: Option<Weak<StateHub>>,
}

impl Sources {
    /// Registers `sources.refresh` and keeps the slice `sources` of the state.
    pub fn new(base: &BaseDeps) -> Rc<Self> {
        let list: List = Arc::new(farscreen_video::sources::sources);
        let grab: Grab = Arc::new(crate::thumbs::grab);
        let sources = Self::with(Some(&base.state), list, grab);
        let weak = Rc::downgrade(&sources.inner);
        base.bus
            .register(&[CommandType::SourcesRefresh], move |_, _| {
                let inner = weak.upgrade();
                Box::pin(async move {
                    if let Some(inner) = inner {
                        Inner::refresh(&inner).await;
                    }
                    Ok(())
                })
            });
        let weak = Rc::downgrade(&sources.inner);
        base.state.provide("sources", move |state| {
            if let Some(inner) = weak.upgrade() {
                state.sources = inner.list.borrow().clone();
            }
        });
        sources
    }

    /// With other ways to list and to take thumbnails. For tests.
    pub(crate) fn with(state: Option<&Rc<StateHub>>, list: List, grab: Grab) -> Rc<Self> {
        Rc::new(Self {
            inner: Rc::new(Inner {
                list_sources: list,
                thumbs: Rc::new(Thumbnailer::new(grab)),
                list: RefCell::default(),
                kept: RefCell::default(),
                running: RefCell::default(),
                watching: RefCell::default(),
                events: Events::new(),
                state: state.map(Rc::downgrade),
            }),
        })
    }

    /// Threads lost in windows that hung. For tests.
    #[cfg(test)]
    pub(crate) fn lost_threads(&self) -> i32 {
        self.inner.thumbs.lost()
    }
}

impl Inner {
    /// One pass, shared by everybody who asks meanwhile.
    fn refresh(this: &Rc<Self>) -> Task<Vec<CaptureSource>> {
        let running = this.running.borrow().clone();
        let shared = running.unwrap_or_else(|| {
            let weak = Rc::downgrade(this);
            let pass: Task<Vec<CaptureSource>> = Box::pin(async move {
                let list = Self::pass(&weak).await;
                if let Some(inner) = weak.upgrade() {
                    inner.running.borrow_mut().take();
                }
                list
            });
            let shared = pass.shared();
            *this.running.borrow_mut() = Some(shared.clone());
            shared
        });
        Box::pin(shared)
    }

    async fn pass(owner: &Weak<Self>) -> Vec<CaptureSource> {
        let Some((list, thumbs)) = owner
            .upgrade()
            .map(|inner| (inner.list_sources.clone(), inner.thumbs.clone()))
        else {
            return Vec::new();
        };
        let found = match blocking(move || Ok(list())).await {
            Ok(found) => found,
            Err(err) => {
                tracing::warn!("screens and windows could not be listed: {}", err.message);
                return owner
                    .upgrade()
                    .map_or_else(Vec::new, |inner| inner.list.borrow().clone());
            }
        };
        let ids: HashSet<&str> = found.iter().map(|s| s.id.as_str()).collect();
        thumbs.keep_only(&ids);
        let mut grabbed = HashMap::new();
        for source in &found {
            if grabbed.contains_key(&source.id) {
                continue;
            }
            let jpeg = thumbs.take(source).await;
            grabbed.insert(source.id.clone(), jpeg);
        }
        let Some(this) = owner.upgrade() else {
            return Vec::new();
        };
        let next = build(&found, &grabbed, &mut this.kept.borrow_mut());
        let changed = *this.list.borrow() != next;
        if changed {
            *this.list.borrow_mut() = next.clone();
            if let Some(state) = this.state.as_ref().and_then(Weak::upgrade) {
                state.invalidate();
            }
            this.events.emit(());
        }
        next
    }
}

impl SourcesService for Sources {
    fn list(&self) -> Vec<CaptureSource> {
        self.inner.list.borrow().clone()
    }

    fn refresh(&self) -> Task<Vec<CaptureSource>> {
        Inner::refresh(&self.inner)
    }

    fn thumbnail(&self, source_id: &str) -> Option<Bytes> {
        self.inner
            .kept
            .borrow()
            .get(source_id)
            .map(|t| t.jpeg.clone())
    }

    fn set_watching(&self, watching: bool) {
        if !watching {
            self.inner.watching.borrow_mut().take();
            return;
        }
        if self.inner.watching.borrow().is_some() {
            return;
        }
        let weak = Rc::downgrade(&self.inner);
        let lease = spawn_scoped("watching sources", async move {
            loop {
                let began = Instant::now();
                let Some(inner) = weak.upgrade() else { break };
                let pass = Inner::refresh(&inner);
                drop(inner);
                pass.await;
                // Where listing takes long, rest twice as long as it took.
                let rest = WATCH_EVERY.max(began.elapsed() * 2);
                tokio::time::sleep(rest).await;
            }
            Ok(())
        });
        *self.inner.watching.borrow_mut() = Some(lease);
    }

    fn events(&self) -> &Events<()> {
        &self.inner.events
    }
}
