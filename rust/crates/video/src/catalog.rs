//! The H.264 encoders of this computer, remembered for the life of the process.
//!
//! Listing encoders makes Windows wake every graphics card. On a laptop whose second card sleeps
//! that takes 1.4 seconds, again after every few idle seconds. On Linux every encoder of a graphics
//! card has to encode a test picture for it. So the list is made once, and encoders are opened from
//! what was noted about them, which costs nothing to keep.
//!
//! After a failure, standby or a driver update the list is made again, once for all pipelines that
//! ask at about the same time. Nobody waits under a lock while the encoders are listed, except for
//! a fresh list.

use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;

use crate::clock::Timestamp;
use crate::device::{Adapter, AdapterId};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
use self::linux::{Entry, entries_of};
#[cfg(target_os = "linux")]
pub(crate) use self::linux::{Kind, busy, factory_of, gone, kind_of};
#[cfg(windows)]
use self::windows::{Entry, entries_of};
#[cfg(windows)]
pub(crate) use self::windows::{activation, gone};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncoderInfo {
    pub name: String,
    /// The graphics card it runs on; None for a software encoder.
    pub adapter: Option<AdapterId>,
}

impl EncoderInfo {
    pub fn is_hardware(&self) -> bool {
        self.adapter.is_some()
    }
}

struct Catalog {
    adapters: Vec<AdapterId>,
    entries: Vec<Entry>,
    /// When the listing began.
    made: Timestamp,
}

/// A list that began this short a time before somebody asked for a new one counts as new.
const SHARED: Duration = Duration::from_secs(1);
/// How long to wait for somebody else's listing before making one of our own. Windows lists in
/// up to 1.4 s, so this is a driver that hangs.
const PATIENCE: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Known {
    catalog: Option<Arc<Catalog>>,
    /// Somebody asked for a list made after this moment.
    wanted: Option<Timestamp>,
}

/// Held for a short look only.
static KNOWN: Mutex<Known> = Mutex::new(Known {
    catalog: None,
    wanted: None,
});
/// Held while a list is made, so that others wait for it and use it.
static LISTING: Mutex<()> = Mutex::new(());

impl Known {
    fn usable(&self, ids: &[AdapterId]) -> Option<Arc<Catalog>> {
        let catalog = self.catalog.as_ref()?;
        let fresh = self
            .wanted
            .is_none_or(|wanted| catalog.made + SHARED >= wanted);
        (fresh && catalog.adapters == ids).then(|| Arc::clone(catalog))
    }
}

fn catalog(ids: Vec<AdapterId>) -> Arc<Catalog> {
    if let Some(catalog) = KNOWN.lock().usable(&ids) {
        return catalog;
    }
    let listing = LISTING.try_lock_for(PATIENCE);
    if listing.is_none() {
        tracing::warn!("listing the encoders takes too long, listing them again");
    }
    // Somebody else may have made it meanwhile.
    if let Some(catalog) = KNOWN.lock().usable(&ids) {
        return catalog;
    }
    let made = Timestamp::now();
    let entries = ids.iter().copied().map(Some).chain([None]);
    let entries: Vec<Entry> = entries.flat_map(entries_of).collect();
    let catalog = Arc::new(Catalog {
        adapters: ids,
        entries,
        made,
    });
    #[cfg(target_os = "linux")]
    if busy().is_some() {
        // Not worth keeping: those that are late can be back at any moment.
        return catalog;
    }
    let mut known = KNOWN.lock();
    if known.catalog.as_ref().is_none_or(|old| old.made <= made) {
        known.catalog = Some(Arc::clone(&catalog));
    }
    drop(known);
    drop(listing);
    catalog
}

/// Every encoder in the order they should be tried: on the adapter that shows the source, on the
/// others, in software. Needs a
/// [`Runtime`](crate::media::Runtime).
pub(crate) fn encoders(adapters: &[Adapter], home: Option<AdapterId>) -> Vec<EncoderInfo> {
    let ids: Vec<AdapterId> = adapters.iter().map(|adapter| adapter.id).collect();
    let catalog = catalog(ids);
    let mut infos: Vec<EncoderInfo> = (catalog.entries.iter())
        .map(|entry| entry.info.clone())
        .collect();
    // Stable, so the adapters keep their order otherwise.
    infos.sort_by_key(|info| match info.adapter {
        Some(id) if Some(id) == home => 0,
        Some(_) => 1,
        None => 2,
    });
    // Intel's driver registers the same encoder twice.
    infos.dedup();
    infos
}

/// Makes the next caller look again, unless somebody did just now. For failures: a driver update
/// or a docked graphics card changes what is there.
pub(crate) fn forget() {
    KNOWN.lock().wanted = Some(Timestamp::now());
}
