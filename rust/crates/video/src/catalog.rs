//! The H.264 encoders of this computer, remembered for the life of the process.
//!
//! Listing encoders makes Windows wake every graphics card. On a laptop whose second card sleeps
//! that takes 1.4 seconds, again after every few idle seconds. So the list is made once, and
//! encoders are opened from copies of their registration, which costs nothing to keep.

use parking_lot::Mutex;
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFAttributes, MFCreateTransformActivate, MFMediaType_Video,
    MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_ADAPTER_LUID, MFT_ENUM_FLAG, MFT_ENUM_FLAG_HARDWARE,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_FRIENDLY_NAME_Attribute,
    MFT_REGISTER_TYPE_INFO, MFTEnum2, MFVideoFormat_H264, MFVideoFormat_NV12,
};
use windows::Win32::System::Com::CoTaskMemFree;

use crate::d3d::{Adapter, AdapterId};
use crate::error::{Context, Result, VideoError};
use crate::mf::{attribute_string, create_attributes};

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

struct Catalog {
    adapters: Vec<AdapterId>,
    entries: Vec<Entry>,
}

static CATALOG: Mutex<Option<Catalog>> = Mutex::new(None);

/// Every encoder in the order they should be tried: on the adapter that shows the source, on the
/// others, in software. Needs Media Foundation.
pub(crate) fn encoders(adapters: &[Adapter], home: Option<AdapterId>) -> Vec<EncoderInfo> {
    let ids: Vec<AdapterId> = adapters.iter().map(|adapter| adapter.id).collect();
    let mut catalog = CATALOG.lock();
    if catalog.as_ref().is_none_or(|known| known.adapters != ids) {
        let entries = ids.iter().copied().map(Some).chain([None]);
        let entries: Vec<Entry> = entries.flat_map(entries_of).collect();
        *catalog = Some(Catalog {
            adapters: ids,
            entries,
        });
    }
    let mut infos: Vec<EncoderInfo> = catalog
        .iter()
        .flat_map(|known| known.entries.iter().map(|entry| entry.info.clone()))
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

/// Makes the next caller look again. For failures: a driver update or a docked graphics card
/// changes what is there.
pub(crate) fn forget() {
    *CATALOG.lock() = None;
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
    if let Some(catalog) = &*CATALOG.lock()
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
            Some(&input),
            Some(&output),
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
