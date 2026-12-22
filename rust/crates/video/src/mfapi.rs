//! The few functions of Media Foundation that video calls, looked up at run time.
//!
//! Windows N has no Media Foundation until the Media Feature Pack is installed. An import of
//! mfplat.dll would stop Farscreen.exe from starting there at all, so it is not imported: it is opened
//! from System32 the first time it is needed, and a missing one becomes an error of the pipeline that
//! needed it. The codec crate has a twin of this file.

// The names of Windows, so that the call sites read as before.
#![allow(non_snake_case)]

use std::ffi::c_void;
use std::sync::OnceLock;

use windows::Win32::Foundation::{E_POINTER, HMODULE};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFAttributes, IMFDXGIDeviceManager, IMFMediaBuffer, IMFMediaType, IMFSample,
    IMFVideoSampleAllocatorEx, MFT_ENUM_FLAG, MFT_REGISTER_TYPE_INFO,
};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::core::{Error, GUID, HRESULT, Interface, PCSTR, PCWSTR, Result, s, w};

type Out = *mut *mut c_void;

type Enumerate = unsafe extern "system" fn(
    GUID,
    u32,
    *const MFT_REGISTER_TYPE_INFO,
    *const MFT_REGISTER_TYPE_INFO,
    *mut c_void,
    *mut *mut *mut c_void,
    *mut u32,
) -> HRESULT;

/// What video needs of mfplat.dll.
struct Platform {
    startup: unsafe extern "system" fn(u32, u32) -> HRESULT,
    shutdown: unsafe extern "system" fn() -> HRESULT,
    create_attributes: unsafe extern "system" fn(Out, u32) -> HRESULT,
    create_media_type: unsafe extern "system" fn(Out) -> HRESULT,
    create_memory_buffer: unsafe extern "system" fn(u32, Out) -> HRESULT,
    create_sample: unsafe extern "system" fn(Out) -> HRESULT,
    create_transform_activate: unsafe extern "system" fn(Out) -> HRESULT,
    create_device_manager: unsafe extern "system" fn(*mut u32, Out) -> HRESULT,
    create_sample_allocator: unsafe extern "system" fn(*const GUID, Out) -> HRESULT,
    enumerate: Enumerate,
}

impl Platform {
    fn load(dll: PCWSTR) -> Result<Self> {
        let module = open(dll)?;
        // SAFETY: each field has the signature that Windows declares for its name.
        unsafe {
            Ok(Self {
                startup: symbol(module, s!("MFStartup"))?,
                shutdown: symbol(module, s!("MFShutdown"))?,
                create_attributes: symbol(module, s!("MFCreateAttributes"))?,
                create_media_type: symbol(module, s!("MFCreateMediaType"))?,
                create_memory_buffer: symbol(module, s!("MFCreateMemoryBuffer"))?,
                create_sample: symbol(module, s!("MFCreateSample"))?,
                create_transform_activate: symbol(module, s!("MFCreateTransformActivate"))?,
                create_device_manager: symbol(module, s!("MFCreateDXGIDeviceManager"))?,
                create_sample_allocator: symbol(module, s!("MFCreateVideoSampleAllocatorEx"))?,
                enumerate: symbol(module, s!("MFTEnum2"))?,
            })
        }
    }
}

/// Only from System32, so that a DLL of the same name in the program's or the current folder is
/// never used. The module stays loaded for the life of the process: the pointers point into it.
fn open(dll: PCWSTR) -> Result<HMODULE> {
    // SAFETY: a constant name; no other flags.
    unsafe { LoadLibraryExW(dll, None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
}

/// SAFETY: `F` must be the `extern "system"` function pointer type of `name`.
unsafe fn symbol<F: Copy>(module: HMODULE, name: PCSTR) -> Result<F> {
    const { assert!(size_of::<F>() == size_of::<usize>()) };
    // SAFETY: `module` is loaded and stays so; `name` is a constant.
    let found = unsafe { GetProcAddress(module, name) }.ok_or_else(Error::from_thread)?;
    // SAFETY: same size, and the caller names the right signature.
    Ok(unsafe { std::mem::transmute_copy::<unsafe extern "system" fn() -> isize, F>(&found) })
}

fn platform() -> Result<&'static Platform> {
    static PLATFORM: OnceLock<Result<Platform>> = OnceLock::new();
    (PLATFORM
        .get_or_init(|| Platform::load(w!("mfplat.dll")))
        .as_ref())
    .map_err(Clone::clone)
}

/// Whether mfplat.dll is there, with what Windows said if not.
pub(crate) fn platform_available() -> Result<()> {
    platform().map(|_| ())
}

/// Takes over the reference that a successful call put into `raw`.
unsafe fn take<T: Interface>(result: HRESULT, raw: *mut c_void) -> Result<T> {
    result.ok()?;
    if raw.is_null() {
        return Err(E_POINTER.into());
    }
    // SAFETY: a counted reference of a `T`, handed to us.
    Ok(unsafe { T::from_raw(raw) })
}

/// As `windows::Win32::Media::MediaFoundation::MFStartup`.
pub(crate) unsafe fn MFStartup(version: u32, flags: u32) -> Result<()> {
    // SAFETY: as the function of Windows.
    unsafe { (platform()?.startup)(version, flags) }.ok()
}

/// As `windows::Win32::Media::MediaFoundation::MFShutdown`.
pub(crate) unsafe fn MFShutdown() -> Result<()> {
    // SAFETY: as the function of Windows.
    unsafe { (platform()?.shutdown)() }.ok()
}

/// As `windows::Win32::Media::MediaFoundation::MFCreateAttributes`.
pub(crate) unsafe fn MFCreateAttributes(
    attributes: *mut Option<IMFAttributes>,
    size: u32,
) -> Result<()> {
    // SAFETY: Option of an interface has the layout of its pointer.
    unsafe { (platform()?.create_attributes)(attributes.cast(), size) }.ok()
}

/// As `windows::Win32::Media::MediaFoundation::MFCreateMediaType`.
pub(crate) unsafe fn MFCreateMediaType() -> Result<IMFMediaType> {
    let mut raw = std::ptr::null_mut();
    // SAFETY: as the function of Windows.
    unsafe { take((platform()?.create_media_type)(&mut raw), raw) }
}

/// As `windows::Win32::Media::MediaFoundation::MFCreateMemoryBuffer`.
pub(crate) unsafe fn MFCreateMemoryBuffer(length: u32) -> Result<IMFMediaBuffer> {
    let mut raw = std::ptr::null_mut();
    // SAFETY: as the function of Windows.
    unsafe { take((platform()?.create_memory_buffer)(length, &mut raw), raw) }
}

/// As `windows::Win32::Media::MediaFoundation::MFCreateSample`.
pub(crate) unsafe fn MFCreateSample() -> Result<IMFSample> {
    let mut raw = std::ptr::null_mut();
    // SAFETY: as the function of Windows.
    unsafe { take((platform()?.create_sample)(&mut raw), raw) }
}

/// As `windows::Win32::Media::MediaFoundation::MFCreateTransformActivate`.
pub(crate) unsafe fn MFCreateTransformActivate() -> Result<IMFActivate> {
    let mut raw = std::ptr::null_mut();
    // SAFETY: as the function of Windows.
    unsafe { take((platform()?.create_transform_activate)(&mut raw), raw) }
}

/// As `windows::Win32::Media::MediaFoundation::MFCreateDXGIDeviceManager`.
pub(crate) unsafe fn MFCreateDXGIDeviceManager(
    token: *mut u32,
    manager: *mut Option<IMFDXGIDeviceManager>,
) -> Result<()> {
    // SAFETY: Option of an interface has the layout of its pointer.
    unsafe { (platform()?.create_device_manager)(token, manager.cast()) }.ok()
}

/// As `windows::Win32::Media::MediaFoundation::MFCreateVideoSampleAllocatorEx`, for its only type.
pub(crate) unsafe fn MFCreateVideoSampleAllocatorEx() -> Result<IMFVideoSampleAllocatorEx> {
    let mut raw = std::ptr::null_mut();
    let create = platform()?.create_sample_allocator;
    // SAFETY: as the function of Windows, asked for the interface that is returned.
    unsafe { take(create(&IMFVideoSampleAllocatorEx::IID, &mut raw), raw) }
}

/// As `windows::Win32::Media::MediaFoundation::MFTEnum2`.
pub(crate) unsafe fn MFTEnum2(
    category: GUID,
    flags: MFT_ENUM_FLAG,
    input: &MFT_REGISTER_TYPE_INFO,
    output: &MFT_REGISTER_TYPE_INFO,
    attributes: &IMFAttributes,
    list: *mut *mut Option<IMFActivate>,
    count: *mut u32,
) -> Result<()> {
    let enumerate = platform()?.enumerate;
    // SAFETY: as the function of Windows; Option of an interface has the layout of its pointer.
    unsafe {
        enumerate(
            category,
            flags.0 as u32,
            input,
            output,
            attributes.as_raw(),
            list.cast(),
            count,
        )
    }
    .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::{ERROR_MOD_NOT_FOUND, ERROR_PROC_NOT_FOUND};

    #[test]
    fn every_function_is_found_in_windows() {
        Platform::load(w!("mfplat.dll")).expect("mfplat.dll");
        platform_available().unwrap();
    }

    #[test]
    fn a_missing_dll_or_function_is_an_error_not_a_crash() {
        let missing = Platform::load(w!("farscreen-no-such-mfplat.dll"))
            .err()
            .unwrap();
        // As on Windows N without the Media Feature Pack.
        assert_eq!(
            missing.code(),
            ERROR_MOD_NOT_FOUND.to_hresult(),
            "{missing}"
        );
        // A DLL of System32 without these functions.
        let wrong = Platform::load(w!("kernel32.dll")).err().unwrap();
        assert_eq!(wrong.code(), ERROR_PROC_NOT_FOUND.to_hresult(), "{wrong}");
    }

    #[test]
    fn calls_reach_windows() {
        let _runtime = crate::mf::Runtime::enter().unwrap();
        let sample = unsafe { MFCreateSample() }.unwrap();
        let buffer = unsafe { MFCreateMemoryBuffer(64) }.unwrap();
        unsafe { sample.AddBuffer(&buffer) }.unwrap();
        assert_eq!(unsafe { sample.GetBufferCount() }.unwrap(), 1);
        let mut attributes = None;
        unsafe { MFCreateAttributes(&mut attributes, 1) }.unwrap();
        assert!(attributes.is_some());
        unsafe { MFCreateMediaType() }.unwrap();
        unsafe { MFCreateTransformActivate() }.unwrap();
        unsafe { MFCreateVideoSampleAllocatorEx() }.unwrap();
        let (mut token, mut manager) = (0, None);
        unsafe { MFCreateDXGIDeviceManager(&mut token, &mut manager) }.unwrap();
        assert!(manager.is_some());
    }
}
