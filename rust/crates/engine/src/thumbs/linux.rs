//! Thumbnails that video reads from the X server. The desktop's portal gives none: a picture of what
//! it shares would need its dialog.

use std::collections::HashSet;
use std::sync::LazyLock;

use bytes::Bytes;
use farscreen_video::sources::{SourceInfo, needs_repaint};
use farscreen_video::{CaptureTarget, VideoEngine};
use parking_lot::Mutex;

/// Asks video for the thumbnails, apart from the engine that sends pictures, so that a thread that
/// hangs here holds up nothing else.
#[derive(Default)]
struct Grabber {
    video: VideoEngine,
    /// Ids of covered windows that were made to draw themselves once.
    repainted: Mutex<HashSet<String>>,
}

static GRABBER: LazyLock<Grabber> = LazyLock::new(Grabber::default);

/// Forgets windows that are gone: the X server gives their numbers to new ones.
pub(super) fn keep_only(ids: &HashSet<&str>) {
    let mut repainted = GRABBER.repainted.lock();
    repainted.retain(|id| ids.contains(id.as_str()));
}

/// The real grabber.
pub fn grab(source: &SourceInfo) -> Option<Bytes> {
    let target = source.target;
    if let CaptureTarget::Portal(_) | CaptureTarget::Shared(_) = target {
        return None;
    }
    // Without a compositor a covered window has to draw itself for its picture, which can be seen
    // and costs its program time. Once is enough: after that it keeps the thumbnail it has.
    if needs_repaint(target) && !GRABBER.repainted.lock().insert(source.id.clone()) {
        return None;
    }
    match GRABBER.video.thumbnail(target) {
        Ok(jpeg) => jpeg,
        Err(err) => {
            tracing::debug!(%err, "no thumbnail");
            None
        }
    }
}
