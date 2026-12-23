//! Small Media Foundation helpers.

use std::sync::OnceLock;

use windows::Win32::Media::MediaFoundation::{
    IMFAttributes, IMFDXGIDeviceManager, IMFMediaType, MF_E_ATTRIBUTENOTFOUND,
    MF_MT_ALL_SAMPLES_INDEPENDENT, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
    MF_MT_MAJOR_TYPE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_MT_TRANSFER_FUNCTION,
    MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_VIDEO_PRIMARIES, MF_MT_YUV_MATRIX, MF_VERSION,
    MFMediaType_Video, MFNominalRange_16_235, MFSTARTUP_LITE, MFVideoFormat_NV12,
    MFVideoInterlace_Progressive, MFVideoPrimaries_BT709, MFVideoTransFunc_709,
    MFVideoTransferMatrix_BT709,
};
use windows::Win32::System::Com::CoIncrementMTAUsage;
use windows::core::{GUID, PWSTR};

use crate::d3d::Device;
use crate::error::{Context, Result, VideoError};
use crate::geometry::Size;
use crate::mfapi::{
    self, MFCreateAttributes, MFCreateDXGIDeviceManager, MFCreateMediaType, MFShutdown, MFStartup,
};

/// COM stays up until the process ends. Entering and leaving it per thread crashes: the windows
/// crate keeps pointers to WinRT factories in statics, and when the last thread leaves, Windows
/// unloads the libraries they point into.
pub(crate) fn start_com() -> Result<()> {
    static COM: OnceLock<windows::core::Result<()>> = OnceLock::new();
    COM.get_or_init(|| unsafe { CoIncrementMTAUsage() }.map(|_cookie| ()))
        .clone()
        .context("start COM")
}

/// Media Foundation, as long as one of these exists. Windows counts them, so its memory goes away
/// with the last pipeline.
pub(crate) struct Runtime(());

impl Runtime {
    pub fn enter() -> Result<Self> {
        start_com()?;
        // `NoEncoder`, as to the user it is one: the encoders are part of Media Foundation.
        mfapi::platform_available().map_err(missing)?;
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) }.context("start Media Foundation")?;
        Ok(Self(()))
    }
}

/// For Windows N without the Media Feature Pack.
fn missing(error: windows::core::Error) -> VideoError {
    VideoError::NoEncoder(format!(
        "Media Foundation is missing, Windows N needs the Media Feature Pack: {error}"
    ))
}

impl Drop for Runtime {
    fn drop(&mut self) {
        let _ = unsafe { MFShutdown() };
    }
}

pub(crate) fn create_attributes() -> windows::core::Result<IMFAttributes> {
    let mut attributes = None;
    unsafe { MFCreateAttributes(&mut attributes, 4) }?;
    attributes.ok_or_else(|| windows::Win32::Foundation::E_POINTER.into())
}

/// Media Foundation's handle to our graphics device.
pub(crate) type DeviceManager = IMFDXGIDeviceManager;

/// Lets Media Foundation objects use our graphics device.
pub(crate) fn device_manager(device: &Device) -> Result<DeviceManager> {
    let (mut token, mut manager) = (0, None);
    unsafe { MFCreateDXGIDeviceManager(&mut token, &mut manager) }
        .context("share the graphics device with the encoder")?;
    let manager: IMFDXGIDeviceManager =
        manager.context("share the graphics device with the encoder")?;
    unsafe { manager.ResetDevice(&device.d3d, token) }
        .context("share the graphics device with the encoder")?;
    Ok(manager)
}

/// Uncompressed video as the encoder receives it.
pub(crate) fn nv12_type(size: Size, fps: u32) -> windows::core::Result<IMFMediaType> {
    let media_type = video_type(&MFVideoFormat_NV12, size, fps)?;
    unsafe { media_type.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1) }?;
    Ok(media_type)
}

/// Progressive, square pixels, BT.709 limited range.
pub(crate) fn video_type(
    format: &GUID,
    size: Size,
    fps: u32,
) -> windows::core::Result<IMFMediaType> {
    let pair = |high: u32, low: u32| u64::from(high) << 32 | u64::from(low);
    unsafe {
        let media_type = MFCreateMediaType()?;
        media_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        media_type.SetGUID(&MF_MT_SUBTYPE, format)?;
        media_type.SetUINT64(&MF_MT_FRAME_SIZE, pair(size.width, size.height))?;
        media_type.SetUINT64(&MF_MT_FRAME_RATE, pair(fps.max(1), 1))?;
        media_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pair(1, 1))?;
        for (key, value) in [
            (MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0),
            (MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0),
            (MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0),
            (MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0),
            (MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0),
        ] {
            media_type.SetUINT32(&key, value as u32)?;
        }
        Ok(media_type)
    }
}

pub(crate) fn attribute_string(attributes: &IMFAttributes, key: &GUID) -> Option<String> {
    let (mut text, mut length) = (PWSTR::null(), 0);
    unsafe {
        attributes
            .GetAllocatedString(key, &mut text, &mut length)
            .ok()?;
        let value = text.to_string().ok();
        windows::Win32::System::Com::CoTaskMemFree(Some(text.0.cast_const().cast()));
        value
    }
}

pub(crate) fn attribute_u32(attributes: &IMFAttributes, key: &GUID) -> u32 {
    match unsafe { attributes.GetUINT32(key) } {
        Ok(value) => value,
        Err(err) => {
            debug_assert!(err.code() == MF_E_ATTRIBUTENOTFOUND, "{err}");
            0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::ERROR_MOD_NOT_FOUND;

    #[test]
    fn windows_n_without_media_features_has_no_encoder_and_says_why() {
        let error = missing(ERROR_MOD_NOT_FOUND.into());
        assert!(matches!(error, VideoError::NoEncoder(_)));
        assert!(error.to_string().contains("Media Feature Pack"), "{error}");
    }
}
