//! Small helpers for COM and Media Foundation.

use std::sync::OnceLock;

use windows::Win32::Media::MediaFoundation::{
    IMFAttributes, IMFMediaBuffer, IMFMediaType, IMFSample, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MF_VERSION, MFSTARTUP_LITE,
};
use windows::Win32::System::Com::CoIncrementMTAUsage;
use windows::core::GUID;

use crate::error::{CodecError, Context, Result};
use crate::mfapi::{self, MFCreateMediaType, MFShutdown, MFStartup};

/// COM stays up until the process ends. Entering and leaving it per thread crashes: the windows
/// crate keeps pointers to factories in statics, and when the last thread leaves, Windows unloads
/// the libraries they point into.
pub(crate) fn start_com() -> Result<()> {
    static COM: OnceLock<windows::core::Result<()>> = OnceLock::new();
    COM.get_or_init(|| unsafe { CoIncrementMTAUsage() }.map(|_cookie| ()))
        .clone()
        .context("start COM")
}

/// Media Foundation, as long as one of these exists. Windows counts them, so its memory goes away
/// with the last one.
pub(crate) struct Runtime(());

impl Runtime {
    pub fn enter() -> Result<Self> {
        start_com()?;
        mfapi::platform_available().map_err(CodecError::NoMediaFoundation)?;
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) }.context("start Media Foundation")?;
        Ok(Self(()))
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        let _ = unsafe { MFShutdown() };
    }
}

pub(crate) fn media_type(
    major: &GUID,
    sub: &GUID,
    numbers: &[(GUID, u32)],
) -> windows::core::Result<IMFMediaType> {
    unsafe {
        let media_type = MFCreateMediaType()?;
        media_type.SetGUID(&MF_MT_MAJOR_TYPE, major)?;
        media_type.SetGUID(&MF_MT_SUBTYPE, sub)?;
        for (key, value) in numbers {
            media_type.SetUINT32(key, *value)?;
        }
        Ok(media_type)
    }
}

/// `None` when the attribute is missing.
pub(crate) fn number(attributes: &IMFAttributes, key: &GUID) -> Option<u32> {
    unsafe { attributes.GetUINT32(key) }.ok()
}

/// Two numbers in one attribute, like width and height.
pub(crate) fn pair(attributes: &IMFAttributes, key: &GUID) -> Option<(u32, u32)> {
    let both = unsafe { attributes.GetUINT64(key) }.ok()?;
    Some(((both >> 32) as u32, both as u32))
}

/// Shows the bytes of a sample to `read`.
pub(crate) fn with_bytes<T>(
    sample: &IMFSample,
    read: impl FnOnce(&[u8]) -> T,
) -> windows::core::Result<T> {
    let buffer = unsafe { sample.ConvertToContiguousBuffer() }?;
    let locked = Locked::new(&buffer)?;
    Ok(read(locked.bytes()))
}

/// Unlocks the buffer also when the reading code panics.
struct Locked<'a> {
    buffer: &'a IMFMediaBuffer,
    start: *const u8,
    length: usize,
}

impl<'a> Locked<'a> {
    fn new(buffer: &'a IMFMediaBuffer) -> windows::core::Result<Self> {
        let (mut start, mut length) = (std::ptr::null_mut(), 0);
        unsafe { buffer.Lock(&mut start, None, Some(&mut length)) }?;
        Ok(Self {
            buffer,
            start,
            length: length as usize,
        })
    }

    fn bytes(&self) -> &[u8] {
        if self.start.is_null() {
            return &[];
        }
        // Valid until the buffer is unlocked, which needs this value to be dropped.
        unsafe { std::slice::from_raw_parts(self.start, self.length) }
    }
}

impl Drop for Locked<'_> {
    fn drop(&mut self) {
        let _ = unsafe { self.buffer.Unlock() };
    }
}
