//! The H.264 encoders of this computer, remembered for the life of the process.
//!
//! Listing encoders makes Windows wake every graphics card. On a laptop whose second card sleeps
//! that takes 1.4 seconds, again after every few idle seconds. So the list is made once, and
//! encoders are opened from copies of their registration, which costs nothing to keep.
//!
//! After a failure, standby or a driver update the list is made again, once for all pipelines that
//! ask at about the same time. Nobody waits under a lock while Windows lists the encoders, except
//! for a fresh list.

use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFAttributes, MFMediaType_Video, MFT_CATEGORY_VIDEO_ENCODER,
    MFT_ENUM_ADAPTER_LUID, MFT_ENUM_FLAG, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER,
    MFT_ENUM_FLAG_SYNCMFT, MFT_FRIENDLY_NAME_Attribute, MFT_REGISTER_TYPE_INFO, MFVideoFormat_H264,
    MFVideoFormat_NV12,
};
use windows::Win32::System::Com::CoTaskMemFree;

use crate::clock::Timestamp;
use crate::d3d::{Adapter, AdapterId};
use crate::error::{Context, Result, VideoError};
use crate::mf::{attribute_string, create_attributes};
use crate::mfapi::{MFCreateTransformActivate, MFTEnum2};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncoderInfo {
    pub name: String,
    /// The graphics card it runs on; None for the software encoder.
    pub adapter: Option<AdapterId>,
}

impl EncoderInfo {
    pub fn is_hardware(&self) -> bool {
        self.adapter.is_some()
    }
}

struct Entry {
    info: EncoderInfo,
    /// Everything Windows noted about the encoder. An activation object itself works only once:
    /// used again, it hands out its old, shut down encoder.
    registration: IMFAttributes,
}

// Attribute stores may be used from every thread.
unsafe impl Send for Entry {}
unsafe impl Sync for Entry {}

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
    let mut known = KNOWN.lock();
    if known.catalog.as_ref().is_none_or(|old| old.made <= made) {
        known.catalog = Some(Arc::clone(&catalog));
    }
    drop(known);
    drop(listing);
    catalog
}

/// Every encoder in the order they should be tried: on the adapter that shows the source, on the
/// others, in software. Needs Media Foundation.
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

/// A fresh activation object.
pub(crate) fn activation(info: &EncoderInfo) -> Result<IMFActivate> {
    const WHAT: &str = "look up the encoder";
    let copy = |registration: &IMFAttributes| -> windows::core::Result<IMFActivate> {
        unsafe {
            let activate = MFCreateTransformActivate()?;
            registration.CopyAllItems(&activate)?;
            Ok(activate)
        }
    };
    let find = |entries: &[Entry]| {
        let entry = entries.iter().find(|entry| entry.info == *info)?;
        Some(copy(&entry.registration).context(WHAT))
    };
    // An older list will do: a registration that does not work any more fails like the encoder.
    let catalog = KNOWN.lock().catalog.clone();
    if let Some(catalog) = catalog
        && let Some(activate) = find(&catalog.entries)
    {
        return activate;
    }
    find(&entries_of(info.adapter))
        .ok_or_else(|| VideoError::NoEncoder(format!("{} is gone", info.name)))?
}

fn entries_of(adapter: Option<AdapterId>) -> Vec<Entry> {
    enumerate(adapter).unwrap_or_else(|err| {
        tracing::warn!(%err, ?adapter, "no encoders from this graphics card");
        Vec::new()
    })
}

/// Hardware encoders of `adapter`, or the software encoder for None.
fn enumerate(adapter: Option<AdapterId>) -> Result<Vec<Entry>> {
    const WHAT: &str = "list the video encoders";
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_H264,
    };
    let attributes = create_attributes().context(WHAT)?;
    let kind = match adapter {
        Some(id) => {
            unsafe { attributes.SetBlob(&MFT_ENUM_ADAPTER_LUID, &id.bytes()) }.context(WHAT)?;
            MFT_ENUM_FLAG_HARDWARE
        }
        None => MFT_ENUM_FLAG_SYNCMFT,
    };
    let (mut list, mut count) = (std::ptr::null_mut(), 0);
    unsafe {
        MFTEnum2(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG(kind.0 | MFT_ENUM_FLAG_SORTANDFILTER.0),
            &input,
            &output,
            &attributes,
            &mut list,
            &mut count,
        )
    }
    .context(WHAT)?;
    let mut found = Vec::new();
    for index in 0..count as usize {
        // Takes over the reference that the list held.
        let Some(activate) = (unsafe { list.add(index).read() }) else {
            continue;
        };
        let name = attribute_string(&activate, &MFT_FRIENDLY_NAME_Attribute)
            .unwrap_or_else(|| "unnamed encoder".into());
        let copied = create_attributes().and_then(|registration| {
            unsafe { activate.CopyAllItems(&registration) }.map(|()| registration)
        });
        match copied {
            Ok(registration) => found.push(Entry {
                info: EncoderInfo { name, adapter },
                registration,
            }),
            Err(err) => tracing::warn!(%err, name, "cannot remember this encoder"),
        }
    }
    unsafe { CoTaskMemFree(Some(list.cast())) };
    Ok(found)
}
