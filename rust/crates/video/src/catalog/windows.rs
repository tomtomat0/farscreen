//! The encoders that Media Foundation knows. They are opened from copies of their registration.

use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFAttributes, MFMediaType_Video, MFT_CATEGORY_VIDEO_ENCODER,
    MFT_ENUM_ADAPTER_LUID, MFT_ENUM_FLAG, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER,
    MFT_ENUM_FLAG_SYNCMFT, MFT_FRIENDLY_NAME_Attribute, MFT_REGISTER_TYPE_INFO, MFVideoFormat_H264,
    MFVideoFormat_NV12,
};
use windows::Win32::System::Com::CoTaskMemFree;

use super::{EncoderInfo, KNOWN};
use crate::d3d::AdapterId;
use crate::error::{Context, Result, VideoError};
use crate::mf::{attribute_string, create_attributes};
use crate::mfapi::{MFCreateTransformActivate, MFTEnum2};

pub(super) struct Entry {
    pub info: EncoderInfo,
    /// Everything Windows noted about the encoder. An activation object itself works only once:
    /// used again, it hands out its old, shut down encoder.
    registration: IMFAttributes,
}

// Attribute stores may be used from every thread.
unsafe impl Send for Entry {}
unsafe impl Sync for Entry {}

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

/// The error for an encoder that is not in the list any more.
pub(crate) fn gone(name: &str) -> VideoError {
    VideoError::NoEncoder(format!("{name} is gone"))
}

pub(super) fn entries_of(adapter: Option<AdapterId>) -> Vec<Entry> {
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
